//! MIME shared by IMAP, drafts and SMTP. Run full-message work on rt::blocking.
use regex_lite::Regex;
use std::{collections::HashMap, fmt, sync::LazyLock};

mod charset;
mod encode;
mod html;
pub use html::{Content, RemoteImage, message_content};
pub mod remote;
use charset::{decode_text, normalize_words};
pub use data_encoding::{BASE64, BASE64_NOPAD};
pub use encode::{MAX_ATTACHMENTS, encode, encoded_word, uuid, validate_attachments};
use mailparse::{DispositionType, MailAddr, MailHeader, MailHeaderMap};

pub const MAX_MESSAGE_SIZE: usize = 20 << 20;
const MAX_HEADERS: usize = 1 << 20;
const MAX_PARTS: usize = 1024;
const MAX_DEPTH: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    TooLarge,
    TooComplex,
    Malformed,
    Charset(String),
    Encoding(String),
    Address,
    Invalid(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(
                f,
                "email message exceeds maximum size of {MAX_MESSAGE_SIZE} bytes"
            ),
            Self::TooComplex => f.write_str("message exceeds MIME limits"),
            Self::Malformed => f.write_str("malformed MIME message"),
            Self::Charset(name) => {
                write!(f, "unknown charset: charset {name:?}: unsupported charset")
            }
            Self::Encoding(name) => write!(f, "encoding error: unhandled encoding {name:?}"),
            Self::Invalid(msg) => f.write_str(msg),
            Self::Address => f.write_str("mail: invalid address"),
        }
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub mime_type: String,
    pub content: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub date: Option<i64>,
    pub date_offset: i32,
    pub message_id: String,
    pub references: Vec<String>,
    pub body_plain: String,
    pub body_html: String,
    pub snippet: String,
    pub attachments: Vec<Attachment>,
    pub inline_images: HashMap<String, Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct SyncHeaders {
    pub references: Option<Vec<String>>,
    pub list_id: String,
    pub unsubscribe: String,
    pub unsubscribe_post: String,
    pub auto_submitted: String,
    pub has_attachments: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Address {
    pub name: String,
    pub address: String,
}

pub fn decode_header(value: &str) -> String {
    if !value.contains("=?") || value.len() > MAX_HEADERS {
        return value.to_owned();
    }
    let value = normalize_words(value);
    mailparse::parse_header(format!("X: {value}").as_bytes())
        .map_or_else(|_| value.into_owned(), |(h, _)| h.get_value())
}

pub fn date_offset(value: &str) -> i32 {
    let mut fields = value.split_ascii_whitespace();
    fields.find(|f| f.contains(':'));
    let Some(zone) = fields.next() else {
        return 0;
    };
    if zone.len() == 5
        && zone.starts_with(['+', '-'])
        && let Ok(v) = zone.parse::<i32>()
        && (-2359..=2359).contains(&v)
        && (v % 100).abs() < 60
    {
        return (v / 100 * 60 + v % 100) * 60;
    }
    match zone {
        "EDT" => -4 * 3600,
        "EST" | "CDT" => -5 * 3600,
        "CST" | "MDT" => -6 * 3600,
        "MST" | "PDT" => -7 * 3600,
        "PST" => -8 * 3600,
        _ => 0,
    }
}

pub fn parse_date(value: &str) -> Option<i64> {
    if !value.contains(':') || value.len() > 1024 {
        return None;
    }
    let value = value.trim();
    let (date, rest) = value.split_once(' ')?;
    if date.contains('-') {
        return mailparse::dateparse(&format!("{} {rest}", date.replace('-', " "))).ok();
    }
    mailparse::dateparse(value).ok()
}

/// One envelope mailbox, never an address list or an SMTP path with parameters.
pub fn parse_address(value: &str) -> Result<Address, Error> {
    if value.len() > 4096 || value.chars().any(char::is_control) {
        return Err(Error::Address);
    }
    let value = value.trim();
    if value.ends_with([',', ';']) {
        return Err(Error::Address);
    }
    // addrparse treats a bare quoted local-part as a display name. Preserve quoting
    // for the SMTP path instead of sending an unquoted space or second '@'.
    let wrapped;
    let value = if value.starts_with('"')
        && value
            .rsplit_once('@')
            .is_some_and(|(local, _)| local.ends_with('"') && !local.contains('<'))
    {
        wrapped = format!("<{value}>");
        &wrapped
    } else {
        value
    };
    let raw = format!("To: {}", normalize_words(value));
    let (h, _) = mailparse::parse_header(raw.as_bytes()).map_err(|_| Error::Address)?;
    let a = mailparse::addrparse_header(&h)
        .ok()
        .and_then(|list| list.extract_single_info())
        .ok_or(Error::Address)?;
    let mut name = a.display_name.unwrap_or_default();
    let address = a.addr;
    let (local, domain) = address.rsplit_once('@').ok_or(Error::Address)?;
    let dot_atom = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && !s.ends_with('.')
            && !s.contains("..")
            && !s
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || "()<>@,;:\"\\[]".contains(c))
    };
    if name.is_empty()
        && let Some(comment) = value
            .strip_prefix(&address)
            .and_then(|v| v.trim().strip_prefix('('))
            .and_then(|v| v.strip_suffix(')'))
    {
        name = decode_header(comment);
    }
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^"([^"\\<>]|\\[ -;=?-~])*"$"#).unwrap());
    let ip_literal = domain
        .strip_prefix('[')
        .and_then(|d| d.strip_suffix(']'))
        .is_some_and(|s| s.parse::<std::net::IpAddr>().is_ok());
    if name.chars().any(char::is_control)
        || address.chars().any(char::is_control)
        || address.len() > 254
        || !(dot_atom(local) || QUOTED.is_match(local))
        || !(dot_atom(domain) || ip_literal)
    {
        return Err(Error::Address);
    }
    Ok(Address { name, address })
}

