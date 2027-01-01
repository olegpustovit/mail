use super::{Attachment, BASE64, Error, MAX_HEADERS, html};
use ring::rand::{SecureRandom, SystemRandom};
use std::{fmt::Write, time::SystemTime};

pub const MAX_ATTACHMENTS: usize = 10 << 20;

pub fn validate_attachments(files: &[Attachment]) -> Result<(), Error> {
    if files.len() > 30 {
        return Err(Error::Invalid("at most 30 attachments are allowed"));
    }
    let mut size = 0;
    for file in files {
        size += file.content.len();
        if file.filename.is_empty()
            || file.filename.len() > 255
            || file.filename.contains(['/', '\\'])
            || file.filename.chars().any(char::is_control)
            || size > MAX_ATTACHMENTS
        {
            return Err(Error::Invalid(
                "attachments must total at most 10 MB and have safe filenames",
            ));
        }
        if file.mime_type.len() > 980
            || file.mime_type.chars().any(char::is_control)
            || file.mime_type.parse::<media_type::Mime>().is_err()
        {
            return Err(Error::Invalid("invalid attachment type"));
        }
    }
    Ok(())
}

pub fn uuid() -> Result<String, Error> {
    let mut id = [0; 16];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| Error::Invalid("cannot generate message identifier"))?;
    id[6] = (id[6] & 15) | 0x40;
    id[8] = (id[8] & 63) | 0x80;
    let hex = data_encoding::HEXLOWER.encode(&id);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// RFC 2047 words must fit in 75 octets and end at a character boundary.
pub fn encoded_word(mut value: &str) -> String {
    let mut out = String::new();
    while !value.is_empty() {
        let (part, rest) = value.split_at(value.floor_char_boundary(45));
        if !out.is_empty() {
            out.push(' ');
        }
        write!(out, "=?utf-8?B?{}?=", BASE64.encode(part.as_bytes())).unwrap();
        value = rest;
    }
    out
}

fn header(out: &mut String, key: &str, value: &str) -> Result<(), Error> {
    if key.is_empty()
        || key.len() > 64
        || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        || value.chars().any(|c| c.is_control() && c != '\t')
        || value.len() > MAX_HEADERS
    {
        return Err(Error::Invalid("invalid message headers or size"));
    }
    let encoded;
    let mut value = if key.eq_ignore_ascii_case("subject")
        && (!value.is_ascii() || value.len() > 980 || value.contains("=?"))
    {
        encoded = encoded_word(value);
        &encoded
    } else {
        value
    };
    write!(out, "{key}: ").unwrap();
    let mut width = 78usize.saturating_sub(key.len() + 2);
    while value.len() > width {
        let end = value[..value.floor_char_boundary(width)]
            .rfind(' ')
            .or_else(|| value.find(' '))
            .unwrap_or(value.len());
        if end > 920 {
            return Err(Error::Invalid("invalid message headers or size"));
        }
        out.push_str(&value[..end]);
        value = &value[end..];
        if value.is_empty() {
            break;
        }
        out.push_str("\r\n ");
        value = &value[1..];
        width = 77;
    }
    out.push_str(value);
    out.push_str("\r\n");
    Ok(())
}

fn inline(out: &mut String, boundary: &str, kind: &str, text: &str) {
    let text = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n");
    write!(out,"--{boundary}\r\nContent-Transfer-Encoding: quoted-printable\r\nContent-Disposition: inline\r\nContent-Type: text/{kind}; charset=utf-8\r\n\r\n{}\r\n",quoted_printable::encode_to_str(text)).unwrap();
}

/// The caller supplies From, recipients, Subject, Message-ID and threading headers.
pub fn encode(
    headers: &[(&str, &str)],
    body: &str,
    rich: bool,
    files: &[Attachment],
) -> Result<Vec<u8>, Error> {
    validate_attachments(files)?;
    if body.len() > 1 << 20 || headers.len() > 128 {
        return Err(Error::Invalid("invalid message headers or size"));
    }
    let mixed = uuid()?;
    let alt = uuid()?;
    let mut out = String::new();
    for &(key, value) in headers {
        header(&mut out, key, value)?;
        if out.len() > MAX_HEADERS - 512 {
            return Err(Error::TooComplex);
        }
    }
    if !headers
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("Date"))
    {
        header(
            &mut out,
            "Date",
            &httpdate::fmt_http_date(SystemTime::now()).replace("GMT", "+0000"),
        )?;
    }
    write!(out,"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary={mixed}\r\n\r\n--{mixed}\r\nContent-Type: multipart/alternative; boundary={alt}\r\n\r\n").unwrap();
    if rich {
        inline(&mut out, &alt, "plain", &html::plain(body));
        inline(&mut out, &alt, "html", body);
    } else {
        inline(&mut out, &alt, "plain", body);
    }
    write!(out, "--{alt}--\r\n").unwrap();
    for file in files {
        write!(out,"\r\n--{mixed}\r\nContent-Transfer-Encoding: base64\r\nContent-Type: {}\r\nContent-Disposition: attachment; ",file.mime_type).unwrap();
        if file.filename.is_ascii() {
            write!(out, "filename=\"{}\"", file.filename.replace('"', "\\\"")).unwrap();
        } else {
            out.push_str("filename*=utf-8''");
            for b in file.filename.bytes() {
                if b.is_ascii_alphanumeric() || b".-_".contains(&b) {
                    out.push(b as char)
                } else {
                    write!(out, "%{b:02X}").unwrap();
                }
            }
        }
        out.push_str("\r\n\r\n");
        for chunk in file.content.chunks(57) {
            BASE64.encode_append(chunk, &mut out);
            out.push_str("\r\n");
        }
    }
    write!(out, "\r\n--{mixed}--\r\n").unwrap();
    Ok(out.into_bytes())
}
