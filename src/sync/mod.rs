//! Hosted mailbox service. Construct once per mote loop after store::start.
use crate::{auth, imap, mime, smtp, store};
use mote::rt;
use mote_pg as pg;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    fmt,
    ops::{Deref, DerefMut},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::{Change, Doc, Timestamp, sql};
mod mailbox;
mod monitor;
mod moves;
mod outbox;
mod prefetch;
mod push;
mod renames;
mod rules;
mod session;
use monitor::Monitor;
use session::{Signal, Slot, State};
const SECOND: Duration = Duration::from_secs(1);
fn stamp() -> String {
    outbox::stamp(outbox::now())
}
fn number<T: std::str::FromStr + Default>(d: &Doc, k: &str) -> T {
    d.raw(k).and_then(|v| v.parse().ok()).unwrap_or_default()
}
fn yes(d: &Doc, k: &str) -> bool {
    d.raw(k) == Some("true")
}
fn set(d: &mut Doc, k: &str, v: impl ToString) -> Result<()> {
    Ok(d.set_raw(k, &v.to_string())?)
}

/// Background work has no caller to report its errors to.
fn failed(level: &str, msg: &str, owner: &str, e: &dyn fmt::Display) {
    use mote::log::F::S;
    mote::log::event(
        level,
        msg,
        &[("owner", S(owner)), ("error", S(&e.to_string()))],
    )
}

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub enum Error {
    Auth(auth::Error),
    Store(store::Error),
    Imap(imap::Error),
    Smtp(smtp::Error),
    Mime(mime::Error),
    Io(std::io::Error),
    Invalid(&'static str),
    Message(String),
    InvalidSearchCursor,
    Stopped,
    Busy,
    AccountChanged,
    AccessPaused,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Imap(e) => e.fmt(f),
            Self::Smtp(e) => e.fmt(f),
            Self::Mime(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
            Self::Invalid(s) => f.write_str(s),
            Self::Message(s) => f.write_str(s),
            Self::InvalidSearchCursor => f.write_str("invalid search cursor"),
            Self::Stopped => f.write_str("mail sync stopped"),
            Self::Busy => f.write_str("mail sync busy"),
            Self::AccountChanged => f.write_str("mailbox account changed"),
            Self::AccessPaused => f.write_str("mail owner access is paused"),
        }
    }
}
impl std::error::Error for Error {}
macro_rules! convert {
    ($t:ty,$v:ident) => {
        impl From<$t> for Error {
            fn from(e: $t) -> Self {
                Self::$v(e)
            }
        }
    };
}
convert!(auth::Error, Auth);
convert!(store::Error, Store);
convert!(imap::Error, Imap);
convert!(smtp::Error, Smtp);
convert!(mime::Error, Mime);
convert!(std::io::Error, Io);
impl From<pg::Error> for Error {
    fn from(e: pg::Error) -> Self {
        Self::Store(e.into())
    }
}

#[derive(Clone)]
pub struct Service(Rc<Inner>);
struct Inner {
    auth: Rc<auth::Service>,
    key: [u8; 32],
    owners: RefCell<HashMap<String, Rc<State>>>,
    push: RefCell<Option<String>>,
    jobs: Signal,
    due: mote::task::State<[bool; 3]>,
    stopping: Signal,
    stopped: Cell<bool>,
    tasks: Cell<usize>,
    drain: Signal,
    prefetch: RefCell<VecDeque<(String, String)>>,
    queued: Signal,
}
#[derive(Clone)]
pub struct Mailbox {
    s: Service,
    owner: String,
    account: String,
    actor: String,
    tx_id: String,
}
pub struct Connection {
    pub mail: imap::Client,
    pub sender: smtp::Client,
    pub address: String,
}
pub struct Lease {
    connection: Option<Box<Connection>>,
    _permit: session::Permit,
    slot: Rc<Slot>,
}
impl Deref for Lease {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.connection.as_deref().unwrap()
    }
}
impl DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Connection {
        self.connection.as_deref_mut().unwrap()
    }
}
pub struct Watch(Rc<State>);
pub struct SyncHealth {
    pub last_progress_age_sec: i64,
    pub phase: String,
    pub reconnects_1h: i64,
}
pub struct Bootstrap {
    pub cursor: i64,
    pub folders: Vec<Doc>,
    pub status: Doc,
}
/// Messages as JSON, ready to send, without their bodies.
#[derive(Default)]
pub struct Page {
    pub json: Vec<u8>,
    pub rows: usize,
    last: String,
}
impl Page {
    /// Where the next page starts.
    pub fn last(&self) -> Result<Doc> {
        Ok(Doc::parse(&self.last)?)
    }
}
#[derive(Default)]
pub struct SearchPage {
    pub messages: Vec<Doc>,
    pub cursor: i64,
    pub more: bool,
    pub reset: bool,
    pub next: String,
}
impl auth::MailboxHooks for Service {
    async fn validate(&self, scope: &str, provider: &str, address: &str, password: &str) -> bool {
        self.validate(scope, provider, address, password)
            .await
            .is_ok()
    }
    async fn invalidate(&self, scope: &str, disconnect: bool) -> bool {
        self.invalidate(scope, disconnect).await.is_ok()
    }
}

