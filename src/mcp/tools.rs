use super::*;
use crate::mime;

fn folder_name(s: &str) -> Result<()> {
    let problem = if s.is_empty() {
        "be empty"
    } else if s.contains('\0') {
        "contain null bytes"
    } else if s.contains("..") {
        "contain '..'"
    } else if s.contains(['*', '%']) {
        "contain wildcards (* or %)"
    } else if s.bytes().any(|b| b < 32) {
        "contain control characters"
    } else {
        return Ok(());
    };
    Err(format!("folder name must not {problem}"))
}
fn addresses(args: &Doc, key: &str) -> Result<Vec<String>> {
    let invalid = || {
        wire::property(
            key,
            "oneOf: did not validate against any of [<anonymous schema> <anonymous schema>]",
        )
    };
    let mut list = match args.raw(key) {
        None => vec![],
        Some("\"\"") => return Err(invalid()),
        Some(v) if v.starts_with('"') => vec![args.text(key)],
        Some(v) if v.starts_with('[') => args.strings(key).map_err(|_| invalid())?,
        _ => return Err(invalid()),
    };
    list.retain(|a| !a.is_empty());
    if key == "to" && list.is_empty() {
        return Err("to is required".into());
    }
    for addr in &list {
        if mime::parse_address(addr).is_err() {
            let why = if !addr.contains('@') {
                "missing '@' or angle-addr"
            } else {
                "invalid address"
            };
            return Err(format!("invalid {key} email address '{addr}': mail: {why}"));
        }
    }
    Ok(list)
}

pub(super) fn validate(args: &Doc) -> Result<()> {
    for key in [
        "email_id",
        "name",
        "to_folder",
        "filename",
        "subject",
        "body",
    ] {
        if args.raw(key) == Some("\"\"") {
            return Err(wire::property(
                key,
                "minLength: \"\" contains 0 Unicode code points, fewer than 1",
            ));
        }
    }
    for (key, values) in [
        ("flag", "follow-up important deadline none"),
        ("color", "red orange yellow green blue purple"),
    ] {
        if args.raw(key).is_some() {
            let value = args.text(key);
            if !values.split_whitespace().any(|v| v == value) {
                return Err(wire::property(
                    key,
                    &format!("enum: {value} does not equal any of: [{values}]"),
                ));
            }
        }
    }
    if args.raw("name").is_some() {
        folder_name(&args.text("name"))?;
        let parent = args.text("parent");
        if !parent.is_empty() {
            folder_name(&parent).map_err(|e| format!("invalid parent: {e}"))?
        }
    }
    if args.raw("filename").is_some() {
        if args.text("email_id").bytes().any(|b| b.is_ascii_control()) {
            return Err("email_id contains invalid characters".into());
        }
        let file = args.text("filename");
        if file.contains('\0') {
            return Err("filename must not contain null bytes".into());
        }
        if file.contains(['/', '\\']) {
            return Err("filename must not contain path separators".into());
        }
        if file.contains("..") {
            return Err("filename must not contain '..'".into());
        }
        if !args.text("save_path").is_empty() {
            return Err(
                "save_path is unavailable on the server; omit it to receive the attachment data"
                    .into(),
            );
        }
    }
    Ok(())
}

pub(super) fn outgoing(args: &Doc) -> Result<smtp::Outgoing> {
    let subject = args.text("subject");
    let body = args.text("body");
    if subject.len() > 998 {
        return Err("subject exceeds maximum length of 998 characters".into());
    }
    if body.len() > 10 << 20 {
        return Err("body exceeds maximum size of 10485760 bytes".into());
    }
    Ok(smtp::Outgoing {
        to: addresses(args, "to")?,
        cc: addresses(args, "cc")?,
        bcc: addresses(args, "bcc")?,
        subject,
        body,
        html: args.raw("html") == Some("true"),
        ..Default::default()
    })
}

fn failed(action: &str, e: sync::Error) -> String {
    format!("failed to {action}: {}", error(e))
}

pub(super) async fn read(
    name: &str,
    args: &Doc,
    info: &auth::Mailbox,
    m: &mut Account,
) -> Result<String> {
    let id = args.text("email_id");
    let folder = folder(args, "folder");
    let info = info.clone();
    if name == "get_email" {
        let mut email = command!(m, get_email(&folder, &id)).map_err(|e| failed("get email", e))?;
        email.mailbox = info.address;
        email.provider = info.provider;
        return rt::blocking(move || {
            let mut out = vec![];
            email.write_json(&mut out);
            String::from_utf8(out).unwrap()
        })
        .await
        .map_err(|_| INTERNAL.into());
    }
    let attachment = command!(m, get_attachment(&folder, &id, &args.text("filename")))
        .map_err(|e| failed("get attachment", e))?;
    rt::blocking(move || {
        let mut out = Doc::default();
        tag(&mut out, &info);
        flag(&mut out, "success", true);
        out.set("filename", &attachment.filename);
        out.set("mime_type", &attachment.mime_type);
        number(&mut out, "size", attachment.content.len());
        flag(&mut out, "saved", false);
        let mut raw = out.json();
        raw.pop();
        raw.push_str(",\"data\":\"");
        mime::BASE64.encode_append(&attachment.content, &mut raw);
        raw.push_str("\"}");
        raw
    })
    .await
    .map_err(|_| INTERNAL.into())
}

