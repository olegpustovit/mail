use super::*;
use std::collections::BTreeMap;
use std::io::Write;

pub(super) fn origin(raw: &str) -> Option<&str> {
    let (scheme, rest) = raw.split_once("://")?;
    if raw.contains(['#', '\\']) || raw.bytes().any(|b| b <= 32 || b == 127) {
        return None;
    }
    let authority = rest.split(['/', '?']).next()?;
    let (host, _) = host_port(authority, scheme == "https")?;
    if !(scheme == "https" || scheme == "http" && matches!(host, "localhost" | "127.0.0.1" | "::1"))
    {
        return None;
    }
    decode(raw.split('?').next()?, false)?;
    Some(&raw[..scheme.len() + 3 + authority.len()])
}
pub(super) fn host_port(authority: &str, tls: bool) -> Option<(&str, u16)> {
    let (host, tail) = if let Some(v) = authority.strip_prefix('[') {
        let (host, tail) = v.split_once(']')?;
        host.parse::<std::net::Ipv6Addr>().ok()?;
        (host, tail)
    } else {
        let host = authority.split(':').next()?;
        if host.is_empty()
            || host.chars().any(|c| {
                c.is_ascii() && !c.is_ascii_alphanumeric() && !"-._~!$&'()*+,;=".contains(c)
            })
        {
            return None;
        }
        (host, &authority[host.len()..])
    };
    let port = if tail.is_empty() {
        if tls { 443 } else { 80 }
    } else {
        tail.strip_prefix(':')?.parse().ok()?
    };
    Some((host, port))
}
pub(super) fn escape(s: &str) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 15) as usize] as char)
            }
        }
    }
    out
}
pub(crate) fn decode(s: &str, plus: bool) -> Option<String> {
    let mut bytes = s.bytes();
    let mut result = Vec::with_capacity(s.len());
    while let Some(b) = bytes.next() {
        result.push(match b {
            b'%' => {
                ((bytes.next()? as char).to_digit(16)? * 16
                    + (bytes.next()? as char).to_digit(16)?) as u8
            }
            b'+' if plus => b' ',
            _ => b,
        })
    }
    String::from_utf8(result).ok()
}
// Collect only at the decoder, after route checks and before taking any edit lock.
pub(super) async fn read_input<T>(
    r: &Req<'_>,
    c: &mut Ctx,
    reason: &str,
    decode: impl FnOnce(&Req<'_>) -> Result<T, &'static str>,
) -> Result<T, Reply> {
    const MAX_INPUT: usize = 16 << 10;
    let parsed = if c.upload.is_empty() {
        if r.body.len() > MAX_INPUT {
            return Err(fail(c, 400, reason));
        }
        decode(r)
    } else {
        let body = rt::timeout(Duration::from_secs(30), c.upload.collect(MAX_INPUT))
            .await
            .and_then(|v| v)
            .map_err(|e| match mote::upload::status(&e) {
                400 | 413 => fail(c, 400, reason),
                status => reply(status, ""),
            })?;
        decode(&r.with_body(&body))
    };
    parsed.map_err(|msg| fail(c, 400, msg))
}
pub(super) async fn read_form(r: &Req<'_>, c: &mut Ctx) -> Result<Params, Reply> {
    read_input(r, c, "invalid_request", |r| {
        Params::form(r).ok_or("invalid_request")
    })
    .await
}
#[derive(Default)]
pub(crate) struct Params(BTreeMap<String, Vec<String>>);
impl Params {
    pub fn parse(query: &str, strict: bool) -> Option<Self> {
        let mut p = Self::default();
        for pair in query.split('&').filter(|v| !v.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            match (decode(key, true), decode(value, true)) {
                (Some(k), Some(v)) if !pair.contains(';') => p.0.entry(k).or_default().push(v),
                _ if strict => return None,
                _ => {}
            }
        }
        Some(p)
    }
    pub fn query(query: &str) -> Self {
        Self::parse(query, false).unwrap_or_default()
    }
    pub fn form(r: &Req<'_>) -> Option<Self> {
        let ty = r
            .header("content-type")
            .unwrap_or("")
            .split(';')
            .next()?
            .trim();
        if !ty.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
            return Some(Self::default());
        }
        Self::parse(std::str::from_utf8(r.body).ok()?, true)
    }
    pub fn get(&self, key: &str) -> &str {
        self.0.get(key).map(|v| v[0].as_str()).unwrap_or("")
    }
    pub fn count(&self, key: &str) -> usize {
        self.0.get(key).map_or(0, Vec::len)
    }
    pub fn set(&mut self, key: &str, value: &str) {
        self.0.insert(key.into(), vec![value.into()]);
    }
    pub fn encode(&self) -> String {
        self.0
            .iter()
            .flat_map(|(k, vs)| {
                vs.iter()
                    .map(move |v| format!("{}={}", escape(k), escape(v)))
            })
            .collect::<Vec<_>>()
            .join("&")
    }
}

