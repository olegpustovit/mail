//! Image metadata only: never decompress untrusted pixels.
use super::BASE64;
use crate::publichttp;
use fluent_uri::pct_enc::{EStr, encoder::Path};
use std::collections::HashMap;

const MAX_BYTES: usize = 10 << 20;
const MAX_PIXELS: u64 = 40_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Url,
    Unavailable,
    TooLarge,
    Invalid,
    NotImage,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Url => "image_url_not_allowed",
            Self::Unavailable => "remote_image_unavailable",
            Self::TooLarge => "remote_image_too_large",
            Self::Invalid => "remote_image_invalid",
            Self::NotImage => "remote_content_is_not_an_image",
        })
    }
}
impl std::error::Error for Error {}

pub async fn fetch(raw: &str) -> Result<(&'static str, Vec<u8>), Error> {
    publichttp::endpoint(raw, false).map_err(|_| Error::Url)?;
    let data = publichttp::get(
        raw,
        "image/png, image/jpeg, image/gif, image/webp",
        "TerminalMailImageProxy/1",
        MAX_BYTES,
    )
    .await
    .map_err(|e| match e {
        publichttp::Error::Body => Error::TooLarge,
        _ => Error::Unavailable,
    })?;
    mote::rt::blocking(move || Ok((raster(&data)?, data)))
        .await
        .map_err(|_| Error::Unavailable)?
}

fn u16be(data: &[u8]) -> u32 {
    u16::from_be_bytes([data[0], data[1]]) as u32
}
fn u16le(data: &[u8]) -> u32 {
    u16::from_le_bytes([data[0], data[1]]) as u32
}
fn u32be(data: &[u8]) -> u32 {
    u32::from_be_bytes([data[0], data[1], data[2], data[3]])
}

fn webp(d: &[u8]) -> Option<(u32, u32)> {
    if d.len() < 25 || !d.starts_with(b"RIFF") || &d[8..12] != b"WEBP" {
        return None;
    }
    match &d[12..16] {
        b"VP8X" if d.len() >= 30 => Some((
            1 + u16le(&d[24..]) + ((d[26] as u32) << 16),
            1 + u16le(&d[27..]) + ((d[29] as u32) << 16),
        )),
        b"VP8L" if d[20] == 0x2f => {
            let bits = u32::from_le_bytes(d[21..25].try_into().ok()?);
            Some((1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff)))
        }
        b"VP8 " if d.len() >= 30 && d[23..26] == [0x9d, 1, 0x2a] => {
            Some((u16le(&d[26..]) & 0x3fff, u16le(&d[28..]) & 0x3fff))
        }
        _ => None,
    }
}

fn jpeg(mut d: &[u8]) -> Option<(u32, u32)> {
    d = &d[2..];
    while d.first() == Some(&0xff) {
        d = &d[1..];
        if *d.first()? == 0xff {
            continue;
        }
        let marker = d[0];
        let len = u16be(d.get(1..3)?) as usize;
        if len < 2 {
            return None;
        }
        let segment = d.get(3..1 + len)?;
        if matches!(marker, 0xc0..=0xc2) {
            if segment.len() < 9
                || segment[0] != 8
                || !matches!(segment[5], 1 | 3 | 4)
                || segment.len() != 6 + 3 * segment[5] as usize
            {
                return None;
            }
            return Some((u16be(&segment[3..]), u16be(&segment[1..])));
        }
        if !matches!(marker, 0xc4 | 0xdb | 0xdd | 0xe0..=0xef | 0xfe) {
            return None;
        }
        d = &d[1 + len..];
    }
    None
}

