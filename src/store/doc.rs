//! Flat documents keep Go's internal underscore fields and nested JSON intact.
use super::{Error, Result};
use mote::json::{self, Val};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct Doc(BTreeMap<String, String>);

pub(super) fn quote(text: &str) -> String {
    let mut out = vec![];
    crate::imap::json_string(&mut out, text);
    String::from_utf8(out).unwrap()
}
fn encode(v: Val<'_>) -> String {
    match v {
        Val::Str(s) => quote(&s),
        Val::Num(n) | Val::Raw(n) => n.to_owned(),
        Val::Null => "null".into(),
        Val::Bool(b) => b.to_string(),
    }
}
impl Doc {
    pub fn parse(raw: &str) -> Result<Self> {
        let mut doc = Self::default();
        json::object(raw.as_bytes(), |key, v| {
            doc.0.insert(key.into(), encode(v)).is_none()
        })
        .ok_or(Error::Invalid("invalid mail document"))?;
        Ok(doc)
    }
    pub fn array(raw: &str) -> Result<Vec<Self>> {
        let mut docs = vec![];
        json::array(raw.as_bytes(), |v| {
            if let Val::Raw(s) = v
                && let Ok(d) = Self::parse(s)
            {
                docs.push(d);
                true
            } else {
                false
            }
        })
        .ok_or(Error::Invalid("invalid document array"))?;
        Ok(docs)
    }
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
    pub fn text(&self, key: &str) -> String {
        let Some(v) = self.raw(key) else {
            return String::new();
        };
        let mut out = String::new();
        json::array(format!("[{v}]").as_bytes(), |v| {
            if let Val::Str(s) = v {
                out = s.into_owned();
            }
            true
        });
        out
    }
    pub fn strings(&self, key: &str) -> Result<Vec<String>> {
        let mut out = vec![];
        if let Some(a) = self.raw(key)
            && a != "null"
        {
            json::array(a.as_bytes(), |v| {
                if let Val::Str(s) = v {
                    out.push(s.into_owned());
                    true
                } else {
                    false
                }
            })
            .ok_or(Error::Invalid("invalid string array"))?;
        }
        Ok(out)
    }
    pub fn remove(&mut self, key: &str) {
        self.0.remove(key);
    }
    pub fn set(&mut self, key: &str, value: &str) {
        self.0.insert(key.into(), quote(value));
    }
    pub fn set_raw(&mut self, key: &str, raw: &str) -> Result<()> {
        if !json::valid(raw.as_bytes()) {
            return Err(Error::Invalid("invalid JSON value"));
        }
        self.0.insert(key.into(), raw.into());
        Ok(())
    }
    pub fn set_docs(&mut self, key: &str, docs: &[Self]) {
        self.0.insert(
            key.into(),
            format!(
                "[{}]",
                docs.iter().map(Self::json).collect::<Vec<_>>().join(",")
            ),
        );
    }
    pub fn set_strings(&mut self, key: &str, items: &[String]) {
        self.0.insert(
            key.into(),
            format!(
                "[{}]",
                items.iter().map(|s| quote(s)).collect::<Vec<_>>().join(",")
            ),
        );
    }
    pub fn json(&self) -> String {
        self.ordered(self.0.keys().map(String::as_str))
    }
    pub fn public_json(&self) -> String {
        self.ordered(
            self.0
                .keys()
                .filter(|k| !k.starts_with('_'))
                .map(String::as_str),
        )
    }
    pub(super) fn ordered<'a>(&self, keys: impl Iterator<Item = &'a str>) -> String {
        let mut out = String::from("{");
        for k in keys {
            if let Some(v) = self.raw(k) {
                if out.len() > 1 {
                    out.push(',');
                }
                out.push_str(&quote(k));
                out.push(':');
                out.push_str(v);
            }
        }
        out.push('}');
        out
    }
    pub(super) fn fields(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
    pub(super) fn scoped(&self, owner: &str, account: &str) -> bool {
        self.text("_owner") == owner && self.text("_account") == account
    }
}

// encoding/json escapes HTML even inside the strings being fingerprinted.
pub(super) fn go_json(raw: &str) -> String {
    raw.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
fn hash(data: &[u8]) -> String {
    const URL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(43);
    let mut bits = 0;
    let mut acc = 0u32;
    for byte in mote_pg::sha256(data) {
        acc = (acc << 8) | u32::from(byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(URL[((acc >> bits) & 63) as usize] as char);
        }
    }
    out.push(URL[((acc << (6 - bits)) & 63) as usize] as char);
    out
}
pub fn identity(parts: &[&str]) -> String {
    let values = parts.iter().map(|s| quote(s)).collect::<Vec<_>>().join(",");
    hash(go_json(&format!("[{values}]")).as_bytes())
}
pub fn message_key(owner: &str, account: &str, folder: &str, validity: u32, uid: &str) -> String {
    identity(&[owner, account, folder, &validity.to_string(), uid])
}
pub fn outbox_key(owner: &str, transaction: &str) -> String {
    hash(format!("{owner}\0{transaction}").as_bytes())
}