pub(super) struct Object<'a>(HashMap<String, Val<'a>>);
impl<'a> Object<'a> {
    pub fn read(body: &'a [u8]) -> Option<Self> {
        let mut fields = HashMap::new();
        json::object(body, |k, v| fields.insert(k.to_owned(), v).is_none())?;
        Some(Self(fields))
    }
    pub fn get(&self, k: &str) -> Option<&Val<'a>> {
        self.0.get(k)
    }
    pub fn text(&self, k: &str) -> Option<&str> {
        if let Val::Str(v) = self.get(k)? {
            Some(v)
        } else {
            None
        }
    }
    pub fn int(&self, k: &str) -> Option<i64> {
        if let Val::Num(v) = self.get(k)? {
            v.parse().ok()
        } else {
            None
        }
    }
    pub fn boolean(&self, k: &str) -> Option<bool> {
        if let Val::Bool(v) = self.get(k)? {
            Some(*v)
        } else {
            None
        }
    }
    pub fn strings(&self, k: &str) -> Option<Vec<String>> {
        let Val::Raw(s) = self.get(k)? else {
            return None;
        };
        let mut items = Vec::new();
        json::array(s.as_bytes(), |v| {
            if let Val::Str(s) = v {
                items.push(s.into_owned());
                true
            } else {
                false
            }
        })?;
        Some(items)
    }
}
pub(crate) fn quote(s: &str) -> String {
    let mut out = Vec::new();
    json::str(&mut out, s.as_bytes());
    String::from_utf8(out)
        .unwrap()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
pub(super) fn cookie<'a>(r: &Req<'a>, name: &str) -> Option<&'a str> {
    r.headers("cookie")
        .filter_map(|h| std::str::from_utf8(h).ok())
        .flat_map(|h| h.split(';'))
        .find_map(|p| {
            let (k, v) = p.trim().split_once('=')?;
            (k.trim() == name).then(|| {
                v.strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .unwrap_or(v)
            })
        })
}
pub(super) fn set_cookie(c: &mut Ctx, name: &str, value: &str, seconds: u32) {
    c.header(
        "Set-Cookie",
        &format!("{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; Secure; SameSite=Lax"),
    );
}
pub(super) fn clear_browser(c: &mut Ctx) {
    set_cookie(c, SESSION_COOKIE, "", 0);
    c.header("Clear-Site-Data", "\"storage\"")
}
pub(crate) fn reply(status: u16, ctype: &'static str) -> Reply {
    Reply {
        status,
        ctype,
        extra: "",
        body: Body::Out,
    }
}
pub(super) fn json_reply(c: &mut Ctx, status: u16, body: &str) -> Reply {
    c.header("Cache-Control", "no-store");
    c.out.extend_from_slice(body.as_bytes());
    c.out.push(b'\n');
    reply(status, "application/json")
}
pub(super) fn fail(c: &mut Ctx, status: u16, msg: &str) -> Reply {
    c.out.clear();
    json_reply(c, status, &format!(r#"{{"error":"{msg}"}}"#))
}
pub(super) fn access_failure(c: &mut Ctx, e: Error) -> Reply {
    match e {
        Error::AccessUnavailable => fail(c, 503, "access_unavailable"),
        Error::AccessDenied => fail(c, 403, "access_denied"),
        _ => fail(c, 401, "login_required"),
    }
}
pub(crate) fn plain(c: &mut Ctx, status: u16, msg: &str) -> Reply {
    c.header("X-Content-Type-Options", "nosniff");
    let _ = writeln!(c.out, "{msg}");
    reply(status, "text/plain; charset=utf-8")
}
pub(super) fn html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
        .replace('+', "&#43;")
}
pub(super) fn redirect(r: &Req<'_>, c: &mut Ctx, url: &str) -> Reply {
    let target = if url.is_ascii() {
        url.to_owned()
    } else {
        url.bytes()
            .map(|b| {
                if b.is_ascii() {
                    (b as char).to_string()
                } else {
                    format!("%{b:02x}")
                }
            })
            .collect()
    };
    c.header("Location", &target);
    if r.method == "GET" {
        let _ = writeln!(
            c.out,
            "<a href=\"{}\">See Other</a>.\n",
            html(url).replace("&#43;", "+")
        );
    }
    reply(
        303,
        if matches!(r.method, "GET" | "HEAD") {
            "text/html; charset=utf-8"
        } else {
            ""
        },
    )
}
