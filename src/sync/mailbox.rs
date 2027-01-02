use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as URL};
use imap::{Email, EmailFilters};
use mote::json;

pub(super) fn document(e: &Email) -> Result<Doc> {
    let mut b = vec![];
    e.write_json(&mut b);
    Ok(Doc::parse(std::str::from_utf8(&b).unwrap())?)
}
pub(super) fn update_flags(d: &mut Doc, e: &Email) -> Result<()> {
    set(d, "unread", e.unread)?;
    if e.flag_color.is_empty() {
        d.remove("flagColor")
    } else {
        d.set("flagColor", &e.flag_color)
    }
    if e.flags.is_empty() {
        d.remove("flags")
    } else {
        d.set_strings("flags", &e.flags)
    }
    Ok(())
}
// Stored Email dates are Go RFC3339; retain the sender's numeric zone on a cache hit.
fn date(s: &str) -> Option<(i64, i32)> {
    if s == "0001-01-01T00:00:00Z" {
        return None;
    }
    let ts = Service::parse_timestamp(s).ok()?;
    let zone = if s.ends_with('Z') {
        0
    } else {
        let z = &s[s.len() - 6..];
        let sign = match &z[..1] {
            "+" => 1,
            "-" => -1,
            _ => return None,
        };
        sign * (z[1..3].parse::<i32>().ok()? * 3600 + z[4..].parse::<i32>().ok()? * 60)
    };
    Some((ts.unix_micros().div_euclid(1_000_000), zone))
}
fn email(d: &Doc) -> Result<Email> {
    let parsed = date(&d.text("date"));
    let mut inline_images = HashMap::new();
    if let Some(raw) = d.raw("inlineImages").filter(|s| *s != "null") {
        json::object(raw.as_bytes(), |key, v| {
            if let json::Val::Str(s) = v
                && let Ok(b) = mime::BASE64.decode(s.as_bytes())
            {
                inline_images.insert(key.to_owned(), b);
                true
            } else {
                false
            }
        })
        .ok_or(Error::Invalid("invalid cached images"))?;
    }
    let attachments = Doc::array(
        d.raw("attachments")
            .filter(|s| *s != "null")
            .unwrap_or("[]"),
    )?
    .into_iter()
    .map(|a| imap::Attachment {
        filename: a.text("filename"),
        size: number(&a, "size"),
    })
    .collect();
    Ok(Email {
        id: d.text("id"),
        from: d.text("from"),
        to: d.strings("to")?,
        cc: d.strings("cc")?,
        bcc: d.strings("bcc")?,
        recipients_null: d.raw("to") == Some("null"),
        subject: d.text("subject"),
        date: parsed.map(|p| p.0),
        date_offset: parsed.map_or(0, |p| p.1),
        body_plain: d.text("bodyPlain"),
        body_html: d.text("bodyHTML"),
        inline_images,
        snippet: d.text("snippet"),
        unread: yes(d, "unread"),
        flag_color: d.text("flagColor"),
        uid_validity: number(d, "uidValidity"),
        attachments,
        has_attachments: yes(d, "hasAttachments"),
        message_id: d.text("messageId"),
        references: d.strings("references")?,
        folder: d.text("folder"),
        mailbox: d.text("mailbox"),
        provider: d.text("provider"),
        thread_id: d.text("threadId"),
        flags: d.strings("flags")?,
        size: number(d, "size"),
        mod_seq: number(d, "modSeq"),
        list_id: d.text("listId"),
        unsubscribe: d.text("unsubscribe"),
        unsubscribe_post: d.text("unsubscribePost"),
        auto_submitted: d.text("autoSubmitted"),
    })
}
impl Connection {
    pub async fn send(&mut self, mail: smtp::Outgoing) -> Result<()> {
        if self.mail.provider() == imap::Provider::Gmail {
            return Ok(self.sender.send(mail, None).await?);
        }
        // The SMTP task can outlive its request after DATA. Only restore an IMAP session it returned.
        let slot = Rc::new(RefCell::new(Some(self.mail.take_session())));
        let owned = slot.clone();
        let result = self
            .sender
            .send(
                mail,
                Some(Box::new(move |raw| {
                    Box::pin(async move {
                        let mut client = owned.take().unwrap();
                        let result = client.save_sent(&raw).await;
                        owned.replace(Some(client));
                        result.map_err(|e| e.to_string())
                    })
                })),
            )
            .await;
        if let Some(client) = slot.take() {
            self.mail = client
        }
        Ok(result?)
    }
}
fn matching(rows: &[Doc], name: &str) -> Option<Doc> {
    rows.iter()
        .find(|f| f.text("name") == name)
        .or_else(|| {
            rows.iter()
                .find(|f| f.text("name").eq_ignore_ascii_case(name))
        })
        .or_else(|| {
            rows.iter()
                .find(|f| !name.is_empty() && f.text("role").eq_ignore_ascii_case(name))
        })
        .cloned()
}
fn pg_time(seconds: i64) -> Timestamp {
    Timestamp(seconds.saturating_sub(946684800).saturating_mul(1_000_000))
}
impl Mailbox {
    pub fn address(&self) -> &str {
        &self.account
    }
    pub fn transaction(mut self, tx: &str) -> Self {
        self.tx_id = tx.into();
        self
    }
    pub(super) async fn connection(&self) -> Result<Lease> {
        let c = Box::pin(self.s.acquire(&self.owner, &self.actor)).await?;
        if c.address != self.account {
            return Err(Error::AccountChanged);
        }
        Ok(c)
    }
    async fn live_folders(&self) -> Result<Vec<Doc>> {
        let rows = self.connection().await?.mail.folders().await?;
        let mut stored: HashMap<_, _> = self
            .s
            .folders(&self.owner, &self.account)
            .await?
            .into_iter()
            .map(|d| (d.text("name"), d))
            .collect();
        Ok(rows
            .into_iter()
            .map(|f| {
                let mut d = stored.remove(&f.name).unwrap_or_default();
                d.set("name", &f.name);
                d.set("role", &f.role);
                d
            })
            .collect())
    }
    async fn folders(&self) -> Result<Vec<Doc>> {
        if self.actor.starts_with("mcp:") {
            let status = self.s.status(&self.owner, &self.account).await?;
            if status.text("phase") != "live" || status.text("_account") != self.account {
                return self.live_folders().await;
            }
        }
        self.s.wait_ready(&self.owner).await?;
        self.s.folders(&self.owner, &self.account).await
    }
    pub async fn list_folders(&self) -> Result<Vec<String>> {
        Ok(self
            .folders()
            .await?
            .iter()
            .map(|d| d.text("name"))
            .collect())
    }
    pub async fn uid_validity(&self, folder: &str) -> Result<u32> {
        Ok(self.connection().await?.mail.uid_validity(folder).await?)
    }
    async fn search_folders(&self, name: &str) -> Result<Vec<Doc>> {
        let mut rows = self.folders().await?;
        if name == "*" || name.eq_ignore_ascii_case("all") {
            rows.retain(|d| {
                !matches!(
                    d.text("role").to_ascii_lowercase().as_str(),
                    "trash" | "junk"
                )
            });
            return Ok(rows);
        }
        if let Some(f) = matching(&rows, name) {
            return Ok(vec![f]);
        }
        if let Some(f) = matching(&self.live_folders().await?, name) {
            return Ok(vec![f]);
        }
        Err(Error::Message(format!(
            "folder {name:?} not found; use list_folders"
        )))
    }
    pub async fn search_emails(
        &self,
        folder: &str,
        query: &str,
        filters: &EmailFilters,
    ) -> Result<(Vec<Email>, usize)> {
        self.page(folder, query, filters, false).await
    }
    pub async fn count_emails(&self, folder: &str, filters: &EmailFilters) -> Result<usize> {
        Ok(self.page(folder, "", filters, true).await?.1)
    }
    async fn page(
        &self,
        folder: &str,
        query: &str,
        f: &EmailFilters,
        count: bool,
    ) -> Result<(Vec<Email>, usize)> {
        let folders = self.search_folders(folder).await?;
        let names: Vec<_> = folders.iter().map(|d| d.text("name")).collect();
        let mut total = 0;
        if names.is_empty() {
            return Ok((vec![], 0));
        }
        if !query.is_empty() || folders.iter().any(|d| !yes(d, "complete")) {
            let mut c = self.connection().await?;
            if count {
                for name in names {
                    total += c.mail.count_emails(&name, f).await?
                }
                return Ok((vec![], total));
            }
            return Ok(c.mail.search_folder_page(&names, query, f).await?);
        }
        let list: Vec<_> = names.iter().map(String::as_str).collect();
        let since = f.since.map(pg_time).or_else(|| {
            (f.last_days > 0).then(|| {
                pg_time(outbox::now().unix_micros() / 1_000_000 - i64::from(f.last_days) * 86400)
            })
        });
        let before = f.before.map(pg_time);
        let mut db = pg::get().await?;
        sql::count_messages(
            &mut db,
            &self.owner,
            &self.account,
            Some(&list),
            since,
            before,
            f.unread_only,
            |r| total = r.total as usize,
        )
        .await?;
        let mut rows = Rows::default();
        if !count && f.offset < total {
            sql::list_messages(
                &mut db,
                &self.owner,
                &self.account,
                Some(&list),
                since,
                before,
                f.unread_only,
                f.sort_by_date || names.len() > 1,
                i64::try_from(f.offset).unwrap_or(i64::MAX),
                (f.limit > 0).then(|| i64::try_from(f.limit).unwrap_or(i64::MAX)),
                |r| rows.add(r.data.0),
            )
            .await?;
        }
        drop(db);
        let mut budget = 128usize << 20;
        let mut emails = Vec::new();
        for row in rows.finish()? {
            let mail = email(&row)?;
            budget = budget
                .checked_sub(mail.metadata_bytes())
                .ok_or(imap::Error::Limit("SEARCH results"))?;
            emails.push(mail)
        }
        Ok((emails, total))
    }
    pub async fn cached_email(
        &self,
        folder: &str,
        id: &str,
        validity: u32,
    ) -> Result<Option<Email>> {
        let mut raw = None;
        let key = store::message_key(&self.owner, &self.account, folder, validity, id);
        sql::cached(
            &mut *pg::get().await?,
            &self.owner,
            &self.account,
            &key,
            |r| raw = Some(r.data.0.to_owned()),
        )
        .await?;
        if let Some(data) = raw {
            return rt::blocking(move || email(&Doc::parse(&data)?).map(Some)).await?;
        }
        Ok(None)
    }
    pub async fn get_email(&self, folder: &str, id: &str) -> Result<Email> {
        let mut row = None;
        sql::latest(
            &mut *pg::get().await?,
            &self.owner,
            &self.account,
            folder,
            id,
            |r| row = Some((r.data.0.to_owned(), r.body_cached)),
        )
        .await?;
        let metadata = match row {
            Some((data, true)) => return rt::blocking(move || email(&Doc::parse(&data)?)).await?,
            Some((data, false)) => Some(Doc::parse(&data)?),
            None => None,
        };
        let mut e = self.connection().await?.mail.get_email(folder, id).await?;
        e.folder = folder.into();
        if let Some(d) = metadata
            && number::<u32>(&d, "uidValidity") == e.uid_validity
        {
            e.thread_id = d.text("threadId");
            e.list_id = d.text("listId");
            e.unsubscribe = d.text("unsubscribe");
            e.unsubscribe_post = d.text("unsubscribePost")
        }
        if e.size <= 8 << 20 {
            let key = store::message_key(&self.owner, &self.account, folder, e.uid_validity, id);
            let (value, images) = rt::blocking(move || {
                let mut d = Doc::default();
                for (k, v) in &e.inline_images {
                    d.set(k, &mime::BASE64.encode(v))
                }
                let images = if e.inline_images.is_empty() {
                    "null".into()
                } else {
                    d.json()
                };
                (e, images)
            })
            .await?;
            e = value;
            if let Ok(mut db) = pg::get().await {
                let _ = store::cache_body(
                    &mut db,
                    &key,
                    &self.owner,
                    &self.account,
                    &e.body_plain,
                    &e.body_html,
                    &images,
                )
                .await;
            }
        }
        Ok(e)
    }
    pub async fn get_attachment(
        &self,
        folder: &str,
        id: &str,
        filename: &str,
    ) -> Result<mime::Attachment> {
        Ok(self
            .connection()
            .await?
            .mail
            .get_attachment(folder, id, filename)
            .await?)
    }
    /// The UIDVALIDITY stored with this UID. A UID Mail never stored cannot be checked.
    pub async fn stored_validity(&self, folder: &str, id: &str) -> Result<u32> {
        let mut validity = 0;
        sql::latest(
            &mut *pg::get().await?,
            &self.owner,
            &self.account,
            folder,
            id,
            |r| validity = Doc::parse(r.data.0).map_or(0, |d| number(&d, "uidValidity")),
        )
        .await?;
        if validity == 0 {
            return Err(imap::Error::LocationChanged.into());
        }
        Ok(validity)
    }
    pub async fn mark_read(&self, folder: &str, id: &str, validity: u32, read: bool) -> Result<()> {
        self.change(&[folder], false, async |c| {
            Ok(c.mail.mark_read(folder, id, validity, read).await?)
        })
        .await
    }
    pub async fn flag_email(
        &self,
        folder: &str,
        id: &str,
        validity: u32,
        kind: &str,
        color: &str,
    ) -> Result<()> {
        self.change(&[folder], false, async |c| {
            Ok(c.mail.flag_email(folder, id, validity, kind, color).await?)
        })
        .await
    }
    pub async fn move_email(&self, from: &str, to: &str, id: &str, validity: u32) -> Result<()> {
        self.move_with_validity(
            &imap::Location {
                folder: from.into(),
                id: id.into(),
                validity,
            },
            to,
        )
        .await
    }
    pub async fn delete_email(
        &self,
        folder: &str,
        id: &str,
        validity: u32,
        permanent: bool,
    ) -> Result<()> {
        if !permanent {
            let trash = self
                .s
                .folders(&self.owner, &self.account)
                .await?
                .iter()
                .find(|f| f.text("role") == "trash")
                .ok_or(Error::Invalid("trash mailbox unavailable"))?
                .text("name");
            return self.move_email(folder, &trash, id, validity).await;
        }
        self.change(&[folder], false, async |c| {
            Ok(c.mail.delete_email(folder, id, validity, true).await?)
        })
        .await
    }
    pub async fn create_folder(&self, name: &str, parent: &str) -> Result<()> {
        self.change(&[], false, async |c| {
            Ok(c.mail.create_folder(name, parent).await?)
        })
        .await
    }
    pub async fn delete_folder(&self, name: &str, force: bool) -> Result<(bool, usize)> {
        if self
            .s
            .folders(&self.owner, &self.account)
            .await?
            .iter()
            .any(|f| f.text("name") == name && !f.text("role").is_empty())
        {
            return Err(Error::Invalid("system mailboxes cannot be deleted"));
        }
        self.change(&[], false, async |c| {
            Ok(c.mail.delete_folder(name, force).await?)
        })
        .await
    }
    pub async fn save_draft(
        &self,
        from: &str,
        to: &[String],
        subject: &str,
        body: &str,
        opts: imap::DraftOptions,
    ) -> Result<String> {
        let draft = self
            .s
            .folders(&self.owner, &self.account)
            .await
            .unwrap_or_default()
            .iter()
            .find(|f| f.text("role") == "drafts")
            .map(|f| f.text("name"));
        let names: Vec<_> = draft.as_deref().into_iter().collect();
        self.change(&names, false, async |c| {
            Ok(c.mail.save_draft(from, to, subject, body, opts).await?)
        })
        .await
    }
    pub async fn send_email(&self, mail: smtp::Outgoing) -> Result<()> {
        self.submit(None, mail).await
    }
    pub async fn reply_to_email(
        &self,
        original: &Email,
        all: bool,
        mail: smtp::Outgoing,
    ) -> Result<()> {
        self.submit(Some((original, all)), mail).await
    }
    async fn submit(&self, reply: Option<(&Email, bool)>, mut mail: smtp::Outgoing) -> Result<()> {
        self.change(&[], false, async |c| {
            mail.from = self.s.sender_identity(&self.owner, &mail.from).await?;
            c.sender
                .set_aliases(vec![mime::parse_address(&mail.from)?.address]);
            if let Some((e, all)) = reply {
                mail = c.sender.reply(
                    &mime::Message {
                        from: e.from.clone(),
                        to: e.to.clone(),
                        cc: e.cc.clone(),
                        subject: e.subject.clone(),
                        message_id: e.message_id.clone(),
                        references: e.references.clone(),
                        ..Default::default()
                    },
                    all,
                    mail,
                )
            }
            c.send(mail).await
        })
        .await
    }
}

