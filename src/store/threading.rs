use super::{Change, Doc, Error, Pg, Result, Timestamp, doc::go_json, identity, message_key, sql};
use std::collections::{HashMap, HashSet};

const MONTH: i64 = 30 * 24 * 3600 * 1_000_000;

fn subject_key(subject: &str) -> String {
    let lower = subject.to_lowercase();
    let mut text = lower.trim();
    while let Some(t) = ["re:", "fw:", "fwd:"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
    {
        text = t.trim();
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Hash exactly the Email projection, never jsonb's field order or whitespace.
pub fn fingerprint(mail: &Doc) -> Result<String> {
    const FIELDS: &str = "id from to cc bcc subject date bodyPlain bodyHTML inlineImages snippet unread flagColor uidValidity attachments hasAttachments messageId references folder mailbox provider threadId flags size modSeq listId unsubscribe unsubscribePost autoSubmitted";
    let mut email = mail.clone();
    for key in ["to", "cc", "bcc", "references", "flags"] {
        if let Some(raw) = mail.raw(key)
            && raw != "null"
        {
            let mut list = mail.strings(key)?;
            if key == "flags" {
                list.sort()
            }
            email.set_strings(key, &list);
        }
    }
    if let Some(raw) = mail.raw("attachments") {
        let values = Doc::array(raw)?
            .iter()
            .map(|a| a.ordered(["filename", "size"].into_iter()))
            .collect::<Vec<_>>();
        email.set_raw("attachments", &format!("[{}]", values.join(",")))?;
    }
    if let Some(raw) = mail.raw("inlineImages")
        && raw != "null"
    {
        email.set_raw("inlineImages", &Doc::parse(raw)?.json())?;
    }
    for key in FIELDS
        .split_whitespace()
        .skip(7)
        .filter(|k| !matches!(*k, "unread" | "uidValidity"))
    {
        if matches!(
            email.raw(key),
            Some("null" | "[]" | "{}" | "false" | "0" | "\"\"")
        ) {
            email.remove(key);
        }
    }
    Ok(identity(&[&go_json(
        &email.ordered(FIELDS.split_whitespace()),
    )]))
}

#[derive(Default)]
struct Union(HashMap<String, String>);
impl Union {
    fn root(&mut self, child: &str) -> String {
        let mut current = child;
        while let Some(parent) = self.0.get(current) {
            current = parent;
        }
        let root = current.to_owned();
        if root != child {
            self.0.insert(child.to_owned(), root.clone());
        }
        root
    }
    fn join(&mut self, a: &str, b: &str) {
        let (a, b) = (self.root(a), self.root(b));
        if a < b {
            self.0.insert(b, a);
        } else if b < a {
            self.0.insert(a, b);
        }
    }
}

/// Input: IMAP Email JSON documents with UTC dates. Output: metadata documents
/// ready for journal puts, plus changes to previously imported messages.
pub async fn prepare_batch(
    db: &mut Pg,
    owner: &str,
    account: &str,
    emails: &mut [Doc],
) -> Result<Vec<Change>> {
    if emails.is_empty() {
        return Ok(vec![]);
    }
    let mut union = Union::default();
    let mut ids = HashMap::new();
    let mut subjects = vec![];
    let mut keys = vec![];
    let mut anchors = vec![];
    let mut date_strings = vec![];
    let mut fallback = vec![];
    for mail in emails.iter_mut() {
        for k in ["bodyPlain", "bodyHTML"] {
            mail.remove(k);
        }
        let mut flags = mail.strings("flags")?;
        flags.sort();
        if !flags.is_empty() {
            mail.set_strings("flags", &flags);
        }
        let validity = mail
            .raw("uidValidity")
            .and_then(|s| s.parse().ok())
            .ok_or(Error::Invalid("invalid UID validity"))?;
        let key = message_key(
            owner,
            account,
            &mail.text("folder"),
            validity,
            &mail.text("id"),
        );
        let mid = mail
            .text("messageId")
            .trim()
            .trim_matches(['<', '>'])
            .to_owned();
        let anchor = if mid.is_empty() {
            mail.remove("messageId");
            identity(&[owner, account, &key])
        } else {
            mail.set("messageId", &mid);
            let id = identity(&[owner, account, &mid]);
            ids.insert(mid, id.clone());
            id
        };
        let mut references = mail.strings("references")?;
        for r in &mut references {
            *r = r.trim().trim_matches(['<', '>']).to_owned();
            if !r.is_empty() {
                let node = identity(&[owner, account, r]);
                union.join(&anchor, &node);
                ids.insert(r.clone(), node);
            }
        }
        if !references.is_empty() {
            mail.set_strings("references", &references);
        }
        let normalized = subject_key(&mail.text("subject"));
        let subject = identity(&[&normalized]);
        if !normalized.is_empty() {
            subjects.push(subject.clone());
        }
        fallback.push(references.is_empty() && !normalized.is_empty());
        date_strings.push(mail.text("date"));
        mail.set("key", &key);
        mail.set("_owner", owner);
        mail.set("_account", account);
        mail.set("_subjectKey", &subject);
        mail.set_raw("syncId", "0")?;
        mail.set("actor", "");
        anchors.push(anchor);
        keys.push(key);
    }
    let mut dates = Vec::new();
    sql::email_dates(db, &refs(&date_strings), |r| dates.push(r.date.0)).await?;
    let mut old_roots = HashSet::new();
    let node_keys: Vec<_> = ids.values().map(String::as_str).collect();
    for chunk in node_keys.chunks(5000) {
        sql::nodes(db, owner, account, chunk, |r| {
            union.join(r.id, r.thread);
            old_roots.insert(r.thread.to_owned());
        })
        .await?;
    }
    let identifiers: Vec<_> = ids.keys().map(String::as_str).collect();
    let mut by_subject: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    let first = Timestamp(
        dates
            .iter()
            .min()
            .ok_or(Error::Missing)?
            .saturating_sub(MONTH),
    );
    let last = Timestamp(
        dates
            .iter()
            .max()
            .ok_or(Error::Missing)?
            .saturating_add(MONTH),
    );
    sql::peers(
        db,
        owner,
        account,
        &refs(&keys),
        &identifiers,
        &refs(&subjects),
        first,
        last,
        |r| {
            if !r.thread_id.is_empty() {
                old_roots.insert(r.thread_id.to_owned());
                if let Some(key) = ids.get(r.message_id) {
                    union.join(key, r.thread_id);
                }
                by_subject
                    .entry(r.subject_key.to_owned())
                    .or_default()
                    .push((r.date.0, r.thread_id.to_owned()));
            }
        },
    )
    .await?;
    for (i, mail) in emails.iter().enumerate() {
        let peers = by_subject.entry(mail.text("_subjectKey")).or_default();
        if fallback[i] {
            for (date, thread) in peers.iter() {
                if dates[i].abs_diff(*date) <= MONTH as u64 {
                    union.join(&anchors[i], thread);
                }
            }
        }
        peers.push((dates[i], anchors[i].clone()));
    }
    let mut merged = HashMap::new();
    for root in old_roots {
        let next = union.root(&root);
        if next != root {
            merged.insert(root, next);
        }
    }
    let roots: Vec<_> = merged.keys().map(String::as_str).collect();
    let targets: Vec<_> = merged.values().map(String::as_str).collect();
    let mut tx = db.transaction().await?;
    if !roots.is_empty() {
        sql::merge_nodes(&mut tx, owner, account, &roots, &targets).await?;
    }
    for (nodes, names) in node_keys.chunks(5000).zip(identifiers.chunks(5000)) {
        let threads: Vec<_> = nodes.iter().map(|n| union.root(n)).collect();
        sql::put_nodes(&mut tx, owner, account, nodes, names, &refs(&threads)).await?;
    }
    tx.commit().await?;
    let mut changes = vec![];
    if !roots.is_empty() {
        let mut error: Result<()> = Ok(());
        sql::merged_threads(db, owner, account, &roots, |r| {
            if error.is_err() {
                return;
            }
            error = (|| {
                let mut d = r.metadata()?;
                d.set(
                    "threadId",
                    merged
                        .get(&d.text("threadId"))
                        .ok_or(Error::Invalid("missing thread root"))?,
                );
                d.set("_fingerprint", &fingerprint(&d)?);
                changes.push(Change::put("msg", d.text("key"), d));
                Ok(())
            })();
        })
        .await?;
        error?;
    }
    for (mail, anchor) in emails.iter_mut().zip(anchors) {
        mail.set("threadId", &union.root(&anchor));
        mail.set("_fingerprint", &fingerprint(mail)?);
    }
    Ok(changes)
}
fn refs(items: &[String]) -> Vec<&str> {
    items.iter().map(String::as_str).collect()
}
