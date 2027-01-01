//! Hosted mailbox service. Construct once per mote loop after store::start.
use crate::{auth, imap, mime, smtp, store};
use mote_pg as pg;
use std::{
    fmt,
    ops::{Deref, DerefMut},
    rc::Rc,
    sync::Arc,
};
use store::{Doc, Timestamp};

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
pub struct Lease(Connection);
impl Deref for Lease {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.0
    }
}
impl DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}
pub struct Watch;
pub struct SyncHealth {
    pub last_progress_age_sec: i64,
    pub phase: String,
    pub reconnects_1h: i64,
}
pub struct Bootstrap {
    pub cursor: i64,
    pub folders: Vec<Doc>,
    pub messages: Vec<Doc>,
    pub status: Doc,
}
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
#[allow(unused_variables)]
impl Service {
    pub async fn new(auth: Rc<auth::Service>, encryption_key: &str) -> Result<Self> {
        todo!()
    }
    pub fn auth(&self) -> &auth::Service {
        &self.0.auth
    }
    pub fn key(&self) -> &[u8; 32] {
        &self.0.key
    }
    pub fn configure_push(&self, subject: &str) {
        todo!()
    }
    pub fn push_subject(&self) -> String {
        todo!()
    }
    pub fn wake_jobs(&self) {
        todo!()
    }
    pub fn is_active(&self, scope: &str) -> bool {
        todo!()
    }
    pub fn watch(&self, scope: &str) -> Result<Watch> {
        todo!()
    }
    pub fn changed(&self, scope: &str) -> Arc<mote::rt::Topic> {
        store::changed(scope)
    }
    pub fn stopped(&self) -> bool {
        todo!()
    }
    pub async fn start(&self, scope: &str) -> Result<()> {
        todo!()
    }
    pub async fn close(&self) -> Result<()> {
        todo!()
    }
    pub async fn validate(
        &self,
        scope: &str,
        provider: &str,
        address: &str,
        password: &str,
    ) -> Result<()> {
        todo!()
    }
    pub async fn invalidate(&self, scope: &str, disconnect: bool) -> Result<()> {
        todo!()
    }
    pub async fn account(&self, scope: &str) -> Result<String> {
        todo!()
    }
    pub async fn mailbox(&self, scope: &str, actor: &str) -> Result<Mailbox> {
        todo!()
    }
    pub async fn acquire(&self, scope: &str, actor: &str) -> Result<Lease> {
        todo!()
    }
    pub async fn acquire_bulk(&self, scope: &str) -> Result<Lease> {
        todo!()
    }
    pub async fn owner_work<T>(
        &self,
        scope: &str,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        todo!()
    }
    pub async fn refresh(
        &self,
        scope: &str,
        actor: &str,
        tx_id: &str,
        folders: &[&str],
    ) -> Result<()> {
        todo!()
    }
    pub async fn wait_ready(&self, scope: &str) -> Result<()> {
        todo!()
    }
    pub async fn sync_health(&self) -> Result<SyncHealth> {
        todo!()
    }
    pub async fn folders(&self, scope: &str, account: &str) -> Result<Vec<Doc>> {
        todo!()
    }
    pub async fn status(&self, scope: &str, account: &str) -> Result<Doc> {
        todo!()
    }
    pub async fn cursor(&self, scope: &str, account: &str) -> Result<i64> {
        todo!()
    }
    pub async fn transaction_committed(
        &self,
        scope: &str,
        account: &str,
        tx_id: &str,
    ) -> Result<i64> {
        todo!()
    }
    pub async fn bootstrap(&self, scope: &str, account: &str) -> Result<Bootstrap> {
        todo!()
    }
    pub async fn history(
        &self,
        scope: &str,
        account: &str,
        before: Option<Timestamp>,
        key: &str,
    ) -> Result<Vec<Doc>> {
        todo!()
    }
    pub async fn history_missing(&self, scope: &str, account: &str, cursor: i64) -> Result<bool> {
        todo!()
    }
    pub async fn changes(
        &self,
        scope: &str,
        account: &str,
        cursor: i64,
    ) -> Result<Vec<(i64, String)>> {
        todo!()
    }
    pub async fn thread(&self, scope: &str, account: &str, id: &str) -> Result<Vec<Doc>> {
        todo!()
    }
    pub async fn activity(&self, scope: &str, account: &str) -> Result<Vec<String>> {
        todo!()
    }
    pub async fn undo_activity(&self, scope: &str, account: &str, sequence: i64) -> Result<()> {
        todo!()
    }
    pub async fn preferences(&self, scope: &str) -> Result<Doc> {
        todo!()
    }
    pub async fn save_preferences(&self, scope: &str, prefs: Doc) -> Result<()> {
        todo!()
    }
    pub async fn patch_preferences(&self, scope: &str, patch: &Doc) -> Result<()> {
        todo!()
    }
    pub async fn sender_identity(&self, scope: &str, requested: &str) -> Result<String> {
        todo!()
    }
    pub async fn mirror_search(
        &self,
        scope: &str,
        account: &str,
        folder: &str,
        query: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Doc>, i64)> {
        todo!()
    }
    pub async fn remote_search(
        &self,
        scope: &str,
        account: &str,
        query: &str,
        next: &str,
    ) -> Result<SearchPage> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Connection {
    pub async fn send(&mut self, mail: smtp::Outgoing) -> Result<()> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Mailbox {
    pub fn address(&self) -> &str {
        &self.account
    }
    pub fn transaction(mut self, tx: &str) -> Self {
        self.tx_id = tx.into();
        self
    }
    pub async fn change<T>(
        &self,
        folders: &[&str],
        allow_rename: bool,
        apply: impl AsyncFnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        todo!()
    }
    pub async fn list_folders(&self) -> Result<Vec<String>> {
        todo!()
    }
    pub async fn uid_validity(&self, folder: &str) -> Result<u32> {
        todo!()
    }
    pub async fn search_emails(
        &self,
        folder: &str,
        query: &str,
        filters: &imap::EmailFilters,
    ) -> Result<(Vec<imap::Email>, usize)> {
        todo!()
    }
    pub async fn count_emails(&self, folder: &str, filters: &imap::EmailFilters) -> Result<usize> {
        todo!()
    }
    pub async fn cached_email(
        &self,
        folder: &str,
        id: &str,
        validity: u32,
    ) -> Result<Option<imap::Email>> {
        todo!()
    }
    pub async fn get_email(&self, folder: &str, id: &str) -> Result<imap::Email> {
        todo!()
    }
    pub async fn get_attachment(
        &self,
        folder: &str,
        id: &str,
        filename: &str,
    ) -> Result<mime::Attachment> {
        todo!()
    }
    pub async fn mark_read(&self, folder: &str, id: &str, read: bool) -> Result<()> {
        todo!()
    }
    pub async fn flag_email(&self, folder: &str, id: &str, kind: &str, color: &str) -> Result<()> {
        todo!()
    }
    pub async fn move_email(&self, from: &str, to: &str, id: &str) -> Result<()> {
        todo!()
    }
    pub async fn delete_email(&self, folder: &str, id: &str, permanent: bool) -> Result<()> {
        todo!()
    }
    pub async fn create_folder(&self, name: &str, parent: &str) -> Result<()> {
        todo!()
    }
    pub async fn delete_folder(&self, name: &str, force: bool) -> Result<(bool, usize)> {
        todo!()
    }
    pub async fn save_draft(
        &self,
        from: &str,
        to: &[String],
        subject: &str,
        body: &str,
        opts: imap::DraftOptions,
    ) -> Result<String> {
        todo!()
    }
    pub async fn send_email(&self, mail: smtp::Outgoing) -> Result<()> {
        todo!()
    }
    pub async fn reply_to_email(
        &self,
        original: &imap::Email,
        all: bool,
        mail: smtp::Outgoing,
    ) -> Result<()> {
        todo!()
    }
}
