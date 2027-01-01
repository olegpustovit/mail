//! Mail's existing sessions, OAuth records and encrypted ID flows predate mote-auth.
//! They have different wire formats, lifetimes and subject-binding requirements.
mod access;
mod accounts;
mod http;
mod identity;
mod oauth;
#[cfg(test)]
mod tests;
mod wire;

use crate::db::auth as sql;
pub use accounts::{Mailbox, MailboxHooks, mailbox_id, mailbox_owner};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as URL},
};
pub use identity::IdentityConfig;
use mote::{
    hash::sha256,
    http::{Body, Ctx, Reply, Req},
    json::{self, Val},
    rt,
};
use mote_pg as pg;
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use wire::*;
pub(crate) use wire::{Params, decode, plain, quote, reply};

#[derive(Debug)]
pub enum Error {
    Config(&'static str),
    Database(pg::Error),
    Unauthorized,
    AccessDenied,
    AccessUnavailable,
    MailboxNotFound,
    PrimaryExists,
    MailboxProvider,
    NotConnected,
    InvalidSecret,
}
impl From<pg::Error> for Error {
    fn from(e: pg::Error) -> Self {
        Self::Database(e)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Config(msg) => msg,
            Self::Database(e) => return e.fmt(f),
            Self::Unauthorized => "unauthorized",
            Self::AccessDenied => "mail app access denied",
            Self::AccessUnavailable => "mail app access unavailable",
            Self::MailboxNotFound => "mailbox not found",
            Self::PrimaryExists => "primary iCloud account is already linked",
            Self::MailboxProvider => "mailbox is already linked with a different provider",
            Self::NotConnected => "connect an iCloud account first",
            Self::InvalidSecret => "invalid encrypted mailbox password",
        })
    }
}
impl std::error::Error for Error {}

pub struct Service {
    pub base_url: String,
    key: [u8; 32],
    id: Option<identity::Client>,
    leases: Mutex<HashMap<String, Instant>>,
    checking: access::Gates,
    editing: access::Gates,
    limit: Mutex<(Instant, u32)>,
}

pub fn allowed(email: &str) -> bool {
    let email = email.to_lowercase();
    email == "ursus95@gmail.com" || (email.ends_with("@olegpustovit.com") && valid_address(&email))
}
fn valid_address(s: &str) -> bool {
    fn atom(s: &str) -> bool {
        s.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b > 32 && b != 127 && !b"()<>[]:;@\\,\"".contains(&b))
        })
    }
    let Some((user, domain)) = s.split_once('@') else {
        return false;
    };
    atom(user)
        && (atom(domain)
            || domain
                .strip_prefix('[')
                .and_then(|d| d.strip_suffix(']'))
                .is_some_and(|d| d.parse::<std::net::IpAddr>().is_ok()))
}
pub fn hash(s: &str) -> String {
    URL.encode(sha256(s.as_bytes()))
}
fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    SystemRandom::new().fill(&mut b).expect("OS randomness");
    b
}
pub fn random() -> String {
    URL.encode(random_bytes::<32>())
}
fn key(s: &str) -> Option<[u8; 32]> {
    STANDARD
        .decode(s.replace(['\n', '\r'], ""))
        .ok()?
        .try_into()
        .ok()
}
fn cipher(key: &[u8; 32]) -> aead::LessSafeKey {
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).expect("32 byte key"))
}
// Go cipher.AEAD.Seal(nonce, nonce, ...): 12-byte nonce, ciphertext, tag; no version byte.
fn seal(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    let nonce = random_bytes();
    let mut bytes = nonce.to_vec();
    bytes.extend_from_slice(plain);
    let tag = cipher(key)
        .seal_in_place_separate_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(aad),
            &mut bytes[12..],
        )
        .expect("bounded secret");
    bytes.extend_from_slice(tag.as_ref());
    bytes
}
fn open<'a>(key: &[u8; 32], aad: &[u8], bytes: &'a mut [u8]) -> Option<&'a [u8]> {
    let (nonce, data) = bytes.split_first_chunk_mut::<12>()?;
    Some(
        cipher(key)
            .open_in_place(
                aead::Nonce::assume_unique_for_key(*nonce),
                aead::Aad::from(aad),
                data,
            )
            .ok()?,
    )
}
fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