fn png(d: &[u8]) -> Option<(u32, u32)> {
    let header = d.get(..33)?;
    if &header[8..16] != b"\0\0\0\rIHDR"
        || !matches!(
            (header[24], header[25]),
            (1 | 2 | 4 | 8, 0 | 3) | (8 | 16, 0 | 2 | 4 | 6)
        )
        || header[26..28] != [0, 0]
        || header[28] > 1
    {
        return None;
    }
    // PNG DecodeConfig verifies the IHDR CRC, not just its signature.
    let mut crc = !0u32;
    for &byte in &header[12..29] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xedb88320
            };
        }
    }
    if !crc != u32be(&header[29..]) {
        return None;
    }
    if header[25] == 3 {
        let mut chunks = &d[33..];
        let mut palette = false;
        loop {
            let len = u32be(chunks.get(..4)?) as usize;
            match chunks.get(4..8)? {
                b"PLTE" => {
                    if len == 0 || len > 768 || !len.is_multiple_of(3) {
                        return None;
                    }
                    palette = true;
                }
                b"IDAT" if palette => break,
                b"IDAT" | b"IEND" => return None,
                _ => {}
            }
            chunks = chunks.get(len + 12..)?;
        }
    }
    Some((u32be(&header[16..]), u32be(&header[20..])))
}

pub fn raster(data: &[u8]) -> Result<&'static str, Error> {
    if data.len() > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let (kind, size) = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", png(data))
    } else if data.starts_with(b"\xff\xd8\xff") {
        ("image/jpeg", jpeg(data))
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        if data.len() < 13
            || (data[10] & 0x80 != 0 && data.len() < 13 + 3 * (2usize << (data[10] & 7)))
        {
            return Err(Error::Invalid);
        }
        ("image/gif", Some((u16le(&data[6..]), u16le(&data[8..]))))
    } else if data.starts_with(b"RIFF") && data.get(8..15) == Some(b"WEBPVP8") {
        ("image/webp", webp(data))
    } else {
        return Err(Error::NotImage);
    };
    let (w, h) = size.ok_or(Error::Invalid)?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(Error::Invalid);
    }
    Ok(kind)
}

pub(super) fn cid(
    src: &str,
    inline: &HashMap<String, Vec<u8>>,
    room: &mut usize,
) -> Option<String> {
    let id = EStr::<Path>::new(src.strip_prefix("cid:")?)?
        .decode()
        .to_string_lossy();
    let data = inline.get(id.trim_matches(['<', '>']))?;
    *room = room.checked_sub(data.len())?;
    let kind = raster(data).ok()?;
    let mut out = format!("data:{kind};base64,");
    BASE64.encode_append(data, &mut out);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn webp_canvas_bounds() {
        for (tag, header) in [
            ("VP8X", &[0, 0, 0, 0, 99, 0, 0, 49, 0, 0][..]),
            ("VP8L", &[0x2f, 0x63, 0x40, 0x0c, 0]),
            ("VP8 ", &[0, 0, 0, 0x9d, 1, 0x2a, 100, 0, 50, 0]),
        ] {
            let mut d = format!("RIFF\0\0\0\0WEBP{tag}\0\0\0\0").into_bytes();
            d.extend(header);
            assert_eq!(webp(&d), Some((100, 50)));
            assert_eq!(raster(&d), Ok("image/webp"));
            d[20..].fill(0xff);
            assert_eq!(raster(&d), Err(Error::Invalid));
        }
        for bad in [&[][..], b"RIFF", &[0xff; 30]] {
            assert!(webp(bad).is_none());
        }
    }
    #[test]
    fn raster_only_and_bounded() {
        assert_eq!(
            raster(b"<html><script>bad()</script>"),
            Err(Error::NotImage)
        );
        assert_eq!(raster(&vec![0; MAX_BYTES + 1]), Err(Error::TooLarge));
        assert_eq!(raster(b"GIF89a\xff\xff\xff\xff\0\0\0"), Err(Error::Invalid));
        assert_eq!(raster(b"GIF89a\x01\0\x01\0\0\0\0"), Ok("image/gif"));
        assert_eq!(
            raster(b"\xff\xd8\xff\xc0\0\x0b\x08\0\x01\0\x01\x01\x01\x11\0"),
            Ok("image/jpeg")
        );
        assert_eq!(raster(b"\x89PNG\r\n\x1a\n"), Err(Error::Invalid));
    }
}