fn raw_header(h: &[MailHeader<'_>], key: &str) -> Option<String> {
    let raw = h.get_first_header(key)?.get_value_raw();
    Some(
        String::from_utf8_lossy(raw)
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn addresses(headers: &[MailHeader<'_>], key: &str) -> Vec<String> {
    let mut result = Vec::new();
    let Some(header) = raw_header(headers, key) else {
        return result;
    };
    if let Ok(single) = parse_address(&header) {
        return vec![if single.name.is_empty() {
            single.address
        } else {
            format!("{} <{}>", single.name, single.address)
        }];
    }
    let raw = format!("X: {}", normalize_words(&header));
    let Some(list) = mailparse::parse_header(raw.as_bytes())
        .ok()
        .and_then(|(h, _)| mailparse::addrparse_header(&h).ok())
    else {
        return result;
    };
    let mut add = |a: mailparse::SingleInfo| {
        result.push(match a.display_name {
            Some(name) if !name.is_empty() => format!("{name} <{}>", a.addr),
            _ => a.addr,
        })
    };
    for item in list.into_inner() {
        match item {
            MailAddr::Single(s) => add(s),
            MailAddr::Group(g) => g.addrs.into_iter().for_each(&mut add),
        }
    }
    result
}

fn headers(raw: &[u8]) -> Result<(Vec<MailHeader<'_>>, &[u8]), Error> {
    let capped = &raw[..raw.len().min(MAX_HEADERS + 1)];
    let (h, len) = mailparse::parse_headers(capped).map_err(|_| Error::Malformed)?;
    if len > MAX_HEADERS || h.len() > 4096 {
        return Err(Error::TooComplex);
    }
    Ok((h, &raw[len..]))
}

pub fn sync_headers(raw: &[u8]) -> SyncHeaders {
    let Ok((h, _)) = headers(raw) else {
        return SyncHeaders::default();
    };
    let value = |key| raw_header(&h, key).unwrap_or_default();
    SyncHeaders {
        references: raw_header(&h, "References")
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.split_whitespace()
                    .map(|id| id.trim_matches(['<', '>']))
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect()
            }),
        list_id: value("List-Id"),
        unsubscribe: value("List-Unsubscribe"),
        unsubscribe_post: value("List-Unsubscribe-Post"),
        auto_submitted: value("Auto-Submitted"),
        has_attachments: mailparse::parse_content_type(&value("Content-Type")).mimetype
            == "multipart/mixed",
    }
}

// Go prefers a valid RFC 2231 extension to its ASCII fallback; mailparse
// normally prefers the fallback. Rename just the plain parameter before parsing.
fn prefer_extended(value: &str) -> std::borrow::Cow<'_, str> {
    static PARAM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)"(?:[^"\\]|\\.)*"|;\s*(filename|name)\s*="#).unwrap());
    if !value.contains('*') {
        return value.into();
    }
    PARAM.replace_all(value, |m: &regex_lite::Captures| {
        if let Some(key) = m.get(1) {
            format!("; fallback-{}=", key.as_str())
        } else {
            m[0].to_owned()
        }
    })
}

