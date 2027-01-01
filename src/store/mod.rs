//! Durable mail state. The generated queries stream borrowed rows; copy only
//! what the caller needs across awaits (and never hold Pg for IMAP/SMTP).
mod migrations;
pub use crate::db::store as sql;
pub use migrations::migrate;
