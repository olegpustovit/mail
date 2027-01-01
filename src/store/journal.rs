use super::{Doc, Error, Pg, Result, Writer, identity, sql};
use std::collections::HashSet;

/// The fields of Go's changeDoc. For put/reset, document is the nested object,
/// including its internal _owner/_account fields, not the public API projection.
#[derive(Debug, Default)]
pub struct Change {
    pub entity: &'static str,
    pub op: &'static str,
    pub key: String,
    pub document: Option<Doc>,
    pub before: Option<Doc>,
    pub arrival: bool,
    pub move_transaction: String,
}
impl Change {
    pub fn put(entity: &'static str, key: impl Into<String>, document: Doc) -> Self {
        Self {
            entity,
            op: "put",
            key: key.into(),
            document: Some(document),
            ..Self::default()
        }
    }
}

struct Entry {
    id: String,
    owner: String,
    account: String,
    entity: String,
    op: String,
    has_folder: bool,
    job: Option<String>,
}

impl Writer<'_> {
    /// Keep Go's four durability boundaries: counter, journal, mirror, visibility.
    /// A failed journal insert can leave a gap; a failed apply must be replayed.
    pub async fn commit(
        &mut self,
        db: &mut Pg,
        account: &str,
        actor: &str,
        tx_id: &str,
        changes: &mut [Change],
    ) -> Result<i64> {
        if changes.is_empty() {
            return Ok(0);
        }
        let owner = self.owner;
        recover(db, owner).await?;
        let mut last = 0;
        sql::allocate(db, owner, changes.len() as i64, |row| last = row.value).await?;
        let first = last - changes.len() as i64 + 1;
        let mut from = None;
        if !tx_id.is_empty() {
            sql::relocation(
                db,
                &identity(&[owner, account, tx_id]),
                owner,
                account,
                |r| {
                    from = Some((
                        r.from_folder.to_owned(),
                        r.from_uid.to_owned(),
                        r.from_validity,
                        r.transaction.to_owned(),
                    ))
                },
            )
            .await?;
        }
        let mut sent = HashSet::new();
        if actor.starts_with("mcp:") {
            sent.extend(["sent messages", "sent", "[gmail]/sent mail"].map(str::to_owned));
            for change in changes.iter().filter(|c| c.entity == "folder") {
                if let Some(folder) = &change.document
                    && folder.text("role") == "sent"
                {
                    sent.insert(folder.text("name").to_lowercase());
                }
            }
        }
        let mut entries = Vec::with_capacity(changes.len());
        let mut tx = db.transaction().await?;
        for (i, c) in changes.iter_mut().enumerate() {
            let seq = first + i as i64;
            let id = identity(&[owner, &seq.to_string()]);
            let mut data = Doc::default();
            let mut who = actor.to_owned();
            let mut transaction = tx_id;
            if c.arrival {
                data.set_raw("arrival", "true")?;
            }
            if let Some(before) = &c.before {
                if c.op == "del"
                    && let Some((folder, uid, validity, movement)) = &from
                    && before.text("folder") == *folder
                    && before.text("id") == *uid
                    && before.raw("uidValidity") == Some(validity.to_string().as_str())
                {
                    c.move_transaction.clone_from(movement);
                }
                data.set_raw("before", &before.json())?;
            }
            let mut job = None;
            if let Some(d) = &mut c.document {
                let field = match c.entity {
                    "msg" => {
                        let fresh = matches!(d.raw("syncId"), None | Some("0"));
                        let moved = d.text("moveActor");
                        if c.arrival && moved.is_empty() {
                            who = "imap".into();
                            transaction = "";
                        }
                        if fresh && sent.contains(&d.text("folder").to_lowercase()) {
                            d.set("sentBy", actor);
                        }
                        if fresh && !moved.is_empty() {
                            who = moved;
                            c.move_transaction = d.text("moveTransaction");
                        }
                        d.set("actor", &who);
                        d.set_raw("syncId", &seq.to_string())?;
                        "message"
                    }
                    "folder" => {
                        d.set_raw("syncId", &seq.to_string())?;
                        "folder"
                    }
                    "status" => "status",
                    "pref" => "preferences",
                    "rename" => "rename",
                    "rule-job" => {
                        // The Go journal hides action metadata. The first apply uses
                        // the full actionRow, whereas crash replay reads the journal.
                        job = Some(d.json());
                        let mut public = d.clone();
                        let mut actions = Doc::array(d.raw("actions").unwrap_or("[]"))?;
                        for action in &mut actions {
                            for k in ["key", "rule_id", "condition_hash", "index"] {
                                action.remove(k);
                            }
                        }
                        public.set_docs("actions", &actions);
                        data.set_raw("ruleJob", &public.json())?;
                        "ruleJob"
                    }
                    _ => return Err(Error::Invalid("unknown mail journal entity")),
                };
                if job.is_none() {
                    data.set_raw(field, &d.json())?;
                }
            }
            sql::journal(
                &mut tx,
                &id,
                owner,
                account,
                seq,
                c.entity,
                c.op,
                &c.key,
                &c.move_transaction,
                &who,
                transaction,
                &data.json(),
            )
            .await?;
            entries.push(Entry {
                id,
                owner: owner.into(),
                account: account.into(),
                entity: c.entity.into(),
                op: c.op.into(),
                has_folder: data.raw("folder").is_some(),
                job,
            });
        }
        tx.commit().await?;
        apply(db, &entries).await?;
        sql::publish(db, owner, first, last).await?;
        super::writer::notify(owner);
        Ok(last)
    }
    pub async fn acknowledge(
        &mut self,
        db: &mut Pg,
        account: &str,
        actor: &str,
        tx_id: &str,
    ) -> Result<i64> {
        if tx_id.is_empty() {
            return Ok(0);
        }
        self.commit(
            db,
            account,
            actor,
            tx_id,
            &mut [Change {
                entity: "tx",
                op: "ack",
                key: tx_id.into(),
                ..Change::default()
            }],
        )
        .await
    }
}