struct Reader {
    message: Message,
    parts: usize,
    partial: bool,
    got_plain: bool,
}

impl Reader {
    fn part(&mut self, h: &[MailHeader<'_>], body: &[u8], depth: usize) -> Result<(), Error> {
        self.parts += 1;
        if depth > MAX_DEPTH || self.parts > MAX_PARTS {
            return Err(Error::TooComplex);
        }
        let ty = raw_header(h, "Content-Type")
            .map(|v| mailparse::parse_content_type(&prefer_extended(&v)))
            .unwrap_or_default();
        let kind = &ty.mimetype;
        if kind.starts_with("multipart/") {
            let boundary = ty
                .params
                .get("boundary")
                .filter(|b| !b.is_empty() && b.len() <= 200 && !b.contains(['\n', '\r']))
                .ok_or(Error::Malformed)?;
            return self.multipart(body, format!("--{boundary}").as_bytes(), depth);
        }
        let disp = raw_header(h, "Content-Disposition")
            .map(|v| mailparse::parse_content_disposition(&prefer_extended(&v)));
        let text = kind.starts_with("text/");
        let inline = match disp.as_ref().map(|d| &d.disposition) {
            Some(DispositionType::Inline) => true,
            Some(DispositionType::Attachment) => false,
            _ => text,
        };
        if self.partial && (self.got_plain || !inline || !text) {
            return Ok(());
        }
        let encoding = raw_header(h, "Content-Transfer-Encoding").map(|s| s.to_ascii_lowercase());
        let mut data = match encoding.as_deref().unwrap_or("") {
            "" | "7bit" | "8bit" | "binary" => body.to_vec(),
            "base64" => {
                let mut encoded = body
                    .iter()
                    .copied()
                    .filter(|b| !b.is_ascii_whitespace())
                    .collect::<Vec<_>>();
                if self.partial {
                    encoded.truncate(encoded.len() / 4 * 4);
                }
                BASE64.decode(&encoded).map_err(|_| Error::Malformed)?
            }
            "quoted-printable" => {
                quoted_printable::decode(body, quoted_printable::ParseMode::Robust)
                    .map_err(|_| Error::Malformed)?
            }
            other => return Err(Error::Encoding(other.to_owned())),
        };
        if text {
            data = decode_text(&ty.charset, data)?;
        }
        let id = raw_header(h, "Content-ID").unwrap_or_default();
        let id = id.trim_matches(['<', '>']);
        let message = &mut self.message;
        if !id.is_empty() && (!inline || kind.starts_with("image/")) {
            message.inline_images.insert(id.to_owned(), data.clone());
        }
        if inline {
            if kind.starts_with("text/plain") || kind.starts_with("text/html") {
                let content = String::from_utf8(data)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                if kind.starts_with("text/plain") {
                    message.body_plain = content;
                    self.got_plain = true;
                } else {
                    message.body_html = content;
                }
            }
        } else if let Some(name) = disp
            .as_ref()
            .and_then(|d| {
                d.params
                    .get("filename")
                    .or_else(|| d.params.get("fallback-filename"))
            })
            .or_else(|| {
                ty.params
                    .get("name")
                    .or_else(|| ty.params.get("fallback-name"))
            })
            .filter(|s| !s.is_empty())
        {
            message.attachments.push(Attachment {
                filename: decode_header(name),
                mime_type: ty.mimetype,
                content: data,
            });
        }
        Ok(())
    }

    // Walk boundaries lazily: enforce depth and part budgets before building a MIME tree.
    fn multipart(&mut self, body: &[u8], marker: &[u8], depth: usize) -> Result<(), Error> {
        let mut offset = 0;
        let mut start = None;
        for line in body.split_inclusive(|&b| b == b'\n') {
            let here = offset;
            offset += line.len();
            let Some(tail) = line.strip_prefix(marker) else {
                continue;
            };
            let tail = tail.trim_ascii_end();
            if !tail.is_empty() && tail != b"--" {
                continue;
            }
            if let Some(first) = start {
                let part = &body[first..here];
                let raw = part
                    .strip_suffix(b"\r\n")
                    .or_else(|| part.strip_suffix(b"\n"))
                    .unwrap_or(part);
                let (h, data) = headers(raw)?;
                self.part(&h, data, depth + 1)?;
            }
            if tail == b"--" {
                return Ok(());
            }
            start = Some(offset);
        }
        if self.partial
            && let Some(first) = start
        {
            let (h, data) = headers(&body[first..])?;
            return self.part(&h, data, depth + 1);
        }
        Err(Error::Malformed)
    }
}

pub(crate) fn message_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = value.trim();
    while !rest.is_empty() {
        if let Some(comment) = rest.strip_prefix('(')
            && let Some((_, tail)) = comment.split_once(')')
        {
            rest = tail.trim_start();
            continue;
        }
        let Some((id, tail)) = rest.strip_prefix('<').and_then(|v| v.split_once('>')) else {
            break;
        };
        let Some((local, domain)) = id.split_once('@') else {
            break;
        };
        let atom = |s: &str| {
            !s.is_empty()
                && !s
                    .chars()
                    .any(|c| c.is_ascii_control() || " ()[];@\\,<>\":".contains(c))
        };
        if !atom(local)
            || !(atom(domain)
                || (domain.starts_with('[')
                    && domain.ends_with(']')
                    && !domain.chars().any(char::is_control)))
        {
            break;
        }
        ids.push(id.to_owned());
        rest = tail.trim_start();
    }
    ids
}