#[derive(Default, Debug, PartialEq)]
struct Position {
    folder: String,
    before: u32,
    validity: u32,
}
impl Position {
    fn decode(next: &str) -> Result<Self> {
        if next.is_empty() {
            return Ok(Self::default());
        }
        let valid = || -> Option<Self> {
            if next.len() > 2731 {
                return None;
            }
            let bytes = URL.decode(next).ok()?;
            if bytes.len() > 2048 {
                return None;
            }
            let d = Doc::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
            let folder = d.text("folder");
            let before = d.raw("before").unwrap_or("0").parse().ok()?;
            let validity = d.raw("validity").unwrap_or("0").parse().ok()?;
            if !moves::valid_folder(&folder) || before > 0 && validity == 0 {
                return None;
            }
            Some(Self {
                folder,
                before,
                validity,
            })
        };
        valid().ok_or(Error::InvalidSearchCursor)
    }
    fn encode(folder: &str, before: u32, validity: u32) -> String {
        let mut b = vec![];
        json::str(&mut b, folder.as_bytes());
        let escaped = String::from_utf8(b)
            .unwrap()
            .replace('&', "\\u0026")
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        URL.encode(format!(
            r#"{{"folder":{escaped},"before":{before},"validity":{validity}}}"#
        ))
    }
}
impl Service {
    pub async fn remote_search(
        &self,
        scope: &str,
        account: &str,
        query: &str,
        next: &str,
    ) -> Result<SearchPage> {
        let plan = imap::Query::parse(query)?;
        let mut pos = Position::decode(next)?;
        if query.trim().is_empty() {
            return Err(Error::Invalid("invalid search page"));
        }
        self.wait_ready(scope).await?;
        let mut folders: Vec<_> = self
            .folders(scope, account)
            .await?
            .iter()
            .filter(|f| plan.includes_folder(&f.text("name"), &f.text("role")))
            .map(|d| d.text("name"))
            .collect();
        folders.sort();
        let mut result = SearchPage {
            cursor: self.cursor(scope, account).await?,
            ..Default::default()
        };
        rt::timeout(
            30 * SECOND,
            Box::pin(async {
                let mut c = self.acquire(scope, "web").await?;
                if c.address != account {
                    return Err(Error::Invalid("iCloud account changed"));
                }
                store::check_rename(&mut *pg::get().await?, scope, account).await?;
                let start = if pos.folder.is_empty() {
                    0
                } else if let Ok(i) = folders.binary_search(&pos.folder) {
                    i
                } else {
                    result.reset = true;
                    return Ok(result);
                };
                for (i, name) in folders.iter().enumerate().skip(start) {
                    let filters = EmailFilters {
                        advanced: true,
                        limit: 200,
                        before_uid: pos.before,
                        expected_validity: pos.validity,
                        ..Default::default()
                    };
                    let page = match c.mail.search_page(name, query, &filters).await {
                        Err(imap::Error::LocationChanged) => {
                            result.reset = true;
                            return Ok(result);
                        }
                        res => res?,
                    };
                    pos = Position::default();
                    if page.messages.is_empty() && page.next_uid == 0 {
                        continue;
                    }
                    if page.next_uid > 0 {
                        result.next = Position::encode(name, page.next_uid, page.uid_validity)
                    } else if let Some(n) = folders.get(i + 1) {
                        result.next = Position::encode(n, 0, 0)
                    }
                    result.more = !result.next.is_empty();
                    let keys: Vec<_> = page
                        .messages
                        .iter()
                        .map(|e| store::message_key(scope, account, name, e.uid_validity, &e.id))
                        .collect();
                    let mut stored: HashMap<_, _> = monitor::metadata(scope, account, &keys)
                        .await?
                        .into_iter()
                        .map(|d| (d.text("key"), d))
                        .collect();
                    for (e, key) in page.messages.into_iter().zip(keys) {
                        if !plan.matches_metadata(&e) {
                            continue;
                        }
                        let mut d = if let Some(mut d) = stored.remove(&key) {
                            update_flags(&mut d, &e)?;
                            d
                        } else {
                            let mut d = document(&e)?;
                            d.set("key", &key);
                            d.set("threadId", &key);
                            d.set("folder", name);
                            d.set("actor", "");
                            d.set("_owner", scope);
                            d.set("_account", account);
                            d
                        };
                        d.remove("bodyPlain");
                        d.remove("bodyHTML");
                        set(&mut d, "syncId", result.cursor)?;
                        result.messages.push(d)
                    }
                    break;
                }
                result.messages.sort_by_cached_key(|d| {
                    (
                        std::cmp::Reverse(date(&d.text("date")).map(|v| v.0)),
                        d.text("key"),
                    )
                });
                Ok(result)
            }),
        )
        .await?
    }
    pub async fn undo_activity(&self, scope: &str, account: &str, sequence: i64) -> Result<()> {
        let mut row = None;
        sql::undo_activity(&mut *pg::get().await?, scope, account, sequence, |r| {
            row = Some((
                r.move_transaction.to_owned(),
                r.op == "put",
                Doc::parse(r.data.0),
            ))
        })
        .await?;
        let (movement, put, data) = row.ok_or(store::Error::Missing)?;
        let mailbox = self.mailbox(scope, "web").await?;
        if mailbox.account != account {
            return Err(Error::Invalid("iCloud account changed"));
        }
        if !movement.is_empty() {
            return mailbox.undo_move(&movement).await;
        }
        let data = data?;
        let before = Doc::parse(data.raw("before").unwrap_or("{}"))?;
        let after = Doc::parse(data.raw("message").unwrap_or("{}"))?;
        let key = after.text("key");
        if !put || key.is_empty() || before.text("key") != key {
            return Err(Error::Invalid("this activity cannot be reversed"));
        }
        let folder = after.text("folder");
        let id = after.text("id");
        mailbox
            .change(&[&folder], false, async |c| {
                let current = monitor::metadata(scope, account, &[key])
                    .await?
                    .pop()
                    .ok_or(store::Error::Missing)?;
                if number::<i64>(&current, "syncId") != sequence {
                    return Err(Error::Invalid("message changed after this activity"));
                }
                let live = c.mail.get_email(&folder, &id).await?;
                if live.uid_validity != number::<u32>(&after, "uidValidity")
                    || live.unread != yes(&after, "unread")
                    || live.flag_color != after.text("flagColor")
                {
                    return Err(Error::Invalid(
                        "message changed on iCloud after this activity",
                    ));
                }
                let validity = live.uid_validity;
                if yes(&before, "unread") != live.unread {
                    return Ok(c
                        .mail
                        .mark_read(&folder, &id, validity, !yes(&before, "unread"))
                        .await?);
                }
                let color = before.text("flagColor");
                if color != live.flag_color {
                    return Ok(c
                        .mail
                        .flag_email(
                            &folder,
                            &id,
                            validity,
                            if color.is_empty() {
                                "none"
                            } else {
                                "follow-up"
                            },
                            &color,
                        )
                        .await?);
                }
                Err(Error::Invalid(
                    "this activity has no reversible flag change",
                ))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_boundary_and_folder_resolution() {
        let next = Position::encode("R&D", 302, 7);
        assert_eq!(
            URL.decode(&next).unwrap(),
            br#"{"folder":"R\u0026D","before":302,"validity":7}"#
        );
        assert_eq!(
            Position::decode(&next).unwrap(),
            Position {
                folder: "R&D".into(),
                before: 302,
                validity: 7
            }
        );
        for value in [
            "bad",
            "-1:0",
            "999:0",
            &Position::encode("INBOX", 1, 0),
            &Position::encode("a\n", 0, 0),
            &"a".repeat(2732),
        ] {
            assert!(matches!(
                Position::decode(value),
                Err(Error::InvalidSearchCursor)
            ))
        }
        let folders =
            Doc::array(r#"[{"name":"Deleted","role":"trash"},{"name":"Trash"},{"name":"trash"}]"#)
                .unwrap();
        assert_eq!(matching(&folders, "trash").unwrap().text("name"), "trash");
        assert_eq!(matching(&folders, "TRASH").unwrap().text("name"), "Trash");
        assert_eq!(
            matching(&folders[..1], "trash").unwrap().text("name"),
            "Deleted"
        );
    }
    #[test]
    fn cache_roundtrip_preserves_zone_flags_and_inline_images() {
        let e = Email {
            id: "7".into(),
            date: Some(1_750_000_000),
            date_offset: -12600,
            flags: vec!["flag".into()],
            mod_seq: u64::MAX,
            body_html: "<b>Hello</b>".into(),
            inline_images: HashMap::from([("img".into(), vec![1, 255, 42])]),
            attachments: vec![imap::Attachment {
                filename: "a.pdf".into(),
                size: 100,
            }],
            ..Default::default()
        };
        assert_eq!(email(&document(&e).unwrap()).unwrap(), e);
        assert_eq!(date("1970-01-01T00:00:00Z"), Some((0, 0)));
        assert!(date("0001-01-01T00:00:00Z").is_none());
    }
}
