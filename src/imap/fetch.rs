use super::*;
use std::collections::HashSet;

const METADATA: &str = "ENVELOPE INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER.FIELDS (References In-Reply-To List-Id List-Unsubscribe List-Unsubscribe-Post Auto-Submitted MIME-Version Content-Type Content-Transfer-Encoding)] BODY.PEEK[TEXT]<0.512>";
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fetch {
    Flags,
    Metadata,
    Header,
    Search,
}

fn addresses(list: &Value, sync: bool) -> Result<Vec<String>> {
    if !matches!(list, Value::Nil | Value::List(_)) {
        return Err(Error::MalformedFetch);
    }
    let mut out = Vec::new();
    for item in list.list() {
        let [name, _, local, host] = item.list() else {
            return Err(Error::MalformedFetch);
        };
        if sync && (local.text().is_empty() || host.text().is_empty()) {
            continue;
        }
        let addr = format!("{}@{}", local.text(), host.text());
        let name = mime::decode_header(name.text());
        out.push(if name.is_empty() {
            addr
        } else if sync {
            format!(
                "\"{}\" <{addr}>",
                name.replace('\\', "\\\\").replace('"', "\\\"")
            )
        } else {
            format!("{name} <{addr}>")
        });
    }
    Ok(out)
}
fn envelope(email: &mut Email, value: &Value, sync: bool) -> Result<()> {
    let [date, subject, from, _, _, to, cc, bcc, reply, id] = value.list() else {
        return Err(Error::MalformedFetch);
    };
    if let Some(t) = mime::parse_date(date.text()) {
        email.date = Some(t);
        email.date_offset = mime::date_offset(date.text())
    }
    email.subject = mime::decode_header(subject.text());
    email.from = addresses(from, sync)?
        .into_iter()
        .next()
        .unwrap_or_default();
    email.to = addresses(to, sync)?;
    email.cc = addresses(cc, sync)?;
    email.bcc = addresses(bcc, sync)?;
    if sync {
        email.message_id = mime::message_ids(id.text())
            .into_iter()
            .next()
            .unwrap_or_default();
        email.references = mime::message_ids(reply.text());
    } else {
        email.message_id = id.text().into();
        if !reply.text().is_empty() {
            email.references.push(reply.text().into())
        }
        email.snippet = if email.subject.len() > 200 {
            format!(
                "{}...",
                &email.subject[..email.subject.floor_char_boundary(197)]
            )
        } else {
            email.subject.clone()
        };
    }
    Ok(())
}
// RFC 3501: only leaves carry sizes. Prefer disposition FILENAME over content-type NAME.
fn attachments(v: &Value, out: &mut Vec<Attachment>) {
    let part = v.list();
    if matches!(part.first(), Some(Value::List(_))) {
        for child in part.iter().take_while(|v| matches!(v, Value::List(_))) {
            attachments(child, out)
        }
        return;
    }
    if part.len() < 7 {
        return;
    }
    let mut disposition = 8;
    if part[0].is("TEXT") {
        disposition += 1
    } else if part[0].is("MESSAGE") && part[1].is("RFC822") && part.len() >= 10 {
        attachments(&part[8], out);
        disposition += 3;
    }
    let params = part
        .get(disposition)
        .and_then(|v| v.list().get(1))
        .map_or(&[][..], Value::list);
    let mut name = field(params, "FILENAME").text();
    if name.is_empty() {
        name = field(part[2].list(), "NAME").text()
    }
    if !name.is_empty() {
        out.push(Attachment {
            filename: mime::decode_header(name),
            size: part[6].number().unwrap_or(0),
        })
    }
}
fn apply_message(email: &mut Email, m: mime::Message) {
    email.from = m.from;
    email.to = m.to;
    email.cc = m.cc;
    email.bcc = m.bcc;
    email.subject = m.subject;
    if m.date.is_some() {
        email.date = m.date;
        email.date_offset = m.date_offset;
    }
    email.message_id = m.message_id;
    email.references = m.references;
    email.body_plain = m.body_plain;
    email.body_html = m.body_html;
    email.snippet = m.snippet;
    email.inline_images = m.inline_images;
    email.attachments = m
        .attachments
        .into_iter()
        .map(|a| Attachment {
            filename: a.filename,
            size: a.content.len() as i64,
        })
        .collect();
}
fn metadata(row: Row, folder: &str, validity: u32, kind: Fetch) -> Result<Email> {
    let fields = row.fields();
    let uid: u32 = field(fields, "UID").number()?;
    let flags = field(fields, "FLAGS").flags();
    let mut email = Email {
        id: uid.to_string(),
        uid_validity: validity,
        unread: !has(&flags, r"\Seen"),
        flag_color: flag_color(&flags).into(),
        ..Default::default()
    };
    if kind == Fetch::Search {
        envelope(&mut email, field(fields, "ENVELOPE"), false)?;
        attachments(field(fields, "BODYSTRUCTURE"), &mut email.attachments);
        return Ok(email);
    }
    email.flags = flags;
    email.folder = folder.into();
    if let Some(n) = field(fields, "MODSEQ").list().first() {
        email.mod_seq = n.number()?
    }
    if kind == Fetch::Flags {
        email.recipients_null = true;
        return Ok(email);
    }
    let internal = field(fields, "INTERNALDATE").text();
    email.date = mime::parse_date(internal);
    email.date_offset = mime::date_offset(internal);
    email.size = field(fields, "RFC822.SIZE").number().unwrap_or(0);
    let mut header = &[][..];
    let mut text = &[][..];
    for pair in fields.as_chunks::<2>().0 {
        let key = pair[0].text();
        if key
            .get(..11)
            .is_some_and(|s| s.eq_ignore_ascii_case("BODY[HEADER"))
        {
            header = pair[1].bytes()
        } else if pair[0].is("BODY[TEXT]<0>") || pair[0].is("BODY[TEXT]") {
            text = pair[1].bytes()
        }
    }
    if kind == Fetch::Header {
        if header.is_empty() {
            return Err(Error::MissingBody);
        }
        apply_message(&mut email, mime::parse_headers(header)?);
    } else {
        envelope(&mut email, field(fields, "ENVELOPE"), true)?;
        email.snippet = mime::sync_snippet(header, &text[..text.len().min(512)]);
    }
    let h = mime::sync_headers(header);
    if let Some(refs) = h.references {
        email.references = refs
    }
    email.list_id = h.list_id;
    email.unsubscribe = h.unsubscribe;
    email.unsubscribe_post = h.unsubscribe_post;
    email.auto_submitted = h.auto_submitted;
    email.has_attachments = h.has_attachments;
    Ok(email)
}
fn uid_set(ids: &[u32]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < ids.len() {
        let start = ids[i];
        i += 1;
        while i < ids.len() && ids[i] - ids[i - 1] == 1 {
            i += 1;
        }
        let end = ids[i - 1];
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
    }
    parts.join(",")
}
impl<W: Wire> Client<W> {
    pub(super) async fn batch(
        &mut self,
        ids: &[u32],
        since: u64,
        kind: Fetch,
    ) -> Result<Vec<Email>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        if ids.len() > 1000 || ids.contains(&0) {
            return Err(Error::Invalid("invalid UID batch".into()));
        }
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut cmd = format!("UID FETCH {} (UID FLAGS", uid_set(&ids));
        let cond = self.cond_store()
            && self.selected.highest_mod_seq > 0
            && matches!(kind, Fetch::Flags | Fetch::Metadata);
        if cond {
            cmd.push_str(" MODSEQ");
        }
        match kind {
            Fetch::Flags => (),
            // iCloud's malformed BODYSTRUCTURE must not break metadata sync.
            Fetch::Metadata => {
                cmd.push(' ');
                cmd.push_str(METADATA)
            }
            Fetch::Header => cmd.push_str(" INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER]"),
            Fetch::Search => cmd.push_str(" ENVELOPE BODYSTRUCTURE"),
        }
        cmd.push(')');
        if cond && since > 0 {
            cmd.push_str(&format!(" (CHANGEDSINCE {since})"));
        }
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        let mut bytes = 0;
        self.run(&cmd, None, |client, row| {
            if row.kind != "FETCH" {
                return Ok(());
            }
            let fields = row.fields();
            let Ok(uid) = field(fields, "UID").number::<u32>() else {
                return client.unsolicited(&row, "");
            };
            if ids.binary_search(&uid).is_err() {
                return client.unsolicited(&row, "");
            }
            if kind != Fetch::Flags
                && fields
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|p| p[0].is("UID") || p[0].is("FLAGS") || p[0].is("MODSEQ"))
            {
                return client.unsolicited(&row, "");
            }
            if !matches!(field(fields, "FLAGS"), Value::List(_)) || !seen.insert(uid) {
                return Err(Error::MalformedFetch);
            }
            bytes += row.size;
            if bytes > 16 << 20 {
                return Err(Error::Limit("metadata"));
            }
            rows.push(row);
            Ok(())
        })
        .await?;
        let folder = self.selected.name.clone();
        let validity = self.selected.uid_validity;
        let convert = move || {
            rows.into_iter()
                .map(|r| metadata(r, &folder, validity, kind))
                .collect()
        };
        if kind == Fetch::Flags && bytes < 65536 {
            convert()
        } else {
            rt::blocking(convert).await?
        }
    }
    pub async fn fetch(
        &mut self,
        folder: &str,
        ids: &[u32],
        since: u64,
        flags_only: bool,
    ) -> Result<Vec<Email>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        self.select(folder).await?;
        self.batch(
            ids,
            since,
            if flags_only {
                Fetch::Flags
            } else {
                Fetch::Metadata
            },
        )
        .await
    }
    pub async fn fetch_envelope(&mut self, folder: &str, uid: u32) -> Result<Email> {
        self.select(folder).await?;
        self.batch(&[uid], 0, Fetch::Header)
            .await?
            .pop()
            .ok_or_else(|| Error::Invalid("raw header FETCH returned no matching UID".into()))
    }
    pub async fn fetch_resilient(
        &mut self,
        folder: &str,
        ids: &[u32],
        since: u64,
        flags_only: bool,
    ) -> Result<(Vec<Email>, HashSet<u32>)> {
        let mut out = Vec::new();
        let mut broken = HashSet::new();
        let mut budget = MAX_RESULT_BYTES;
        for chunk in ids.chunks(if flags_only { 1000 } else { 50 }) {
            let mut work = vec![chunk];
            while let Some(batch) = work.pop() {
                let start = out.len();
                match self.fetch(folder, batch, since, flags_only).await {
                    Ok(rows) => out.extend(rows),
                    Err(Error::MalformedFetch) if !self.closed() => {
                        if batch.len() == 1 {
                            out.push(self.fetch_envelope(folder, batch[0]).await?);
                            broken.insert(batch[0]);
                        } else {
                            let (left, right) = batch.split_at(batch.len() / 2);
                            work.extend([right, left]);
                        }
                    }
                    Err(e) => return Err(e),
                }
                for mail in &out[start..] {
                    budget = budget
                        .checked_sub(mail.metadata_bytes())
                        .ok_or(Error::Limit("FETCH results"))?;
                }
            }
        }
        Ok((out, broken))
    }
    /// IMAP identity/flags plus parsed MIME, including attachment bytes, for SMTP replies and forwarding.
    /// A nonzero validity must match the generation before fetching the message.
    // Never request ENVELOPE here: malformed iCloud strings must not hide mail.
    pub async fn message(
        &mut self,
        folder: &str,
        id: &str,
        validity: u32,
    ) -> Result<(Email, mime::Message)> {
        let uid = parse_uid(id)?;
        let info = self.select_for_mail(folder).await?;
        if validity != 0 && info.uid_validity != validity {
            return Err(Error::LocationChanged);
        }
        let mut body = None;
        let mut flags = Vec::new();
        let mut found = false;
        self.run(
            &format!(
                "UID FETCH {uid} (FLAGS UID BODY.PEEK[]<0.{}>)",
                MAX_MESSAGE + 1
            ),
            None,
            |_, mut row| {
                if row.kind != "FETCH" || field(row.fields(), "UID").number().ok() != Some(uid) {
                    return Ok(());
                }
                found = true;
                flags = field(row.fields(), "FLAGS").flags();
                if let Some(Value::List(fields)) = row.data.first_mut() {
                    for pair in fields.as_chunks_mut::<2>().0 {
                        if (pair[0].is("BODY[]<0>") || pair[0].is("BODY[]"))
                            && let Value::Bytes(data) = &mut pair[1]
                        {
                            if data.len() > MAX_MESSAGE {
                                return Err(Error::MessageTooLarge);
                            }
                            body = Some(std::mem::take(data));
                        }
                    }
                }
                Ok(())
            },
        )
        .await
        .map_err(|e| e.context("failed to fetch message"))?;
        if !found {
            return Err(Error::NotFound);
        }
        let raw = body.ok_or(Error::MissingBody)?;
        let message = rt::blocking(move || mime::parse(&raw))
            .await?
            .map_err(|e| Error::Invalid(format!("failed to parse email body: {e}")))?;
        let email = Email {
            id: uid.to_string(),
            uid_validity: info.uid_validity,
            unread: !has(&flags, r"\Seen"),
            flag_color: flag_color(&flags).into(),
            ..Default::default()
        };
        Ok((email, message))
    }
    pub async fn get_email(&mut self, folder: &str, id: &str) -> Result<Email> {
        self.email_at(folder, id, 0).await
    }
    pub(super) async fn email_at(
        &mut self,
        folder: &str,
        id: &str,
        validity: u32,
    ) -> Result<Email> {
        let (mut email, message) = self.message(folder, id, validity).await?;
        apply_message(&mut email, message);
        Ok(email)
    }
    pub async fn get_attachment(
        &mut self,
        folder: &str,
        id: &str,
        filename: &str,
    ) -> Result<mime::Attachment> {
        self.message(folder, id, 0)
            .await?
            .1
            .attachments
            .into_iter()
            .find(|a| a.filename == filename)
            .ok_or_else(|| Error::Invalid(format!("attachment '{filename}' not found in email")))
    }
}