// Bound aggregate responses even if a thread or history page contains many large cached bodies.
#[derive(Default)]
struct Rows {
    docs: Vec<Doc>,
    bytes: usize,
    error: Option<Error>,
}
impl Rows {
    fn add(&mut self, raw: &str) {
        if self.error.is_some() {
            return;
        }
        self.bytes += raw.len() + size_of::<imap::Email>();
        if self.bytes > 128 << 20 {
            self.error = Some(Error::Invalid("mail page too large"));
            return;
        }
        match Doc::parse(raw) {
            Ok(mut d) => {
                for key in ["bodyPlain", "bodyHTML", "inlineImages"] {
                    if matches!(d.raw(key), Some("null" | "{}" | "\"\"")) {
                        d.remove(key)
                    }
                }
                self.docs.push(d)
            }
            Err(e) => self.error = Some(e.into()),
        }
    }
    fn finish(self) -> Result<Vec<Doc>> {
        if let Some(e) = self.error {
            Err(e)
        } else {
            Ok(self.docs)
        }
    }
}
fn bare_address(v: &str) -> bool {
    mime::parse_address(v).is_ok_and(|a| a.address == v)
}
impl Service {
    pub async fn sync_health(&self) -> Result<SyncHealth> {
        let mut h = None;
        sql::health(&mut *pg::get().await?, |r| {
            h = Some(SyncHealth {
                last_progress_age_sec: r.last_progress_age_sec,
                phase: r.phase.into(),
                reconnects_1h: r.reconnects_1h,
            })
        })
        .await?;
        h.ok_or(store::Error::Missing.into())
    }
    pub async fn folders(&self, scope: &str, account: &str) -> Result<Vec<Doc>> {
        let mut rows = Rows::default();
        sql::folders(&mut *pg::get().await?, scope, account, |r| {
            rows.add(r.data.0)
        })
        .await?;
        rows.finish()
    }
    pub async fn status(&self, scope: &str, account: &str) -> Result<Doc> {
        let mut v = Err(store::Error::Missing);
        sql::status(&mut *pg::get().await?, scope, account, |r| {
            v = Doc::parse(r.data.0)
        })
        .await?;
        Ok(v?)
    }
    pub async fn cursor(&self, scope: &str, account: &str) -> Result<i64> {
        Ok(store::cursor(&mut *pg::get().await?, scope, account).await?)
    }
    pub async fn transaction_committed(
        &self,
        scope: &str,
        account: &str,
        tx_id: &str,
    ) -> Result<i64> {
        let mut seq = 0;
        sql::acknowledged(&mut *pg::get().await?, scope, account, tx_id, |r| {
            seq = r.seq
        })
        .await?;
        Ok(seq)
    }
    pub async fn bootstrap(&self, scope: &str, account: &str) -> Result<Bootstrap> {
        let mut folders = Rows::default();
        let mut status = Err(store::Error::Missing);
        let cursor = store::bootstrap(
            &mut *pg::get().await?,
            scope,
            account,
            |r| folders.add(r.data.0),
            |r| status = Doc::parse(r.data.0),
        )
        .await?;
        Ok(Bootstrap {
            cursor,
            folders: folders.finish()?,
            status: status?,
        })
    }
    pub async fn history(
        &self,
        scope: &str,
        account: &str,
        (before, key): (Option<Timestamp>, &str),
        take: usize,
        (prefix, suffix): (&str, &str),
    ) -> Result<Page> {
        let mut page = Page::default();
        let mut error = None;
        let db = &mut *pg::get().await?;
        sql::history(db, scope, account, before, key, take as i64, |r| {
            page.rows += 1;
            page.last.clear();
            page.last.push_str(r.data.0);
            page.json.extend_from_slice(prefix.as_bytes());
            if let Err(e) = store::write_public(&mut page.json, r.data.0) {
                error = Some(e)
            }
            page.json.extend_from_slice(suffix.as_bytes());
        })
        .await?;
        error.map_or(Ok(page), |e| Err(e.into()))
    }
    pub async fn history_missing(&self, scope: &str, account: &str, cursor: i64) -> Result<bool> {
        let mut missing = false;
        sql::history_missing(&mut *pg::get().await?, scope, account, cursor, |r| {
            missing = r.missing
        })
        .await?;
        Ok(missing)
    }
    pub async fn changes(
        &self,
        scope: &str,
        account: &str,
        cursor: i64,
    ) -> Result<Vec<(i64, String)>> {
        let mut rows = vec![];
        sql::changes(&mut *pg::get().await?, scope, account, cursor, |r| {
            rows.push(r.public_json().map(|s| (r.seq, s)))
        })
        .await?;
        Ok(rows.into_iter().collect::<store::Result<_>>()?)
    }
    pub async fn thread(&self, scope: &str, account: &str, id: &str) -> Result<Vec<Doc>> {
        let mut rows = Rows::default();
        sql::thread(&mut *pg::get().await?, scope, account, id, |r| {
            rows.add(r.data.0)
        })
        .await?;
        rows.finish()
    }
    pub async fn activity(&self, scope: &str, account: &str) -> Result<Vec<String>> {
        let mut rows = vec![];
        store::activity(&mut *pg::get().await?, scope, account, |r| {
            rows.push(r.public_json())
        })
        .await?;
        Ok(rows.into_iter().collect::<store::Result<_>>()?)
    }
    pub async fn preferences(&self, scope: &str) -> Result<Doc> {
        Ok(store::preferences(&mut *pg::get().await?, scope).await?)
    }
    pub async fn save_preferences(&self, scope: &str, prefs: Doc) -> Result<()> {
        let mut w = store::write(scope).await;
        let account = self.account(scope).await?;
        w.save_preferences(&mut *pg::get().await?, &account, prefs, bare_address)
            .await?;
        Ok(())
    }
    pub async fn patch_preferences(&self, scope: &str, patch: &Doc) -> Result<()> {
        let mut w = store::write(scope).await;
        let account = self.account(scope).await?;
        w.patch_preferences(&mut *pg::get().await?, &account, patch, bare_address)
            .await?;
        Ok(())
    }
    pub async fn sender_identity(&self, scope: &str, requested: &str) -> Result<String> {
        let account = self.account(scope).await?;
        let prefs = self.preferences(scope).await?;
        let requested = if requested.is_empty() {
            &account
        } else {
            requested
        };
        let address = mime::parse_address(requested)?.address;
        if let Some(raw) = prefs.raw("identities").filter(|s| *s != "null") {
            for identity in Doc::array(raw)? {
                let email = identity.text("address");
                if email.eq_ignore_ascii_case(&address) {
                    let name = identity.text("name");
                    return Ok(if name.is_empty() {
                        format!("<{email}>")
                    } else {
                        format!(
                            "\"{}\" <{email}>",
                            name.replace('\\', "\\\\").replace('"', "\\\"")
                        )
                    });
                }
            }
        }
        if account.eq_ignore_ascii_case(&address) {
            Ok(account)
        } else {
            Err(Error::Invalid("sender is not a configured identity"))
        }
    }
    pub async fn mirror_search(
        &self,
        scope: &str,
        account: &str,
        search: store::Search<'_>,
    ) -> Result<(Vec<u8>, i64)> {
        let mut out = Vec::new();
        let mut error = None;
        let db = &mut *pg::get().await?;
        let count = store::mirror_search(db, scope, account, search, |r| {
            if !out.is_empty() {
                out.push(b',')
            }
            if let Err(e) = store::write_public(&mut out, r.data.0) {
                error = Some(e)
            }
        })
        .await?;
        error.map_or(Ok((out, count)), |e| Err(e.into()))
    }
}