/// Pass an empty owner only during startup, otherwise hold the owner writer.
pub async fn recover(db: &mut Pg, owner: &str) -> Result<()> {
    let mut entries = vec![];
    sql::pending(db, owner, |r| {
        entries.push(Entry {
            id: r.id.into(),
            owner: r.owner.into(),
            account: r.account.into(),
            entity: r.entity.into(),
            op: r.op.into(),
            has_folder: r.has_folder,
            job: None,
        })
    })
    .await?;
    if entries.is_empty() {
        return Ok(());
    }
    apply(db, &entries).await?;
    let ids: Vec<_> = entries.iter().map(|e| e.id.as_str()).collect();
    sql::recovered(db, &ids).await?;
    Ok(())
}

async fn apply(db: &mut Pg, entries: &[Entry]) -> Result<()> {
    // Each rule job is a separate idempotent insert between two pgx batches.
    let mut start = 0;
    for (i, entry) in entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.entity == "rule-job")
    {
        apply_batch(db, &entries[start..i]).await?;
        let mut recovered = None;
        if entry.job.is_none() {
            sql::job_document(db, &entry.id, |r| {
                recovered = r.data.map(|d| d.0.to_owned())
            })
            .await?;
        }
        let raw = entry
            .job
            .as_ref()
            .or(recovered.as_ref())
            .ok_or(Error::Invalid("invalid rule job journal scope"))?;
        insert_job(db, &entry.owner, &entry.account, raw).await?;
        start = i + 1;
    }
    apply_batch(db, &entries[start..]).await
}
pub(super) async fn insert_job(db: &mut Pg, owner: &str, account: &str, raw: &str) -> Result<()> {
    if !Doc::parse(raw)?.scoped(owner, account) {
        return Err(Error::Invalid("invalid rule job journal scope"));
    }
    sql::insert_rule(db, owner, account, raw).await?;
    Ok(())
}
// Go hashes the full cached Email on restart. Only its hash belongs in the mirror;
// putting bodies in the journal would also expose them on activity and SSE.
async fn cached_fingerprint(
    db: &mut Pg,
    owner: &str,
    account: &str,
    key: &str,
    raw: String,
) -> Result<()> {
    let fp = mote::rt::blocking(move || super::fingerprint(&Doc::parse(&raw)?))
        .await
        .map_err(mote_pg::Error::from)??;
    sql::cached_fingerprint(db, key, owner, account, &fp).await?;
    Ok(())
}