fn sent(out: &mut Doc, action: &str, result: sync::Result<()>) -> Result<()> {
    match result {
        Ok(()) => flag(out, "saved_to_sent", true),
        Err(sync::Error::Smtp(smtp::Error::SentCopy(_))) => {
            flag(out, "saved_to_sent", false);
            out.set("warning","SMTP accepted the email, but its Sent copy could not be saved. Do not resend; that would send a duplicate.");
        }
        Err(e) => return Err(failed(action, e)),
    }
    Ok(())
}
fn preview(mail: &smtp::Outgoing) -> String {
    let mut raw = format!("To: {}\n", mail.to.join(", "));
    if !mail.cc.is_empty() {
        raw.push_str(&format!("CC: {}\n", mail.cc.join(", ")))
    }
    raw.push_str(&format!("Subject: {}\nBody: ", mail.subject));
    let body = mail.body.as_bytes();
    if raw.len() + body.len() <= 200 {
        raw.push_str(&mail.body);
        return raw;
    }
    let mut raw = raw.into_bytes();
    raw.extend_from_slice(&body[..body.len().min(197)]);
    format!("{}...", String::from_utf8_lossy(&raw[..197]))
}

pub(super) async fn write(
    name: &str,
    args: Doc,
    info: auth::Mailbox,
    mut m: Account,
    mail: Option<smtp::Outgoing>,
) -> Result<String> {
    let mut out = Doc::default();
    tag(&mut out, &info);
    flag(&mut out, "success", true);
    let id = args.text("email_id");
    let source = folder(&args, "folder");
    if !id.is_empty() && name != "reply_email" {
        out.set("email_id", &id)
    }
    let message = match name {
        "send_email" => {
            let mut mail = mail.unwrap();
            mail.from = info.address;
            let message = format!("Email sent successfully to [{}]", mail.to.join(" "));
            out.set("subject", &mail.subject);
            sent(&mut out, "send email", command!(&mut m, send_email(mail)))?;
            message
        }
        "reply_email" => {
            let original = command!(&mut m, get_email(&source, &id))
                .map_err(|e| failed("get original email", e))?;
            let all = args.raw("reply_all") == Some("true");
            let mail = smtp::Outgoing {
                body: args.text("body"),
                html: args.raw("html") == Some("true"),
                ..Default::default()
            };
            sent(
                &mut out,
                "send reply",
                command!(&mut m, reply_to_email(&original, all, mail)),
            )?;
            out.set("original_subject", &original.subject);
            if all {
                "Reply All sent successfully"
            } else {
                "Reply sent successfully"
            }
            .into()
        }
        "draft_email" => {
            let mail = mail.unwrap();
            out.set("preview", &preview(&mail));
            let mut opts = imap::DraftOptions {
                cc: mail.cc,
                bcc: mail.bcc,
                html: mail.html,
                reply_to_id: args.text("reply_to_id"),
                ..Default::default()
            };
            if !opts.reply_to_id.is_empty() {
                opts.folder = source;
                out.set("reply_to", &opts.reply_to_id)
            }
            let id = command!(
                &mut m,
                save_draft(&info.address, &mail.to, &mail.subject, &mail.body, opts)
            )
            .map_err(|e| failed("save draft", e))?;
            out.set("draft_id", &id);
            "Draft saved successfully".into()
        }
        "mark_read" => {
            let read = args.raw("read") != Some("false");
            let v = command!(&mut m, stored_validity(&source, &id))
                .map_err(|e| failed("mark email", e))?;
            command!(&mut m, mark_read(&source, &id, v, read))
                .map_err(|e| failed("mark email", e))?;
            format!(
                "Email marked as {} successfully",
                if read { "read" } else { "unread" }
            )
        }
        "move_email" => {
            let from = folder(&args, "from_folder");
            let to = args.text("to_folder");
            let v = command!(&mut m, stored_validity(&from, &id))
                .map_err(|e| failed("move email", e))?;
            command!(&mut m, move_email(&from, &to, &id, v))
                .map_err(|e| failed("move email", e))?;
            out.set("from_folder", &from);
            out.set("to_folder", &to);
            format!("Email moved from '{from}' to '{to}' successfully")
        }
        "delete_email" => {
            let permanent = args.raw("permanent") == Some("true");
            let v = command!(&mut m, stored_validity(&source, &id))
                .map_err(|e| failed("delete email", e))?;
            command!(&mut m, delete_email(&source, &id, v, permanent))
                .map_err(|e| failed("delete email", e))?;
            format!(
                "Email {} successfully",
                if permanent {
                    "permanently deleted"
                } else {
                    "moved to trash"
                }
            )
        }
        "flag_email" => {
            let kind = args.text("flag");
            let color = args.text("color");
            let v = command!(&mut m, stored_validity(&source, &id))
                .map_err(|e| failed("flag email", e))?;
            command!(&mut m, flag_email(&source, &id, v, &kind, &color))
                .map_err(|e| failed("flag email", e))?;
            out.set("flag", &kind);
            if !color.is_empty() {
                out.set("color", &color)
            }
            if kind == "none" {
                "Email flags removed successfully".into()
            } else if color.is_empty() {
                format!("Email flagged as {kind} successfully")
            } else {
                format!("Email flagged as {kind} ({color}) successfully")
            }
        }
        "create_folder" => {
            let name = args.text("name");
            let parent = args.text("parent");
            command!(&mut m, create_folder(&name, &parent))
                .map_err(|e| failed("create folder", e))?;
            out.set("folder_name", &name);
            let path = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            out.set("path", &path);
            format!("Folder '{path}' created successfully")
        }
        "delete_folder" => {
            let name = args.text("name");
            let force = args.raw("force") == Some("true");
            out.set("folder_name", &name);
            match command!(&mut m, delete_folder(&name, force)) {
                Ok((empty, count)) => {
                    flag(&mut out, "was_empty", empty);
                    if !empty {
                        number(&mut out, "emails_deleted", count)
                    }
                    format!("Folder '{name}' deleted successfully")
                }
                Err(sync::Error::Imap(imap::Error::FolderNotEmpty { count, .. })) if !force => {
                    flag(&mut out, "success", false);
                    number(&mut out, "email_count", count);
                    format!(
                        "Folder '{name}' is not empty (contains {count} emails). Use force=true to delete anyway."
                    )
                }
                Err(e) => return Err(failed("delete folder", e)),
            }
        }
        _ => return Err(INTERNAL.into()),
    };
    out.set("message", &message);
    Ok(out.json())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_attachment_paths_and_folder_validation() {
        for name in [
            "", "..", "foo/../x", "a\0b", "test*", "test%", "x\ny", "x\ty",
        ] {
            assert!(folder_name(name).is_err());
        }
        assert!(folder_name("Projects/Work").is_ok());
        let mut a = Doc::default();
        a.set("filename", "notes.pdf");
        a.set("email_id", "123");
        assert!(validate(&a).is_ok());
        for value in ["file\0name", "", "a/b", "a\\b", "file..pdf"] {
            a.set("filename", value);
            assert!(validate(&a).is_err());
        }
        a.set("filename", "document.pdf");
        for id in ["", "12\0", "12\n"] {
            a.set("email_id", id);
            assert!(validate(&a).is_err())
        }
        a.set("email_id", "123");
        for path in ["/tmp/file", "relative", "../outside", "a\0b"] {
            a.set("save_path", path);
            assert!(validate(&a).unwrap_err().contains("unavailable"))
        }
    }
    #[test]
    fn recipients_preview_and_limits() {
        let mut args=Doc::parse(r#"{"to":["one@test","two@test",""],"cc":"copy@test","bcc":["hidden@test"],"subject":"Hello","body":"test","html":true}"#).unwrap();
        let mail = outgoing(&args).unwrap();
        assert!(mail.html);
        assert_eq!(mail.to, ["one@test", "two@test"]);
        assert_eq!(mail.bcc, ["hidden@test"]);
        assert_eq!(
            preview(&mail),
            "To: one@test, two@test\nCC: copy@test\nSubject: Hello\nBody: test"
        );
        args.set("body", &"a".repeat(300));
        let p = preview(&outgoing(&args).unwrap());
        assert_eq!(p.len(), 200);
        assert!(p.ends_with("..."));
        args.set("subject", &"x".repeat(998));
        assert!(outgoing(&args).is_ok());
        args.set("subject", &"x".repeat(999));
        assert!(outgoing(&args).is_err());
        args.set("subject", "ok");
        args.set("body", &"a".repeat((10 << 20) + 1));
        assert!(outgoing(&args).is_err());
    }
    #[test]
    fn accepted_mail_is_success_even_when_the_sent_copy_fails() {
        for action in ["send email", "send reply"] {
            let mut out = Doc::default();
            flag(&mut out, "success", true);
            sent(
                &mut out,
                action,
                Err(smtp::Error::SentCopy("IMAP failed".into()).into()),
            )
            .unwrap();
            assert_eq!(out.raw("success"), Some("true"));
            assert_eq!(out.raw("saved_to_sent"), Some("false"));
            assert!(out.text("warning").contains("Do not resend"));
            let e = sent(
                &mut out,
                action,
                Err(smtp::Error::Unknown("submission", std::io::ErrorKind::TimedOut.into()).into()),
            )
            .unwrap_err();
            assert!(e.contains("status unknown"));
        }
    }
}
