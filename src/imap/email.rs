use super::mime;
use std::{collections::HashMap, io::Write};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub size: i64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Email {
    pub id: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub recipients_null: bool,
    pub subject: String,
    pub date: Option<i64>,
    pub date_offset: i32,
    pub body_plain: String,
    pub body_html: String,
    pub inline_images: HashMap<String, Vec<u8>>,
    pub snippet: String,
    pub unread: bool,
    pub flag_color: String,
    pub uid_validity: u32,
    pub attachments: Vec<Attachment>,
    pub has_attachments: bool,
    pub message_id: String,
    pub references: Vec<String>,
    pub folder: String,
    pub mailbox: String,
    pub provider: String,
    pub thread_id: String,
    pub flags: Vec<String>,
    pub size: i64,
    pub mod_seq: u64,
    pub list_id: String,
    pub unsubscribe: String,
    pub unsubscribe_post: String,
    pub auto_submitted: String,
}

// Fingerprints hash Go encoding/json bytes, including HTML and JS line escapes.
pub(crate) fn string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    let mut start = 0;
    for (i, c) in s.char_indices() {
        let esc = match c {
            '"' => r#"\""#,
            '\\' => r"\\",
            '\n' => r"\n",
            '\t' => r"\t",
            '\r' => r"\r",
            '\u{8}' => r"\b",
            '\u{c}' => r"\f",
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' | '\0'..='\u{1f}' => "",
            _ => continue,
        };
        out.extend_from_slice(&s.as_bytes()[start..i]);
        if esc.is_empty() {
            write!(out, "\\u{:04x}", c as u32).unwrap()
        } else {
            out.extend(esc.as_bytes())
        }
        start = i + c.len_utf8();
    }
    out.extend_from_slice(&s.as_bytes()[start..]);
    out.push(b'"');
}
fn strings(out: &mut Vec<u8>, list: &[String]) {
    out.push(b'[');
    for (i, s) in list.iter().enumerate() {
        if i > 0 {
            out.push(b',')
        }
        string(out, s)
    }
    out.push(b']');
}
impl Email {
    // Only metadata is accumulated across network batches, never message bodies.
    pub(crate) fn metadata_bytes(&self) -> usize {
        let fields = [
            &self.id,
            &self.from,
            &self.subject,
            &self.snippet,
            &self.flag_color,
            &self.message_id,
            &self.folder,
            &self.list_id,
            &self.unsubscribe,
            &self.unsubscribe_post,
            &self.auto_submitted,
        ];
        let lists = [&self.to, &self.cc, &self.bcc, &self.flags, &self.references];
        size_of::<Self>()
            + fields.iter().map(|s| s.capacity()).sum::<usize>()
            + lists
                .iter()
                .map(|list| {
                    list.capacity() * size_of::<String>()
                        + list.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + self.attachments.capacity() * size_of::<Attachment>()
            + self
                .attachments
                .iter()
                .map(|a| a.filename.capacity())
                .sum::<usize>()
    }
    pub fn write_json(&self, out: &mut Vec<u8>) {
        out.extend(br#"{"id":"#);
        string(out, &self.id);
        out.extend(br#","from":"#);
        string(out, &self.from);
        for (k, v) in [("to", &self.to), ("cc", &self.cc), ("bcc", &self.bcc)] {
            write!(out, ",\"{k}\":").unwrap();
            if self.recipients_null && v.is_empty() {
                out.extend(b"null")
            } else {
                strings(out, v)
            }
        }
        out.extend(br#","subject":"#);
        string(out, &self.subject);
        out.extend(b",\"date\":\"");
        let offset = self.date_offset;
        if let Some(t) = self
            .date
            .and_then(|t| t.checked_add(i64::from(offset)))
            .filter(|t| (-62135596800..=253402300799).contains(t))
        {
            let start = out.len();
            mote::json::rfc3339(out, t * 1_000_000);
            // Go RFC3339Nano omits the fraction for whole seconds.
            out.truncate(start + 19);
            if offset == 0 {
                out.push(b'Z');
            } else {
                let m = offset.unsigned_abs() / 60;
                write!(
                    out,
                    "{}{:02}:{:02}",
                    if offset < 0 { '-' } else { '+' },
                    m / 60,
                    m % 60
                )
                .unwrap();
            }
        } else {
            out.extend(b"0001-01-01T00:00:00Z")
        }
        out.push(b'"');
        let optional = |out: &mut Vec<u8>, k: &str, v: &str| {
            if !v.is_empty() {
                write!(out, ",\"{k}\":").unwrap();
                string(out, v)
            }
        };
        optional(out, "bodyPlain", &self.body_plain);
        optional(out, "bodyHTML", &self.body_html);
        if !self.inline_images.is_empty() {
            out.extend(b",\"inlineImages\":{");
            let mut keys: Vec<_> = self.inline_images.keys().collect();
            keys.sort_unstable();
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',')
                }
                string(out, k);
                out.extend(b":\"");
                out.extend(mime::BASE64.encode(&self.inline_images[k]).as_bytes());
                out.push(b'"');
            }
            out.push(b'}');
        }
        optional(out, "snippet", &self.snippet);
        write!(out, ",\"unread\":{}", self.unread).unwrap();
        optional(out, "flagColor", &self.flag_color);
        write!(out, ",\"uidValidity\":{}", self.uid_validity).unwrap();
        if !self.attachments.is_empty() {
            out.extend(b",\"attachments\":[");
            for (i, a) in self.attachments.iter().enumerate() {
                if i > 0 {
                    out.push(b',')
                }
                out.extend(b"{\"filename\":");
                string(out, &a.filename);
                write!(out, ",\"size\":{}}}", a.size).unwrap();
            }
            out.push(b']');
        }
        if self.has_attachments {
            out.extend(b",\"hasAttachments\":true")
        }
        optional(out, "messageId", &self.message_id);
        if !self.references.is_empty() {
            out.extend(b",\"references\":");
            strings(out, &self.references)
        }
        optional(out, "folder", &self.folder);
        optional(out, "mailbox", &self.mailbox);
        optional(out, "provider", &self.provider);
        optional(out, "threadId", &self.thread_id);
        if !self.flags.is_empty() {
            out.extend(b",\"flags\":");
            strings(out, &self.flags)
        }
        if self.size != 0 {
            write!(out, ",\"size\":{}", self.size).unwrap()
        }
        if self.mod_seq != 0 {
            write!(out, ",\"modSeq\":{}", self.mod_seq).unwrap()
        }
        optional(out, "listId", &self.list_id);
        optional(out, "unsubscribe", &self.unsubscribe);
        optional(out, "unsubscribePost", &self.unsubscribe_post);
        optional(out, "autoSubmitted", &self.auto_submitted);
        out.push(b'}');
    }
}