pub async fn cache_body(
    db: &mut Pg,
    key: &str,
    owner: &str,
    account: &str,
    plain: &str,
    html: &str,
    images: &str,
) -> Result<()> {
    let mut tx = db.transaction().await?;
    let mut row = None;
    sql::cache_body(&mut tx, key, owner, account, plain, html, images, |r| {
        row = Some(r.data.0.to_owned())
    })
    .await?;
    if let Some(raw) = row {
        cached_fingerprint(&mut tx, owner, account, key, raw).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn apply_batch(db: &mut Pg, entries: &[Entry]) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut tx = db.transaction().await?;
    for e in entries {
        let id = &e.id;
        if matches!(e.entity.as_str(), "tx" | "rename") {
            continue;
        }
        if e.op == "reset" {
            if !e.has_folder {
                return Err(Error::Invalid("mail folder reset has no folder"));
            }
            sql::reset(&mut tx, id).await?;
        }
        match (e.entity.as_str(), e.op.as_str()) {
            ("msg", "del") => sql::remove_messages(&mut tx, id).await?,
            ("folder", "del") => sql::remove_folders(&mut tx, id).await?,
            ("status", "del") => sql::remove_sync_status(&mut tx, id).await?,
            ("pref", "del") => sql::remove_preferences(&mut tx, id).await?,
            (entity, _) => {
                let (count, reason) = match entity {
                    "msg" => {
                        let mut cached = None;
                        let count = sql::put_message(&mut tx, id, |r| {
                            cached = r.cached.map(|v| (r.key.to_owned(), v.0.to_owned()));
                        })
                        .await?;
                        if let Some((key, raw)) = cached {
                            cached_fingerprint(&mut tx, &e.owner, &e.account, &key, raw).await?;
                        }
                        (count, "invalid mail message journal scope")
                    }
                    "folder" => (
                        sql::put_folder(&mut tx, id, |_| {}).await?,
                        "invalid folder journal scope",
                    ),
                    "status" => (
                        sql::put_status(&mut tx, id, |_| {}).await?,
                        "invalid status journal scope",
                    ),
                    "pref" => (
                        sql::put_preferences(&mut tx, id, |_| {}).await?,
                        "invalid preferences journal entry",
                    ),
                    _ => return Err(Error::Invalid("unknown mail journal entity")),
                };
                if count != 1 {
                    tx.rollback().await?;
                    return Err(Error::Invalid(reason));
                }
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn cursor(db: &mut Pg, owner: &str, account: &str) -> Result<i64> {
    let mut seq = 0;
    sql::cursor(db, owner, account, |r| seq = r.seq).await?;
    Ok(seq)
}
/// Capture cursor first so concurrent changes can be replayed after bootstrap.
pub async fn bootstrap(
    db: &mut Pg,
    owner: &str,
    account: &str,
    folders: impl FnMut(sql::Document<'_>),
    messages: impl FnMut(sql::Message<'_>),
    status: impl FnMut(sql::Document<'_>),
) -> Result<i64> {
    let seq = cursor(db, owner, account).await?;
    sql::folders(db, owner, account, folders).await?;
    sql::history(db, owner, account, None, "", messages).await?;
    sql::status(db, owner, account, status).await?;
    Ok(seq)
}
pub async fn activity(
    db: &mut Pg,
    owner: &str,
    account: &str,
    mut row: impl FnMut(sql::Change<'_>),
) -> Result<()> {
    let mut seen = HashSet::new();
    sql::activity(db, owner, account, |r| {
        if r.move_transaction.is_empty() || seen.insert(r.move_transaction.to_owned()) {
            row(r)
        }
    })
    .await?;
    Ok(())
}

impl sql::Change<'_> {
    /// Never serialize the database row directly: private document fields,
    /// mailbox scopes and rule job payloads are not part of the SSE API.
    pub fn public_json(&self) -> Result<String> {
        let data = Doc::parse(self.data.0)?;
        let mut out = Doc::default();
        out.set_raw("syncId", &self.seq.to_string())?;
        out.set("entity", self.entity);
        out.set("op", self.op);
        let key = if matches!(self.entity, "status" | "pref") && self.key == self.owner {
            self.owner.split('\n').next().unwrap()
        } else {
            self.key
        };
        out.set("key", key);
        out.set("actor", self.actor);
        for (k, v) in [
            ("moveTransaction", self.move_transaction),
            ("txId", self.tx_id),
        ] {
            if !v.is_empty() {
                out.set(k, v);
            }
        }
        for k in ["message", "before", "folder", "status"] {
            if let Some(raw) = data.raw(k) {
                out.set_raw(k, &Doc::parse(raw)?.public_json())?;
            }
        }
        for k in ["preferences", "rename", "arrival"] {
            if let Some(raw) = data.raw(k) {
                out.set_raw(k, raw)?;
            }
        }
        let mut buf = vec![];
        self.at.write_json(&mut buf);
        out.set_raw("at", std::str::from_utf8(&buf).unwrap())?;
        Ok(out.json())
    }
}