impl Service {
    pub fn new(base_url: &str, encryption_key: &str) -> Result<Self, Error> {
        if !base_url.starts_with("https://") || origin(base_url) != Some(base_url) {
            return Err(Error::Config("MAIL_BASE_URL must be an HTTPS origin"));
        }
        let key = key(encryption_key).ok_or(Error::Config(
            "MAIL_ENCRYPTION_KEY must encode 32 bytes in base64",
        ))?;
        Ok(Self {
            base_url: base_url.into(),
            key,
            id: None,
            leases: Default::default(),
            checking: Default::default(),
            editing: Default::default(),
            limit: Mutex::new((Instant::now(), 0)),
        })
    }
    /// Call once after configuring and migrating the shared mote_pg pool.
    pub async fn from_env() -> Result<Self, Error> {
        let mut service = Self::new(
            env("MAIL_BASE_URL").trim_end_matches('/'),
            &env("MAIL_ENCRYPTION_KEY"),
        )?;
        service.enable_identity(IdentityConfig::from_env()?).await?;
        rt::spawn(async {
            while !rt::draining() {
                rt::sleep(Duration::from_secs(60)).await;
                if async { sql::sweep(&mut *pg::get().await?).await }
                    .await
                    .is_err()
                {
                    mote::log::event("warn", "expire auth rows", &[])
                }
            }
        });
        Ok(service)
    }
    pub async fn session(&self, r: &Req<'_>) -> Result<String, Error> {
        let token = session_cookie(r).ok_or(Error::Unauthorized)?;
        self.session_token(token).await
    }
    pub(crate) async fn session_token(&self, token: &str) -> Result<String, Error> {
        let rec = record(token, "session").await?;
        if !allowed(&rec.email) {
            return Err(Error::Unauthorized);
        }
        self.check_record(&rec, false).await?;
        Ok(rec.email)
    }
    pub async fn authenticate_client(&self, r: &Req<'_>) -> Result<(String, String), Error> {
        let (scheme, token) = r
            .header("Authorization")
            .and_then(|v| v.split_once(' '))
            .ok_or(Error::Unauthorized)?;
        if !scheme.eq_ignore_ascii_case("Bearer") || token.is_empty() || token.contains(' ') {
            return Err(Error::Unauthorized);
        }
        let rec = record(token, "access").await?;
        if !allowed(&rec.email) || rec.resource != format!("{}/mcp", self.base_url) {
            return Err(Error::Unauthorized);
        }
        self.check_record(&rec, false).await?;
        if sql::touch(&mut *pg::get().await?, &hash(token), |_| {}).await? == 0 {
            return Err(Error::Unauthorized);
        }
        Ok((rec.email, format!("mcp:{}", rec.client_id)))
    }
    pub async fn active_session(&self, owner: &str, id: &str) -> Result<bool, Error> {
        Ok(sql::active_session(&mut *pg::get().await?, owner, id, |_| {}).await? == 1)
    }
}

struct Record {
    subject: String,
    email: String,
    data: String,
    client_id: String,
    redirect: String,
    challenge: String,
    resource: String,
    family: String,
}
impl From<sql::Record<'_>> for Record {
    fn from(r: sql::Record<'_>) -> Self {
        Self {
            subject: r.subject.into(),
            email: r.email.into(),
            data: r.data.into(),
            client_id: r.client_id.into(),
            redirect: r.redirect.into(),
            challenge: r.challenge.into(),
            resource: r.resource.into(),
            family: r.family.into(),
        }
    }
}
async fn record(token: &str, kind: &str) -> Result<Record, Error> {
    let mut rec = None;
    let mut db = pg::get().await?;
    let id = hash(token);
    if kind == "consent" {
        sql::take_consent(&mut db, &id, |r| rec = Some(r.into())).await?;
    } else {
        sql::record(&mut db, &id, kind, |r| rec = Some(r.into())).await?;
    }
    rec.ok_or(Error::Unauthorized)
}
async fn issue(
    kind: &str,
    email: &str,
    subject: &str,
    data: &str,
    seconds: i32,
) -> Result<String, Error> {
    let token = random();
    sql::put(
        &mut *pg::get().await?,
        &hash(&token),
        kind,
        email,
        subject,
        data,
        seconds,
    )
    .await?;
    Ok(token)
}
async fn clear_session(r: &Req<'_>) -> Result<(), Error> {
    if let Some(token) = session_cookie(r) {
        sql::logout(&mut *pg::get().await?, &hash(token)).await?;
    }
    Ok(())
}
pub const SESSION_COOKIE: &str = "__Host-mail_session";
pub fn session_cookie<'a>(r: &Req<'a>) -> Option<&'a str> {
    cookie(r, SESSION_COOKIE)
}
