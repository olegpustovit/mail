//! Decode the browser's closed JSON structs. A missing or null field has its Go zero value.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use mote::json::{self, Val};

pub(super) fn invalid() -> Failure {
    bad("invalid_json")
}
pub(super) fn valid_folder(s: &str) -> bool {
    !s.is_empty() && s.len() <= 1000 && !s.contains(['\0', '\r', '\n'])
}
pub(super) fn valid_message(folder: &str, id: &str) -> bool {
    valid_folder(folder) && imap::parse_uid(id).is_ok()
}
pub(super) fn valid_source(folder: &str, id: &str) -> bool {
    id.is_empty() || valid_message(folder, id)
}
pub(super) fn number(d: &Doc, key: &str) -> u32 {
    d.raw(key).and_then(|v| v.parse().ok()).unwrap_or_default()
}
fn each(raw: &str, kind: &str) -> bool {
    json::array(raw.as_bytes(), |v| match v {
        Val::Raw(item) => check(item, kind),
        Val::Null => true,
        _ => false,
    })
    .is_some()
}
fn check(raw: &str, kind: &str) -> bool {
    let fields = match kind {
        "mutate" => {
            "op folder id target read color permanent transactionId validity until originalTransaction"
        }
        "remote-image" => "url",
        "push" => "subscription name zone",
        "subscription" => "endpoint keys expirationTime",
        "keys" => "auth p256dh",
        "preview" => "rule",
        "apply" => "digest",
        "rule" => "id field match value action target enabled conditions actions",
        "conditions" => "field match value",
        "actions" => "action target",
        "identities" => "address name signature",
        "preferences" => {
            "theme signal density readingFont motion keyPreset keymap notifications quietHours quietStart quietEnd undoSeconds remoteContent allowedSenders stripTracking vip identities rules"
        }
        "outbox" => {
            "to cc bcc subject body replyFolder replyId replyAll sendAt transactionId draftId draftFolder draftValidity replyValidity from html automated attachments"
        }
        "attachments" => "filename mimeType content",
        _ => return false,
    };
    json::object(raw.as_bytes(), |name, value| {
        fields.split_ascii_whitespace().any(|k| k == name) && field(name, value)
    })
    .is_some()
}
fn field(name: &str, v: Val<'_>) -> bool {
    if matches!(v, Val::Null) {
        return true;
    }
    match name {
        "read" | "permanent" | "enabled" | "signal" | "quietHours" | "stripTracking"
        | "replyAll" | "html" | "automated" => matches!(v, Val::Bool(_)),
        "validity" | "draftValidity" | "replyValidity" => {
            matches!(v,Val::Num(n) if n.parse::<u32>().is_ok())
        }
        "undoSeconds" => matches!(v,Val::Num(n) if n.parse::<i64>().is_ok()),
        "expirationTime" => matches!(v,Val::Num(n) if n.parse::<u64>().is_ok()),
        "subscription" | "keys" | "rule" => matches!(v,Val::Raw(item) if check(item,name)),
        "rules" => matches!(v,Val::Raw(items) if each(items,"rule")),
        "conditions" | "actions" | "identities" | "attachments" => {
            matches!(v,Val::Raw(items) if each(items,name))
        }
        "keymap" => {
            let Val::Raw(map) = v else { return false };
            json::object(map.as_bytes(), |_, v| matches!(v, Val::Str(_) | Val::Null)).is_some()
        }
        "vip" | "allowedSenders" | "to" | "cc" | "bcc" => {
            let Val::Raw(items) = v else { return false };
            json::array(items.as_bytes(), |v| matches!(v, Val::Str(_) | Val::Null)).is_some()
        }
        "sendAt" => matches!(v,Val::Str(s) if Service::parse_timestamp(&s).is_ok()),
        _ => matches!(v, Val::Str(_)),
    }
}
pub(super) fn document(body: &[u8], kind: &str) -> Result<Doc> {
    let raw = std::str::from_utf8(body).map_err(|_| invalid())?;
    if body.trim_ascii() == b"null" {
        return Ok(Doc::default());
    }
    if kind != "patch" && !check(raw, kind) {
        return Err(invalid());
    }
    Doc::parse(raw).map_err(|_| invalid())
}
#[derive(Default)]
pub(super) struct Compose {
    pub mail: smtp::Outgoing,
    pub draft: bool,
    pub reply_all: bool,
    pub reply: imap::Location,
    pub replace: imap::Location,
}
pub(super) enum Submission {
    Queue(Doc),
    Direct(Box<Compose>),
}
fn file(raw: &str) -> Option<mime::Attachment> {
    let mut file = mime::Attachment::default();
    json::object(raw.as_bytes(), |name, v| {
        match (name, v) {
            ("filename", Val::Str(s)) => file.filename = s.into_owned(),
            ("mimeType", Val::Str(s)) => file.mime_type = s.into_owned(),
            ("content", Val::Str(s)) => {
                let mut s = s;
                if s.contains(['\r', '\n']) {
                    s.to_mut().retain(|v| !matches!(v, '\r' | '\n'))
                }
                let Ok(bytes) = STANDARD.decode(s.as_bytes()) else {
                    return false;
                };
                file.content = bytes
            }
            ("content", Val::Raw(s)) => {
                if json::array(s.as_bytes(), |v| {
                    if let Val::Num(n) = v
                        && let Ok(b) = n.parse()
                    {
                        file.content.push(b);
                        true
                    } else {
                        false
                    }
                })
                .is_none()
                {
                    return false;
                }
            }
            ("content" | "filename" | "mimeType", Val::Null) => (),
            _ => return false,
        }
        true
    })?;
    Some(file)
}
pub(super) fn compose(body: &[u8], kind: &str) -> Result<Submission> {
    if kind == "outbox" {
        let d = document(body, kind)?;
        if !valid_source(&d.text("replyFolder"), &d.text("replyId")) {
            return Err(bad("invalid_reply"));
        }
        return Ok(Submission::Queue(d));
    }
    let mut m = Box::new(Compose {
        draft: kind == "draft",
        ..Default::default()
    });
    let mail = &mut m.mail;
    if body.trim_ascii() != b"null" {
        json::object(body, |k, v| {
            match (k, v) {
                ("to" | "cc" | "bcc", Val::Raw(raw)) => {
                    let to = match k {
                        "to" => &mut mail.to,
                        "cc" => &mut mail.cc,
                        _ => &mut mail.bcc,
                    };
                    return json::array(raw.as_bytes(), |v| {
                        let s = match v {
                            Val::Str(s) => s.into_owned(),
                            Val::Null => String::new(),
                            _ => return false,
                        };
                        if to.len() <= 100 {
                            to.push(s)
                        }
                        true
                    })
                    .is_some();
                }
                ("attachments", Val::Raw(raw)) => {
                    return json::array(raw.as_bytes(), |v| {
                        let f = match v {
                            Val::Raw(s) => file(s),
                            Val::Null => Some(mime::Attachment::default()),
                            _ => None,
                        };
                        let Some(f) = f else { return false };
                        if mail.attachments.len() <= 30 {
                            mail.attachments.push(f)
                        }
                        true
                    })
                    .is_some();
                }
                ("subject", Val::Str(v)) => mail.subject = v.into_owned(),
                ("body", Val::Str(v)) => mail.body = v.into_owned(),
                ("from", Val::Str(v)) => mail.from = v.into_owned(),
                ("html", Val::Bool(v)) => mail.html = v,
                ("replyAll", Val::Bool(v)) => m.reply_all = v,
                ("draftId", Val::Str(v)) => m.replace.id = v.into_owned(),
                ("replyId", Val::Str(v)) => m.reply.id = v.into_owned(),
                ("draftFolder", Val::Str(v)) => m.replace.folder = v.into_owned(),
                ("replyFolder", Val::Str(v)) => m.reply.folder = v.into_owned(),
                ("draftValidity" | "replyValidity", Val::Num(n)) => {
                    let Ok(v) = n.parse() else { return false };
                    if k == "draftValidity" {
                        m.replace.validity = v
                    } else {
                        m.reply.validity = v
                    }
                }
                (
                    "to" | "cc" | "bcc" | "subject" | "body" | "from" | "html" | "replyAll"
                    | "replyFolder" | "replyId" | "draftId" | "draftFolder" | "replyValidity"
                    | "draftValidity" | "attachments",
                    Val::Null,
                ) => (),
                _ => return false,
            }
            true
        })
        .ok_or_else(invalid)?;
    }
    let source = valid_source(&m.reply.folder, &m.reply.id);
    if mail.subject.len() > 1000
        || mail.to.len() + mail.cc.len() + mail.bcc.len() > 100
        || !m.draft && !source
    {
        return Err(bad("invalid_message"));
    }
    if m.draft {
        if !source || !valid_source(&m.replace.folder, &m.replace.id) {
            return Err(bad("invalid_source_message"));
        }
        mime::validate_attachments(&mail.attachments).map_err(|e| bad(&e.to_string()))?;
    }
    Ok(Submission::Direct(m))
}
