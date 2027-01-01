//! Go's mail reader consults IANA (including the "cs" aliases) before HTML labels.
//! aliases.txt is the accepted subset of x/text 0.43.0 ianaindex + htmlindex, probed
//! via go-message 0.18.2 charset.Reader. Numeric rows index single-byte.bin: the
//! 256 Unicode values from decoding 00..FF in that code page, little-endian u16.
use super::{BASE64, Error, encoded_word};
use charset::Charset;
use regex_lite::{Captures, Regex};
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

static LABELS: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    include_str!("aliases.txt")
        .lines()
        .flat_map(|line| {
            let (codec, labels) = line.split_once(' ').unwrap();
            labels
                .split_ascii_whitespace()
                .map(move |label| (label, codec))
        })
        .collect()
});

pub(super) fn decode_text(label: &str, mut data: Vec<u8>) -> Result<Vec<u8>, Error> {
    if label.eq_ignore_ascii_case("us-ascii") || label.eq_ignore_ascii_case("utf-8") {
        return Ok(data);
    }
    let label = label.trim().to_ascii_lowercase();
    let Some(&codec) = LABELS.get(label.as_str()) else {
        return Err(Error::Charset(label));
    };
    let name = match codec {
        "utf-8" => return Ok(data),
        "ascii" => return Ok(charset::decode_ascii(&data).into_owned().into_bytes()),
        "replacement" => {
            return Ok(if data.is_empty() {
                Vec::new()
            } else {
                "�".as_bytes().to_vec()
            });
        }
        "utf-16" if data.starts_with(&[0xff, 0xfe]) => "utf-16le",
        "utf-16" => "utf-16be",
        "hz-gb-2312" => {
            data = hz(&data);
            "gbk"
        }
        _ => codec,
    };
    if let Ok(index) = name.parse::<usize>() {
        let table = &include_bytes!("single-byte.bin")[index * 512..][..512];
        let text = char::decode_utf16(data.iter().map(|&b| {
            let i = b as usize * 2;
            u16::from_le_bytes([table[i], table[i + 1]])
        }))
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect::<String>();
        return Ok(text.into_bytes());
    }
    let encoding =
        Charset::for_label_no_replacement(name.as_bytes()).ok_or(Error::Charset(label))?;
    let (text, _) = if codec == "utf-16" {
        encoding.decode_with_bom_removal(&data)
    } else {
        encoding.decode_without_bom_handling(&data)
    };
    Ok(text.into_owned().into_bytes())
}

// HZ uses ASCII escape sequences to switch between ASCII and 7-bit GB2312 pairs.
fn hz(data: &[u8]) -> Vec<u8> {
    let mut gb = false;
    let mut out = Vec::with_capacity(data.len());
    let mut bytes = data.iter().copied();
    while let Some(b) = bytes.next() {
        match b {
            b'~' => match bytes.next() {
                Some(b'{') => gb = true,
                Some(b'}') => gb = false,
                Some(b'~') => out.push(b'~'),
                Some(b'\n') => {}
                _ => out.push(0xff),
            },
            128.. => out.push(0xff),
            _ if gb => match bytes.next() {
                Some(next @ 0x21..=0x7e) if (0x21..=0x7d).contains(&b) => {
                    out.extend([b | 128, next | 128])
                }
                _ => out.push(0xff),
            },
            _ => out.push(b),
        }
    }
    out
}

// Preserve structure until addrparse sees encoded-words: decoded commas aren't recipients.
pub(super) fn normalize_words(value: &str) -> Cow<'_, str> {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"=\?([^?\s]+)\?([QqBb])\?([^?\s]*)\?=").unwrap());
    WORD.replace_all(value, |c: &Captures| {
        if c[1].eq_ignore_ascii_case("utf-8") {
            return c[0].to_owned();
        }
        let raw = if c[2].eq_ignore_ascii_case("b") {
            BASE64.decode(c[3].as_bytes()).ok()
        } else {
            quoted_printable::decode(
                c[3].replace('_', "=20"),
                quoted_printable::ParseMode::Robust,
            )
            .ok()
        };
        raw.and_then(|b| decode_text(&c[1], b).ok())
            .map(|b| encoded_word(&String::from_utf8_lossy(&b)))
            .unwrap_or_else(|| c[0].to_owned())
    })
}
