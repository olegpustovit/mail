use super::*;
use input::{document, invalid, number, valid_folder, valid_message};
use std::io::Write;

pub(super) fn sized(c: &Ctx, data: Vec<u8>) -> Body {
    let out = c.stream_sized(data.len() as u64);
    Body::Stream(Box::pin(async move {
        for chunk in data.chunks(64 << 10) {
            out.send(chunk).await?
        }
        Ok(())
    }))
}
fn binary(c: &Ctx, ctype: &'static str, data: Vec<u8>) -> Reply {
    Reply {
        status: 200,
        ctype,
        extra: "",
        body: sized(c, data),
    }
}
pub(super) async fn remote(c: &mut Ctx, body: &[u8]) -> Result<Reply> {
    use mime::remote::{Error, fetch};
    let url = document(body, "remote-image")?.text("url");
    let (kind, data) = fetch(&url).await.map_err(|e| {
        error(
            match e {
                Error::Url => 400,
                Error::NotImage => 415,
                _ => 502,
            },
            &e.to_string(),
        )
    })?;
    c.header("Cache-Control", "private, max-age=3600");
    Ok(binary(c, kind, data))
}
fn disposition(kind: &str, name: &str) -> String {
    if name.bytes().any(|b| !(32..=126).contains(&b)) {
        let mut out = format!("{kind}; filename*=utf-8''");
        for b in name.bytes() {
            if b.is_ascii_alphanumeric() || b"!#$&+-.^_\x60|~".contains(&b) {
                out.push(b as char)
            } else {
                out.push_str(&format!("%{b:02X}"))
            }
        }
        out
    } else if !name.is_empty() && !name.bytes().any(|b| b" ()<>@,;:\\\"/[]?=".contains(&b)) {
        format!("{kind}; filename={name}")
    } else {
        format!(
            "{kind}; filename=\"{}\"",
            name.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }
}
// Go's preview allowlist: anything active or binary falls back to a download.
fn preview(data: &[u8]) -> Option<&'static str> {
    let data = &data[..data.len().min(512)];
    for (sig, kind) in [
        (b"\x89PNG\r\n\x1a\n".as_slice(), "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF87a", "image/gif"),
        (b"GIF89a", "image/gif"),
        (b"%PDF-", "application/pdf"),
    ] {
        if data.starts_with(sig) {
            return Some(kind);
        }
    }
    if data.starts_with(b"RIFF") && data.get(8..15) == Some(b"WEBPVP8") {
        return Some("image/webp");
    }
    let s = data.trim_ascii_start();
    if [
        "<!DOCTYPE HTML",
        "<HTML",
        "<HEAD",
        "<SCRIPT",
        "<IFRAME",
        "<H1",
        "<DIV",
        "<FONT",
        "<TABLE",
        "<A",
        "<STYLE",
        "<TITLE",
        "<B",
        "<BODY",
        "<BR",
        "<P",
        "<!--",
    ]
    .iter()
    .any(|tag| {
        matches!(s.get(tag.len()), Some(b' ' | b'>'))
            && s[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
    }) || s.starts_with(b"<?xml")
        || data.starts_with(b"%!PS-Adobe-")
        || data.starts_with(b"BM")
        || data.starts_with(b"ID3")
        || data.starts_with(b"PK\x03\x04")
        || data.starts_with(b"Rar!\x1a\x07")
        || data.starts_with(b"\xff\xfe")
        || data.starts_with(b"\xfe\xff")
    {
        return None;
    }
    (!data.iter().any(|b| matches!(b,0..=8|11|14..=26|28..=31))).then_some("text/plain")
}
fn render(mut email: imap::Email, strip: bool) -> Vec<u8> {
    let content = mime::message_content(&email.body_html, strip, &email.inline_images);
    email.body_html = content.html;
    email.inline_images.clear();
    let mut out = Vec::new();
    email.write_json(&mut out);
    out.pop();
    out.extend_from_slice(br#","remoteImages":["#);
    for (i, img) in content.remote_images.iter().enumerate() {
        if i > 0 {
            out.push(b',')
        }
        write!(
            out,
            r#"{{"id":{},"url":{}}}"#,
            quote(&img.id),
            quote(&img.url)
        )
        .unwrap();
    }
    writeln!(
        out,
        r#"],"trackersStripped":{}}}"#,
        content.trackers_stripped
    )
    .unwrap();
    out
}
fn generation(expected: u32, actual: u32) -> Result<()> {
    if expected == 0 {
        return Err(bad("mailbox_identity_required_refresh_mail"));
    }
    if expected != actual {
        return Err(error(409, "mailbox_changed_refresh_before_retrying"));
    }
    Ok(())
}
async fn validity(m: &sync::Mailbox, folder: &str, expected: u32) -> Result<()> {
    if expected == 0 {
        return Err(bad("mailbox_identity_required_refresh_mail"));
    }
    generation(expected, m.uid_validity(folder).await?)
}
impl Mail<'_> {
    pub(super) async fn read(&self, c: &mut Ctx, route: &str, q: &Params) -> Result<Reply> {
        let (s, o, a) = (self.s, self.scope, self.account);
        let folder = q.get("folder");
        let id = q.get("id");
        let query = q.get("q");
        match route {
            "folders" => {
                s.wait_ready(o).await?;
                let folders = s.folders(o, a).await?;
                let names = folders
                    .iter()
                    .map(|d| quote(&d.text("name")))
                    .collect::<Vec<_>>()
                    .join(",");
                let status = s.status(o, a).await?;
                Ok(json(
                    c,
                    200,
                    format!(
                        r#"{{"folders":[{names}],"details":{},"sync":{}}}"#,
                        docs(&folders),
                        status.public_json()
                    ),
                ))
            }
            "messages" => {
                let folder = if folder.is_empty() { "INBOX" } else { folder };
                let offset = match q.get("offset") {
                    "" => 0,
                    v => v.parse::<i64>().map_err(|_| bad("invalid_query"))?,
                };
                if !valid_folder(folder) || offset < 0 || query.len() > 1000 {
                    return Err(bad("invalid_query"));
                }
                let mut query = query.to_owned();
                if q.get("unread") == "1" {
                    query.push_str(" is:unread")
                }
                s.wait_ready(o).await?;
                let mut known = None;
                let mut unread = 0;
                let mut partial = false;
                for d in s.folders(o, a).await? {
                    if d.text("name") == folder {
                        unread = number(&d, "unread");
                        partial = d.raw("complete") != Some("true");
                        if query.is_empty() {
                            known = Some(i64::from(number(&d, "total")))
                        }
                    }
                }
                let search = store::Search {
                    folder,
                    query: &query,
                    limit: 100,
                    offset,
                    count: known.is_none(),
                };
                let (messages, count) = s.mirror_search(o, a, search).await?;
                let total = known.unwrap_or(count);
                let mut body = Vec::with_capacity(messages.len() + 128);
                body.extend_from_slice(br#"{"emails":["#);
                body.extend_from_slice(&messages);
                drop(messages);
                write!(
                    body,
                    r#"],"total":{total},"unread":{unread},"partial":{partial},"folder":{},"offset":{offset}}}"#,
                    quote(folder)
                )
                .unwrap();
                Ok(json(c, 200, body))
            }
            "search" => {
                if query.is_empty() || imap::Query::parse(query).is_err() {
                    return Err(bad("invalid_search_query"));
                }
                let page = match s.remote_search(o, a, query, q.get("cursor")).await {
                    Err(sync::Error::InvalidSearchCursor) => {
                        return Err(bad("invalid_search_cursor"));
                    }
                    v => v?,
                };
                let reset = if page.reset { r#","reset":true"# } else { "" };
                Ok(json(
                    c,
                    200,
                    format!(
                        r#"{{"messages":{},"syncId":{},"more":{}{reset},"next":{}}}"#,
                        docs(&page.messages),
                        page.cursor,
                        page.more,
                        quote(&page.next)
                    ),
                ))
            }
            "attachment" => {
                let filename = q.get("filename");
                if !valid_message(folder, id) || filename.is_empty() {
                    return Err(bad("invalid_attachment"));
                }
                let m = self.open().await?;
                validity(
                    &m,
                    folder,
                    imap::parse_uid(q.get("validity")).unwrap_or_default(),
                )
                .await?;
                let file = m.get_attachment(folder, id, filename).await?;
                let kind = if q.get("preview") == "1" {
                    preview(&file.content)
                } else {
                    None
                };
                c.header(
                    "Content-Disposition",
                    &disposition(
                        if kind.is_some() {
                            "inline"
                        } else {
                            "attachment"
                        },
                        &file.filename,
                    ),
                );
                Ok(binary(
                    c,
                    kind.unwrap_or("application/octet-stream"),
                    file.content,
                ))
            }
            _ => {
                if !valid_message(folder, id) {
                    return Err(bad("invalid_message"));
                }
                let expected = imap::parse_uid(q.get("validity"))
                    .map_err(|_| bad("mailbox_identity_required_refresh_mail"))?;
                let m = self.open().await?;
                let email = match m.cached_email(folder, id, expected).await? {
                    Some(email) => email,
                    None => {
                        validity(&m, folder, expected).await?;
                        m.get_email(folder, id).await?
                    }
                };
                generation(expected, email.uid_validity)?;
                let strip = s.preferences(o).await?.raw("stripTracking") == Some("true");
                let data = rt::blocking(move || render(email, strip))
                    .await
                    .map_err(|_| error(502, "mail_operation_failed_try_refreshing"))?;
                Ok(binary(c, "application/json", data))
            }
        }
    }
    pub(super) async fn mutate(&self, c: &mut Ctx, body: &[u8]) -> Result<Reply> {
        let d = document(body, "mutate")?;
        let until = d
            .raw("until")
            .filter(|v| *v != "null")
            .map(|_| Service::parse_timestamp(&d.text("until")).map_err(|_| invalid()))
            .transpose()?;
        let tx = d.text("transactionId");
        let original = d.text("originalTransaction");
        let target = d.text("target");
        let color = d.text("color");
        let op = d.text("op");
        let op = op.as_str();
        let loc = imap::Location {
            folder: d.text("folder"),
            id: d.text("id"),
            validity: number(&d, "validity"),
        };
        let (folder, id) = (&loc.folder, &loc.id);
        if tx.len() > 100 {
            return Err(bad("invalid_transaction"));
        }
        let folder_op = matches!(
            op,
            "createFolder" | "deleteFolder" | "renameFolder" | "undoMove"
        );
        if !valid_folder(folder)
            || !folder_op && !valid_message(folder, id)
            || matches!(op, "move" | "renameFolder") && !valid_folder(&target)
            || op == "undoMove" && (original.is_empty() || original.len() > 100)
        {
            return Err(bad("invalid_mutation"));
        }
        if !folder_op
            && !matches!(
                op,
                "read" | "flag" | "move" | "delete" | "snooze" | "unsnooze"
            )
        {
            return Err(bad("unknown_operation"));
        }
        if op == "flag"
            && !matches!(
                color.as_str(),
                "" | "red" | "orange" | "yellow" | "green" | "blue" | "purple" | "gray"
            )
        {
            return Err(bad("invalid_color"));
        }
        let receipt = |c: &mut Ctx, seq: i64| {
            json(
                c,
                200,
                format!(r#"{{"syncId":{seq},"txId":{}}}"#, quote(&tx)),
            )
        };
        if !tx.is_empty() {
            let seq = self
                .s
                .transaction_committed(self.scope, self.account, &tx)
                .await?;
            if seq > 0 {
                return Ok(receipt(c, seq));
            }
        }
        let m = self.open().await?.transaction(&tx);
        if !folder_op {
            validity(&m, folder, loc.validity).await?
        }
        let result = match op {
            "read" => {
                m.mark_read(folder, id, loc.validity, d.raw("read") == Some("true"))
                    .await
            }
            "flag" => {
                m.flag_email(
                    folder,
                    id,
                    loc.validity,
                    if color.is_empty() {
                        "none"
                    } else {
                        "follow-up"
                    },
                    &color,
                )
                .await
            }
            "move" => m.move_with_validity(&loc, &target).await,
            "snooze" => {
                if let Some(t) = until
                    && !Service::valid_snooze_time(t)
                {
                    return Err(bad("choose_a_future_time_within_one_year"));
                }
                m.snooze(&loc, until).await
            }
            "unsnooze" => m.unsnooze(&loc).await,
            "undoMove" => m.undo_move(&original).await,
            "renameFolder" => m.rename_folder(folder, &target).await,
            "delete" => {
                m.delete_email(folder, id, loc.validity, d.raw("permanent") == Some("true"))
                    .await
            }
            "createFolder" => m.create_folder(folder, "").await,
            "deleteFolder" => m.delete_folder(folder, false).await.map(|_| ()),
            _ => return Err(bad("unknown_operation")),
        };
        match result {
            Err(sync::Error::Imap(imap::Error::LocationChanged)) => {
                return Err(error(
                    409,
                    "message_location_changed_refresh_before_retrying",
                ));
            }
            Err(sync::Error::Imap(imap::Error::MarkerUnsupported)) => {
                return Err(bad("mailbox_does_not_support_recoverable_moves"));
            }
            other => other?,
        }
        if tx.is_empty() {
            Ok(reply(204, ""))
        } else {
            Ok(receipt(c, self.s.cursor(self.scope, self.account).await?))
        }
    }
    pub(super) async fn compose(&self, c: &mut Ctx, parsed: input::Submission) -> Result<Reply> {
        let m = match parsed {
            input::Submission::Queue(message) => {
                return match self
                    .s
                    .schedule(self.scope, self.account, message, "web")
                    .await
                {
                    Ok(job) => Ok(json(c, 202, job.public_json())),
                    Err(sync::Error::AccountChanged) => Err(error(409, ACCOUNT_CHANGED)),
                    Err(sync::Error::Store(store::Error::RenamePending)) => {
                        Err(error(503, "folder_rename_recovery_pending"))
                    }
                    Err(_) => Err(bad("message_could_not_be_queued_check_recipients_and_time")),
                };
            }
            input::Submission::Direct(m) => m,
        };
        let input::Compose {
            mut mail,
            draft,
            reply_all,
            reply: source,
            replace,
        } = *m;
        let box_ = self.open().await?;
        if draft && !replace.id.is_empty() {
            validity(&box_, &replace.folder, replace.validity).await?
        }
        if !source.id.is_empty() {
            validity(&box_, &source.folder, source.validity).await?
        }
        if !draft {
            let sent = if source.id.is_empty() {
                if mail.from.is_empty() {
                    mail.from = self.account.into()
                }
                box_.send_email(mail).await
            } else {
                let original = box_.get_email(&source.folder, &source.id).await?;
                box_.reply_to_email(&original, reply_all, mail).await
            };
            return match sent {
                Err(sync::Error::Smtp(smtp::Error::SentCopy(_))) => Ok(json(
                    c,
                    200,
                    r#"{"warning":"sent_but_sent_copy_failed_do_not_resend"}"#,
                )),
                other => {
                    other?;
                    Ok(reply(204, ""))
                }
            };
        }
        let from = self
            .s
            .sender_identity(self.scope, &mail.from)
            .await
            .map_err(|_| bad("invalid_sender_identity"))?;
        let opts = imap::DraftOptions {
            cc: mail.cc,
            bcc: mail.bcc,
            html: mail.html,
            attachments: mail.attachments,
            reply_to_id: source.id,
            folder: source.folder,
            reply_validity: source.validity,
            replace_id: replace.id,
            replace_validity: replace.validity,
        };
        let (id, warning) = match box_
            .save_draft(&from, &mail.to, &mail.subject, &mail.body, opts)
            .await
        {
            Err(sync::Error::Imap(imap::Error::DraftSaved { id, .. })) => {
                (id, "draft_saved_previous_version_could_not_be_removed")
            }
            other => (other?, ""),
        };
        let validity = if valid_folder(&replace.folder) {
            box_.uid_validity(&replace.folder).await.unwrap_or_default()
        } else {
            0
        };
        Ok(json(
            c,
            200,
            format!(
                r#"{{"id":{},"folder":{},"validity":{validity},"warning":"{warning}"}}"#,
                quote(&id),
                quote(&replace.folder)
            ),
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safe_previews() {
        for (v, want) in [
            ("plain text", Some("text/plain")),
            ("<html><script>bad()</script>", None),
            ("<svg onload=bad()></svg>", Some("text/plain")),
            ("  <SCRIPT bad>", None),
            ("%PDF-1.6", Some("application/pdf")),
            ("\0", None),
        ] {
            assert_eq!(preview(v.as_bytes()), want)
        }
        assert_eq!(
            disposition("inline", "note.txt"),
            "inline; filename=note.txt"
        );
        assert_eq!(
            disposition("attachment", "a\nb.txt"),
            "attachment; filename*=utf-8''a%0Ab.txt"
        );
    }
    #[test]
    fn safe_message_and_generation() {
        assert_eq!(generation(7, 8).unwrap_err().0, 409);
        assert_eq!(generation(0, 7).unwrap_err().0, 400);
        let e=imap::Email{body_html:r#"<p onclick="bad()">hi</p><script>bad()</script><a href="javascript:bad()">link</a><img src="https://images.example.test/photo.png"/>"#.into(),..Default::default()};
        let bytes = render(e, true);
        assert!(mote::json::valid(&bytes));
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("bad()"));
        assert!(text.contains("remoteImages") && text.contains("photo.png"));
    }
}
