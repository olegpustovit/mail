//! Durable mail state. Generated row callbacks borrow the PG buffer. Acquire
//! write(owner) before getting a connection, and release Pg before IMAP/SMTP.
mod doc;
mod jobs;
mod journal;
mod migrations;
mod moves;
mod preferences;
mod renames;
mod rules;
mod search;
mod threading;
mod writer;

pub use crate::db::{Timestamp, store as sql};
pub use doc::{Doc, identity, message_key, outbox_key};
pub use jobs::{Arrival, Delivery, Device, Send, check_rename, finish_send, push_window};
pub use journal::{Change, activity, bootstrap, cursor, recover};
pub use migrations::migrate;
use mote_pg::{self as pg, Pg};
pub use moves::decorate_moves;
pub use preferences::{preferences, validate_preferences, validate_rule};
pub use renames::{Rename, remap_sources};
pub use rules::{action_enabled, matches_rule, rule_digest, rule_job};
pub use search::{Search, mirror_search};
pub use threading::{fingerprint, prepare_batch};
pub use writer::{Writer, changed, write};

#[derive(Debug)]
pub enum Error {
    Db(pg::Error),
    Invalid(&'static str),
    Missing,
    RenamePending,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => e.fmt(f),
            Self::Invalid(reason) => f.write_str(reason),
            Self::RenamePending => f.write_str("folder rename recovery is pending"),
            Self::Missing => f.write_str("no rows in result set"),
        }
    }
}
impl std::error::Error for Error {}
impl From<pg::Error> for Error {
    fn from(e: pg::Error) -> Self {
        Self::Db(e)
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// Run once before traffic. An interrupted SMTP attempt must never be resent automatically.
pub async fn start(url: &str) -> Result<()> {
    migrate(url).await?;
    let mut db = Pg::connect(url).await?;
    recover(&mut db, "").await?;
    sql::interrupted(&mut db).await?;
    Ok(())
}

/// Once a minute. A failed operation must not prevent later tables being swept.
pub async fn sweep(db: &mut Pg) -> Result<()> {
    let results = [
        sql::sweep_changelog(db).await,
        sql::sweep_moves(db).await,
        sql::sweep_folder_ops(db).await,
        sql::sweep_rule_jobs(db).await,
        sql::sweep_rule_applications(db).await,
        sql::sweep_outbox(db).await,
    ];
    Ok(results
        .into_iter()
        .collect::<std::result::Result<(), _>>()?)
}

impl Writer<'_> {
    pub async fn unlink(&mut self, db: &mut Pg) -> Result<()> {
        let owner = self.owner;
        let mut tx = db.transaction().await?;
        sql::unlink_messages(&mut tx, owner).await?;
        sql::unlink_folders(&mut tx, owner).await?;
        sql::unlink_thread_nodes(&mut tx, owner).await?;
        sql::unlink_changelog(&mut tx, owner).await?;
        sql::unlink_push_devices(&mut tx, owner).await?;
        sql::unlink_rule_jobs(&mut tx, owner).await?;
        sql::unlink_rule_applications(&mut tx, owner).await?;
        sql::unlink_sync_status(&mut tx, owner).await?;
        if owner.split_once('\n').is_some_and(|(_, id)| !id.is_empty()) {
            sql::unlink_preferences(&mut tx, owner).await?;
            sql::unlink_sync_counters(&mut tx, owner).await?;
        }
        sql::unlink_outbox(&mut tx, owner).await?;
        sql::unlink_moves(&mut tx, owner).await?;
        sql::unlink_folder_ops(&mut tx, owner).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
