//! IMAP command and read-only monitor connections. Only one command can own a wire.
use crate::mime;
use mote::{client::Wire, rt};
use std::{collections::VecDeque, fmt, io, time::Duration};
use wire::{Reader, Row, Value, field};

mod email;
mod events;
mod fetch;
mod folders;
mod mutation;
mod search;
#[cfg(test)]
mod tests;
mod wire;

pub use email::{Attachment, Email};
pub use events::{EventKind, SyncEvent};
pub use folders::{FolderInfo, StorageQuota};
pub use mutation::{DraftOptions, Location, flag_color};
pub use search::{EmailFilters, Query, SearchPage, compare_email_date};

const MAX_MESSAGE: usize = mime::MAX_MESSAGE_SIZE;
const MAX_UIDS: usize = 2_000_000;
const MAX_RESULT_BYTES: usize = 128 << 20;
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Closed,
    Authentication,
    SyncAuthentication(String),
    Timeout(String, u64),
    Protocol(&'static str),
    Limit(&'static str),
    Server(String),
    Invalid(String),
    LocationChanged,
    MarkerUnsupported,
    MessageTooLarge,
    NotFound,
    MissingBody,
    MalformedFetch,
    DraftSaved { id: String, source: Box<Error> },
    FolderNotEmpty { name: String, count: usize },
}
impl Error {
    fn context(self, action: impl fmt::Display) -> Self {
        match self {
            Self::Server(reason) => Self::Server(format!("{action}: {reason}")),
            Self::Io(reason) => {
                Self::Io(io::Error::new(reason.kind(), format!("{action}: {reason}")))
            }
            other => other,
        }
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<mime::Error> for Error {
    fn from(e: mime::Error) -> Self {
        Self::Invalid(e.to_string())
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Closed => f.write_str("IMAP connection is closed"),
            Self::Authentication => f.write_str("IMAP authentication/setup failed"),
            Self::SyncAuthentication(s) => write!(f, "IMAP app password was rejected: {s}"),
            Self::Timeout(name, secs) => write!(f, "IMAP {name} timed out after {secs}s"),
            Self::Protocol(s) => write!(f, "imapwire: {s}"),
            Self::Limit(s) => write!(f, "IMAP {s} exceeds limit"),
            Self::Server(s) | Self::Invalid(s) => f.write_str(s),
            Self::LocationChanged => f.write_str("message location changed"),
            Self::MarkerUnsupported => f.write_str("server does not support recoverable moves"),
            Self::MessageTooLarge => write!(
                f,
                "email message exceeds maximum size of {MAX_MESSAGE} bytes"
            ),
            Self::NotFound => f.write_str("email not found"),
            Self::MissingBody => f.write_str("failed to get message body"),
            Self::MalformedFetch => f.write_str("imapwire: malformed FETCH data"),
            Self::DraftSaved { source, .. } => write!(
                f,
                "draft saved, but replacing its previous version failed: {source}"
            ),
            Self::FolderNotEmpty { name, count } => {
                write!(f, "folder {name} is not empty (contains {count} emails)")
            }
        }
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    ICloud,
    Gmail,
}
impl Provider {
    pub fn host(self) -> &'static str {
        match self {
            Self::ICloud => "imap.mail.me.com",
            Self::Gmail => "imap.gmail.com",
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ICloud => "icloud",
            Self::Gmail => "gmail",
        }
    }
}
impl TryFrom<&str> for Provider {
    type Error = Error;
    fn try_from(s: &str) -> Result<Self> {
        match s {
            "icloud" => Ok(Self::ICloud),
            "gmail" => Ok(Self::Gmail),
            _ => Err(Error::Invalid(format!("unsupported mail provider {s:?}"))),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Command,
    Sync,
}

pub struct Client<W = mote_tls::Tls> {
    wire: Option<Reader<W>>,
    tag: u64,
    username: String,
    provider: Provider,
    mode: Mode,
    caps: Vec<String>,
    qresync: bool,
    idle_rejected: bool,
    selected: FolderInfo,
    events: VecDeque<SyncEvent>,
}
impl Client {
    pub async fn connect(
        provider: Provider,
        username: &str,
        password: &str,
        mode: Mode,
    ) -> Result<Self> {
        let conn = rt::timeout(Duration::from_secs(30), async {
            #[cfg(all(feature = "parity", debug_assertions))]
            if let Some(test) = crate::config::test_mail() {
                let io = rt::Io::connect(test.imap).await?;
                return mote_tls::Tls::over_test_ca(io, provider.host(), &test.ca).await;
            }
            mote_tls::Tls::connect(provider.host(), 993).await
        })
        .await
        .and_then(|r| r)
        .map_err(|e| {
            Error::Io(e).context(if mode == Mode::Sync {
                "connect IMAP sync"
            } else {
                "connect IMAP"
            })
        })?;
        Self::login(conn, provider, username, password, mode).await
    }
}

fn has(list: &[String], s: &str) -> bool {
    list.iter().any(|v| v.eq_ignore_ascii_case(s))
}
fn quote(s: &str) -> Result<String> {
    if s.contains(['\r', '\n', '\0']) || s.len() > 65536 {
        return Err(Error::Invalid("invalid IMAP string".into()));
    }
    if !s.is_ascii() {
        return Ok(format!("{{{}}}\r\n{s}", s.len()));
    }
    Ok(format!(
        "\"{}\"",
        s.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}
pub fn parse_uid(s: &str) -> Result<u32> {
    s.parse()
        .ok()
        .filter(|&n| n > 0 && s.as_bytes()[0].is_ascii_digit())
        .ok_or_else(|| {
            Error::Invalid(format!(
                "invalid email ID {s:?}: expected a positive numeric UID"
            ))
        })
}
impl<W: Wire> Client<W> {
    pub async fn login(
        io: W,
        provider: Provider,
        username: &str,
        password: &str,
        mode: Mode,
    ) -> Result<Self> {
        let mut wire = Reader::new(io);
        let mut greeting = rt::timeout(
            Duration::from_secs(if mode == Mode::Sync { 20 } else { 30 }),
            wire.row(),
        )
        .await
        .map_err(Error::Io)
        .and_then(|r| r)
        .map_err(|e| e.context("IMAP greeting"))?;
        if greeting.tag != "*" || !matches!(greeting.kind.as_str(), "OK" | "PREAUTH") {
            return Err(Error::Protocol("IMAP greeting"));
        }
        let mut c = Self {
            wire: Some(wire),
            tag: 0,
            provider,
            username: username.into(),
            mode,
            caps: Vec::new(),
            qresync: false,
            idle_rejected: false,
            selected: FolderInfo::default(),
            events: VecDeque::new(),
        };
        if greeting.kind != "PREAUTH" {
            let command = format!("LOGIN {} {}", quote(username)?, quote(password)?);
            greeting = c.command(&command).await.map_err(|e| {
                if mode == Mode::Sync {
                    Error::SyncAuthentication(if matches!(e, Error::Server(_)) {
                        "LOGIN failed".into()
                    } else {
                        e.to_string()
                    })
                } else {
                    Error::Authentication
                }
            })?;
        }
        if greeting.code("CAPABILITY") {
            c.caps = greeting.data[1..]
                .iter()
                .map(|x| x.text().to_ascii_uppercase())
                .collect();
        } else {
            let mut caps = Vec::new();
            c.run("CAPABILITY", None, |_, r| {
                if r.kind == "CAPABILITY" {
                    caps = r
                        .data
                        .iter()
                        .map(|x| x.text().to_ascii_uppercase())
                        .collect();
                }
                Ok(())
            })
            .await?;
            c.caps = caps;
        }
        if mode == Mode::Command {
            c.select("INBOX").await.map_err(|_| Error::Authentication)?;
        } else if c.supports("ENABLE") && c.supports("QRESYNC") {
            c.command("ENABLE QRESYNC").await?;
            c.qresync = true;
        }
        Ok(c)
    }
    pub fn username(&self) -> &str {
        &self.username
    }
    pub fn provider(&self) -> Provider {
        self.provider
    }
    /// Move the authenticated wire to the detached Sent filer, leaving a closed lease.
    pub(crate) fn take_session(&mut self) -> Self {
        let closed = Self {
            wire: None,
            tag: 0,
            provider: self.provider,
            username: String::new(),
            mode: self.mode,
            caps: vec![],
            qresync: false,
            idle_rejected: false,
            selected: FolderInfo::default(),
            events: VecDeque::new(),
        };
        std::mem::replace(self, closed)
    }
    pub fn closed(&self) -> bool {
        self.wire.is_none()
    }
    pub fn abort(&mut self) {
        self.wire = None;
    }
    pub async fn close(&mut self) -> Result<()> {
        if self.closed() {
            return Ok(());
        }
        let result = if self.mode == Mode::Command {
            self.command("LOGOUT").await.map(|_| ())
        } else {
            Ok(())
        };
        // Take it before awaiting: cancellation during the TLS close must also retire it.
        let Some(mut wire) = self.wire.take() else {
            return result;
        };
        let shutdown = rt::timeout(Duration::from_secs(5), wire.io.shutdown()).await;
        result?;
        shutdown??;
        Ok(())
    }
    pub async fn keep_alive(&mut self) -> Result<()> {
        self.command("NOOP").await.map(|_| ())
    }
    pub fn supports(&self, cap: &str) -> bool {
        has(&self.caps, cap)
            || (cap.eq_ignore_ascii_case("CONDSTORE") && has(&self.caps, "QRESYNC"))
            || (has(&self.caps, "IMAP4REV2")
                && matches!(
                    cap.to_ascii_uppercase().as_str(),
                    "UIDPLUS" | "MOVE" | "IDLE" | "ENABLE" | "LIST-STATUS" | "ESEARCH"
                ))
    }
    pub fn cond_store(&self) -> bool {
        self.supports("CONDSTORE")
    }
    pub fn can_idle(&self) -> bool {
        !self.idle_rejected && self.supports("IDLE")
    }
    async fn command(&mut self, cmd: &str) -> Result<Row> {
        self.run(cmd, None, |_, _| Ok(())).await
    }

    // The future owns the connection until it consumes the matching tag. On cancellation,
    // timeout or framing error the socket drops immediately and the client stays closed.
    async fn run(
        &mut self,
        cmd: &str,
        body: Option<&[u8]>,
        mut receive: impl FnMut(&mut Self, Row) -> Result<()>,
    ) -> Result<Row> {
        let name = if cmd.starts_with("UID ") {
            cmd.split(' ').take(2).collect::<Vec<_>>().join(" ")
        } else {
            cmd.split(' ').next().unwrap().into()
        };
        if self.mode == Mode::Sync
            && matches!(
                name.as_str(),
                "SELECT"
                    | "CREATE"
                    | "RENAME"
                    | "DELETE"
                    | "APPEND"
                    | "UID STORE"
                    | "UID COPY"
                    | "UID MOVE"
                    | "UID EXPUNGE"
            )
        {
            return Err(Error::Invalid("read-only monitor".into()));
        }
        let mut wire = self.wire.take().ok_or(Error::Closed)?;
        let tag = self.next_tag();
        let secs = match self.mode {
            Mode::Command => 30,
            Mode::Sync if name == "UID FETCH" && !cmd.contains("BODY.PEEK[HEADER]") => 60,
            Mode::Sync => 20,
        };
        let mut failed = None;
        // A recovery scan streams all flags but retains only the matched UID.
        let mut budget = if cmd.starts_with("UID FETCH 1:* ") {
            512usize << 20
        } else {
            64usize << 20
        };
        let exchange = async {
            let line = format!("{tag} {cmd}\r\n");
            let mut parts = line.split_inclusive("\r\n");
            wire.io.write(parts.next().unwrap().as_bytes()).await?;
            let mut literal = body;
            loop {
                let row = wire.row().await?;
                budget = budget
                    .checked_sub(row.size)
                    .ok_or(Error::Limit("command response"))?;
                if row.tag == tag {
                    if row.kind == "OK" && (parts.next().is_some() || literal.is_some()) {
                        return Err(Error::Protocol("missing continuation"));
                    }
                    return Ok(row);
                }
                if row.tag == "+" {
                    if let Some(part) = parts.next() {
                        wire.io.write(part.as_bytes()).await?;
                    } else if let Some(bytes) = literal.take() {
                        wire.io.write(bytes).await?;
                        wire.io.write(b"\r\n").await?;
                    } else {
                        return Err(Error::Protocol("unexpected continuation"));
                    }
                    continue;
                }
                if row.tag != "*" {
                    return Err(Error::Protocol("unexpected tag"));
                }
                if row.kind == "BYE" && cmd != "LOGOUT" {
                    return Err(Error::Closed);
                }
                self.unsolicited(&row, &name)?;
                // Drain through the tag even if a structurally complete FETCH is unusable.
                if failed.is_none() {
                    failed = receive(self, row).err();
                }
            }
        };
        let started = std::time::Instant::now();
        let reply = rt::timeout(Duration::from_secs(secs), exchange).await;
        if self.mode == Mode::Sync && started.elapsed().as_secs() >= 5 {
            use mote::log::{F, event};
            event(
                "warn",
                "slow IMAP sync command",
                &[
                    ("command", F::S(&name)),
                    ("duration_ms", F::N(started.elapsed().as_millis() as i64)),
                ],
            );
        }
        let row = reply.map_err(|_| Error::Timeout(name, secs))??;
        if !matches!(row.kind.as_str(), "OK" | "NO" | "BAD") {
            return Err(Error::Protocol("invalid command status"));
        }
        self.wire = Some(wire);
        if row.kind != "OK" {
            return Err(Error::Server(row.text));
        }
        if let Some(e) = failed {
            return Err(e);
        }
        Ok(row)
    }
    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("A{}", self.tag)
    }
}