fn envelope(h: &[MailHeader<'_>]) -> Message {
    let value = |key| raw_header(h, key).unwrap_or_default();
    Message {
        subject: decode_header(&value("Subject")),
        date: parse_date(&value("Date")),
        date_offset: date_offset(&value("Date")),
        from: addresses(h, "From").into_iter().next().unwrap_or_default(),
        to: addresses(h, "To"),
        cc: addresses(h, "Cc"),
        bcc: addresses(h, "Bcc"),
        message_id: message_ids(&value("Message-ID"))
            .into_iter()
            .next()
            .unwrap_or_default(),
        references: message_ids(&value("In-Reply-To")),
        ..Message::default()
    }
}

pub fn parse_headers(raw: &[u8]) -> Result<Message, Error> {
    let (h, _) = headers(raw)?;
    Ok(envelope(&h))
}

pub fn parse(raw: &[u8]) -> Result<Message, Error> {
    if raw.len() > MAX_MESSAGE_SIZE {
        return Err(Error::TooLarge);
    }
    let (h, body) = headers(raw)?;
    let mut reader = Reader {
        message: envelope(&h),
        parts: 0,
        partial: false,
        got_plain: false,
    };
    reader.part(&h, body, 0)?;
    let mut message = reader.message;
    let snippet = if message.body_plain.is_empty() {
        &message.subject
    } else {
        message.body_plain.trim()
    };
    message.snippet = if snippet.len() > 200 {
        format!("{}...", &snippet[..snippet.floor_char_boundary(197)])
    } else {
        snippet.to_owned()
    };
    Ok(message)
}

pub fn sync_snippet(header: &[u8], body: &[u8]) -> String {
    let Ok((h, _)) = headers(header) else {
        return String::new();
    };
    let mut reader = Reader {
        message: Message::default(),
        partial: true,
        parts: 0,
        got_plain: false,
    };
    // FETCH BODY.PEEK[TEXT]<0.512> can end mid-transfer or mid-boundary.
    let _ = reader.part(&h, &body[..body.len().min(2048)], 0);
    let text = if reader.got_plain {
        reader.message.body_plain
    } else {
        html::preview(&reader.message.body_html)
    };
    let mut snippet = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if snippet.chars().count() > 200 {
        snippet.truncate(snippet.char_indices().nth(197).unwrap().0);
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests;
