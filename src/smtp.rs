//! Submission on 587 only. A successful DATA reply is final, even if QUIT or IMAP fails.
use crate::mime::{self, Attachment, BASE64, Message};
use mote::{
    client::{self, Wire},
    rt,
};
use mote_tls::Tls;
use std::{
    cell::{Cell, RefCell},
    fmt,
    future::poll_fn,
    io,
    pin::Pin,
    rc::Rc,
    task::{Poll, Waker},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(30);
const EHLO: &str = "EHLO localhost\r\n";

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Encode(mime::Error),
    Failed(&'static str, io::Error),
    Unknown(&'static str, io::Error),
    SentCopy(String),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(s) => f.write_str(s),
            Self::Encode(e) => write!(f, "encode message: {e}"),
            Self::Failed(step, e) => write!(f, "{step}: {e}"),
            Self::Unknown(step, e) => {
                write!(f, "SMTP delivery status unknown after message {step}: {e}")
            }
            Self::SentCopy(e) => write!(f, "email sent, but saving the Sent copy failed: {e}"),
        }
    }
}
impl std::error::Error for Error {}

#[derive(Default)]
pub struct Outgoing {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
    pub headers: Vec<(String, String)>,
    pub attachments: Vec<Attachment>,
}

impl Outgoing {
    /// Outbox replies use only threading headers; the composer owns their envelope.
    pub fn thread(&mut self, original: &Message) {
        if original.message_id.is_empty() {
            return;
        }
        let mut refs = original.references.clone();
        refs.push(original.message_id.clone());
        for (key, value) in [
            ("In-Reply-To", original.message_id.clone()),
            ("References", refs.join(" ")),
        ] {
            if !self
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(key))
            {
                self.headers.push((key.into(), value));
            }
        }
    }
}

/// The saver owns its IMAP work so dropping the HTTP request cannot cancel an accepted copy.
pub type SaveSent = Box<dyn FnOnce(Vec<u8>) -> Pin<Box<dyn Future<Output = Result<(), String>>>>>;

pub struct Client {
    host: &'static str,
    username: String,
    password: String,
    aliases: Vec<String>,
}

struct Submission {
    sender: String,
    recipients: Vec<String>,
    raw: Vec<u8>,
    stuffed: Option<Vec<u8>>,
}

fn envelope(list: &[String], label: &str) -> Result<Vec<String>, Error> {
    list.iter()
        .map(|value| {
            mime::parse_address(value)
                .map(|a| a.address)
                .map_err(|e| Error::Invalid(format!("invalid {label}recipient: {e}")))
        })
        .collect()
}
fn addresses(values: &[String]) -> String {
    values
        .iter()
        .map(|v| format!("<{v}>"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Client {
    pub fn new(provider: &str, username: String, password: String) -> Result<Self, Error> {
        let host = match provider {
            "icloud" => "smtp.mail.me.com",
            "gmail" => "smtp.gmail.com",
            _ => {
                return Err(Error::Invalid(format!(
                    "unsupported mail provider {provider:?}"
                )));
            }
        };
        if username.contains(['\0', '\r', '\n'])
            || password.contains('\0')
            || username.len() + password.len() > 8192
        {
            return Err(Error::Invalid("invalid SMTP credentials".into()));
        }
        Ok(Self {
            host,
            username,
            password,
            aliases: Vec::new(),
        })
    }

    pub fn set_aliases(&mut self, aliases: Vec<String>) {
        self.aliases = aliases;
    }

    pub fn reply(&self, original: &Message, all: bool, mut mail: Outgoing) -> Outgoing {
        mail.to = vec![original.from.clone()];
        if all {
            let mut cc: Vec<_> = original
                .to
                .iter()
                .chain(&original.cc)
                .filter(|s| {
                    !mime::parse_address(s)
                        .is_ok_and(|a| a.address.eq_ignore_ascii_case(&self.username))
                })
                .cloned()
                .collect();
            cc.append(&mut mail.cc);
            mail.cc = cc;
        }
        mail.subject = if original
            .subject
            .get(..3)
            .is_some_and(|s| s.eq_ignore_ascii_case("re:"))
        {
            original.subject.clone()
        } else {
            format!("Re: {}", original.subject)
        };
        mail.thread(original);
        mail
    }

    async fn prepare(&self, mail: Outgoing) -> Result<Submission, Error> {
        let count = mail.to.len() + mail.cc.len() + mail.bcc.len();
        if mail.subject.contains(['\r', '\n', '\0'])
            || mail.subject.len() > 1000
            || mail.body.len() > 1 << 20
            || !(1..=100).contains(&count)
        {
            return Err(Error::Invalid("invalid message headers or size".into()));
        }
        let from = if mail.from.is_empty() {
            &self.username
        } else {
            &mail.from
        };
        let from = mime::parse_address(from)
            .ok()
            .filter(|a| {
                a.address.eq_ignore_ascii_case(&self.username)
                    || self
                        .aliases
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(&a.address))
            })
            .ok_or_else(|| {
                let provider = if self.host == "smtp.gmail.com" {
                    "Gmail"
                } else {
                    "iCloud"
                };
                Error::Invalid(format!(
                    "from address must match the authenticated {provider} account"
                ))
            })?;
        let host = self.host;
        rt::blocking(move || {
            let mut recipients = envelope(&mail.to, "")?;
            let cc = envelope(&mail.cc, "CC ")?;
            let bcc = envelope(&mail.bcc, "BCC ")?;
            let sender = from.address;
            let display = if from.name.is_empty() {
                format!("<{sender}>")
            } else if from.name.is_ascii() && !from.name.contains("=?") {
                format!(
                    "\"{}\" <{sender}>",
                    from.name.replace('\\', "\\\\").replace('"', "\\\"")
                )
            } else {
                format!("{} <{sender}>", mime::encoded_word(&from.name))
            };
            let id = format!("<{}@{host}>", mime::uuid().map_err(Error::Encode)?);
            let to_line = addresses(&recipients);
            let cc_line = addresses(&cc);
            let mut headers = vec![
                ("From", display.as_str()),
                ("Subject", &mail.subject),
                ("Message-ID", &id),
            ];
            if !recipients.is_empty() {
                headers.push(("To", &to_line));
            }
            if !cc.is_empty() {
                headers.push(("Cc", &cc_line));
            }
            recipients.extend(cc);
            recipients.extend(bcc);
            for (key, value) in &mail.headers {
                if !(key.eq_ignore_ascii_case("In-Reply-To")
                    || key.eq_ignore_ascii_case("References")
                    || (key.eq_ignore_ascii_case("Auto-Submitted") && value == "auto-generated"))
                {
                    return Err(Error::Invalid(format!(
                        "custom header {key:?} is not allowed"
                    )));
                }
                if value.contains(['\r', '\n', '\0']) {
                    return Err(Error::Invalid(format!(
                        "header {key:?} contains a line break"
                    )));
                }
                headers.push((key, value));
            }
            let raw = mime::encode(&headers, &mail.body, mail.html, &mail.attachments)
                .map_err(Error::Encode)?;
            // MIME already uses CRLF. Most messages need no second copy for dot stuffing.
            let stuffed = raw.windows(2).any(|s| s == b"\n.").then(|| {
                let mut wire = Vec::with_capacity(raw.len());
                for line in raw.split_inclusive(|&b| b == b'\n') {
                    if line.starts_with(b".") {
                        wire.push(b'.');
                    }
                    wire.extend_from_slice(line);
                }
                wire
            });
            Ok(Submission {
                sender,
                recipients,
                raw,
                stuffed,
            })
        })
        .await
        .map_err(|e| Error::Failed("encode message", e))?
    }

    pub async fn send(&self, mail: Outgoing, save: Option<SaveSent>) -> Result<(), Error> {
        #[cfg(all(feature = "parity", debug_assertions))]
        if let Some(test) = crate::config::test_mail() {
            return self
                .send_with(
                    mail,
                    save,
                    async |_, _| rt::Io::connect(test.smtp).await,
                    async |io, host| Tls::over_test_ca(io, host, &test.ca).await,
                )
                .await;
        }
        self.send_with(mail, save, client::dial, Tls::over).await
    }

    async fn send_with<W: Wire, S: Wire>(
        &self,
        mail: Outgoing,
        save: Option<SaveSent>,
        dial: impl AsyncFnOnce(&str, u16) -> io::Result<W>,
        tls: impl AsyncFnOnce(W, &str) -> io::Result<S>,
    ) -> Result<(), Error> {
        let message = self.prepare(mail).await?;
        let save =
            if self.host == "smtp.gmail.com" {
                None
            } else {
                Some(save.ok_or_else(|| {
                    Error::Invalid("sent mailbox storage is not configured".into())
                })?)
            };
        let wire = rt::timeout(TIMEOUT, dial(self.host, 587))
            .await
            .and_then(|r| r)
            .map_err(|e| Error::Failed("failed to connect to SMTP server", e))?;
        let phase = Cell::new(Phase::Envelope);
        let result = rt::timeout(TIMEOUT, async {
            let mut plain = wire;
            expect(&mut plain, None, 220)
                .await
                .map_err(|e| Error::Failed("failed to start SMTP session", e))?;
            let greeting = expect(&mut plain, Some(EHLO), 250)
                .await
                .map_err(|e| Error::Failed("SMTP greeting failed", e))?;
            if !advertised(&greeting, "STARTTLS") {
                return Err(Error::Invalid(
                    "SMTP server does not support required STARTTLS".into(),
                ));
            }
            let negotiation = |e| Error::Failed("SMTP TLS negotiation failed", e);
            expect(&mut plain, Some("STARTTLS\r\n"), 220)
                .await
                .map_err(negotiation)?;
            let mut secured = tls(plain, self.host).await.map_err(negotiation)?;
            let caps = expect(&mut secured, Some(EHLO), 250)
                .await
                .map_err(negotiation)?;
            let login = BASE64.encode(format!("\0{}\0{}", self.username, self.password).as_bytes());
            expect(&mut secured, Some(&format!("AUTH PLAIN {login}\r\n")), 235)
                .await
                .map_err(|e| Error::Failed("SMTP authentication failed", e))?;
            let mut sender = format!("MAIL FROM:<{}>", message.sender);
            if advertised(&caps, "8BITMIME") {
                sender.push_str(" BODY=8BITMIME");
            }
            if advertised(&caps, "SMTPUTF8") {
                sender.push_str(" SMTPUTF8");
            }
            sender.push_str("\r\n");
            expect(&mut secured, Some(&sender), 250)
                .await
                .map_err(|e| Error::Failed("SMTP sender rejected", e))?;
            for recipient in &message.recipients {
                expect(
                    &mut secured,
                    Some(&format!("RCPT TO:<{recipient}>\r\n")),
                    250,
                )
                .await
                .map_err(|e| Error::Failed("SMTP recipient rejected", e))?;
            }
            expect(&mut secured, Some("DATA\r\n"), 354)
                .await
                .map_err(|e| Error::Failed("SMTP message submission failed", e))?;
            phase.set(Phase::Write);
            secured
                .write(message.stuffed.as_deref().unwrap_or(&message.raw))
                .await
                .map_err(|e| Error::Unknown("write", e))?;
            phase.set(Phase::Final);
            expect(&mut secured, Some(".\r\n"), 250)
                .await
                .map_err(|e| Error::Unknown("submission", e))?;
            Ok(secured)
        })
        .await;
        let mut secured = match result {
            Ok(done) => done?,
            Err(e) => match phase.get() {
                Phase::Envelope => return Err(Error::Failed("SMTP session timed out", e)),
                Phase::Write => return Err(Error::Unknown("write", e)),
                Phase::Final => return Err(Error::Unknown("submission", e)),
            },
        };
        // Start filing before QUIT can block or the caller can abandon the future.
        let filing = save.map(|save| archive(save, message.raw));
        let _ = rt::timeout(TIMEOUT, expect(&mut secured, Some("QUIT\r\n"), 221)).await;
        if let Some(filing) = filing {
            filing.await?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Envelope,
    Write,
    Final,
}

fn archive(save: SaveSent, raw: Vec<u8>) -> impl Future<Output = Result<(), Error>> {
    let guard = rt::live();
    let result = Rc::new(RefCell::new((None, None::<Waker>)));
    let shared = result.clone();
    rt::spawn(async move {
        let _guard = guard;
        let done = rt::timeout(TIMEOUT, save(raw))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
            .map_err(Error::SentCopy);
        let mut state = shared.borrow_mut();
        state.0 = Some(done);
        if let Some(w) = state.1.take() {
            w.wake();
        }
    });
    poll_fn(move |cx| {
        let mut state = result.borrow_mut();
        if let Some(done) = state.0.take() {
            return Poll::Ready(done);
        }
        state.1 = Some(cx.waker().clone());
        Poll::Pending
    })
}

// There is no pipelining. Reject surplus bytes, including any plaintext after STARTTLS.
async fn expect(wire: &mut impl Wire, line: Option<&str>, code: u16) -> io::Result<String> {
    let line_is_rcpt = line.is_some_and(|s| s.starts_with("RCPT TO:"));
    if let Some(line) = line {
        wire.write(line.as_bytes()).await?;
    }
    let mut response = Vec::new();
    let mut start = 0;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid SMTP reply");
    loop {
        if wire.read(&mut response, 30).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if response.len() > 32 << 10 {
            return Err(invalid());
        }
        while let Some(n) = response[start..].iter().position(|&b| b == b'\n') {
            let end = start + n + 1;
            let line = response[start..end]
                .strip_suffix(b"\r\n")
                .ok_or_else(invalid)?;
            if line.len() < 3 || line.len() > 4096 || !line[..3].iter().all(u8::is_ascii_digit) {
                return Err(invalid());
            }
            let status = std::str::from_utf8(&line[..3])
                .unwrap()
                .parse::<u16>()
                .map_err(|_| invalid())?;
            if status != code && !(code == 250 && matches!(status, 251 | 252) && line_is_rcpt) {
                return Err(io::Error::other(format!("SMTP {status}")));
            }
            match line.get(3) {
                Some(b'-') => start = end,
                Some(b' ') | None if end == response.len() => {
                    return Ok(String::from_utf8_lossy(&response).into_owned());
                }
                _ => return Err(invalid()),
            }
        }
    }
}

fn advertised(ehlo: &str, name: &str) -> bool {
    ehlo.lines()
        .skip(1)
        .filter_map(|line| line.get(4..)?.split_ascii_whitespace().next())
        .any(|s| s.eq_ignore_ascii_case(name))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn client(provider: &str, account: &str) -> Client {
        Client::new(provider, account.into(), "test-only".into()).unwrap()
    }
    fn outgoing() -> Outgoing {
        Outgoing {
            to: vec!["Jane <to@example.test>".into()],
            subject: "Test".into(),
            body: ".\n..dots\nlast".into(),
            ..Default::default()
        }
    }

    #[test]
    fn impersonation_injection_and_limits() {
        rt::run(async {
            let c = client("icloud", "owner@icloud.test");
            for (from, key, value) in [
                ("victim@example.test", "References", "<ok@a>"),
                (
                    "owner@icloud.test",
                    "References",
                    "<a>\r\nBcc: other@example.test",
                ),
                ("owner@icloud.test", "From", "other@example.test"),
                ("owner@icloud.test", "Auto-Submitted", "no"),
                (
                    "owner@icloud.test\nTo: other",
                    "Auto-Submitted",
                    "auto-generated",
                ),
            ] {
                let m = Outgoing {
                    from: from.into(),
                    headers: vec![(key.into(), value.into())],
                    ..outgoing()
                };
                assert!(c.prepare(m).await.is_err());
            }
            for m in [
                Outgoing {
                    subject: "line\nbreak".into(),
                    ..outgoing()
                },
                Outgoing {
                    subject: "x".repeat(1001),
                    ..outgoing()
                },
                Outgoing {
                    to: vec!["to@test".into(); 101],
                    ..outgoing()
                },
                Outgoing {
                    body: "x".repeat((1 << 20) + 1),
                    ..outgoing()
                },
                Outgoing {
                    bcc: vec!["bad@test>\r\nMAIL FROM:<bad@x".into()],
                    ..outgoing()
                },
            ] {
                assert!(c.prepare(m).await.is_err());
            }
            let hidden = c
                .prepare(Outgoing {
                    to: vec![],
                    bcc: vec!["other@example.test".into()],
                    ..outgoing()
                })
                .await
                .unwrap();
            assert_eq!(hidden.recipients, ["other@example.test"]);
            let raw = std::str::from_utf8(&hidden.raw).unwrap();
            assert!(!raw.contains("\r\nTo:") && !raw.contains("other@example.test"));
            assert!(c.send(outgoing(), None).await.is_err());
            rt::stop();
        })
        .unwrap();
    }

    struct Peer {
        secured: bool,
        replies: VecDeque<Vec<u8>>,
        commands: Rc<RefCell<Vec<Vec<u8>>>>,
        fail_write: bool,
    }
    impl Peer {
        fn new() -> Self {
            let replies = [
                "220 test\r\n",
                "250-test\r\n250 STARTTLS\r\n",
                "220 ready\r\n",
                "250-test\r\n250-AUTH PLAIN\r\n250-8BITMIME\r\n250 SMTPUTF8\r\n",
                "235 ok\r\n",
                "250 sender\r\n",
                "251 recipient\r\n",
                "354 data\r\n",
                "250 queued\r\n",
                "221 bye\r\n",
            ];
            Self {
                secured: false,
                replies: replies.into_iter().map(|s| s.as_bytes().to_vec()).collect(),
                commands: Rc::default(),
                fail_write: false,
            }
        }
        async fn upgrade(mut self, host: &str) -> io::Result<Self> {
            assert!(matches!(host, "smtp.mail.me.com" | "smtp.gmail.com"));
            assert_eq!(
                self.commands.borrow().as_slice(),
                [EHLO.as_bytes(), b"STARTTLS\r\n"]
            );
            self.secured = true;
            Ok(self)
        }
    }
    impl Wire for Peer {
        async fn read(&mut self, buf: &mut Vec<u8>, secs: u32) -> io::Result<usize> {
            assert_eq!(secs, 30);
            let Some(mut response) = self.replies.pop_front() else {
                return Ok(0);
            };
            let n = response.len().min(7);
            buf.extend_from_slice(&response[..n]);
            if response.len() > n {
                self.replies.push_front(response.split_off(n));
            }
            Ok(n)
        }
        async fn write(&mut self, b: &[u8]) -> io::Result<()> {
            if !self.secured {
                assert!(b == EHLO.as_bytes() || b == b"STARTTLS\r\n");
            }
            if self.fail_write && b.starts_with(b"From: ") {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.commands.borrow_mut().push(b.to_vec());
            Ok(())
        }
    }
    pub(crate) async fn accept(mail: Outgoing) {
        let c = client("gmail", &mail.from);
        let peer = Peer::new();
        let commands = peer.commands.clone();
        c.send_with(mail, None, async |_, _| Ok(peer), Peer::upgrade)
            .await
            .unwrap();
        assert_eq!(
            commands
                .borrow()
                .iter()
                .filter(|b| b.as_slice() == b"DATA\r\n")
                .count(),
            1
        );
    }
    fn saver(copies: Rc<RefCell<Vec<Vec<u8>>>>) -> SaveSent {
        Box::new(move |raw| {
            Box::pin(async move {
                copies.borrow_mut().push(raw);
                Ok(())
            })
        })
    }
    #[test]
    fn providers_file_exact_bytes_or_skip_sent_and_ignore_quit_failure() {
        rt::run(async {
            for (provider, user, host, save, want) in [
                ("gmail", "person@example.test", "smtp.gmail.com", true, 0),
                ("gmail", "person@example.test", "smtp.gmail.com", false, 0),
                ("icloud", "person@gmail.com", "smtp.mail.me.com", true, 1),
            ] {
                let c = client(provider, user);
                let m = Outgoing {
                    headers: vec![("Auto-Submitted".into(), "auto-generated".into())],
                    bcc: vec!["hidden@example.test".into()],
                    html: true,
                    body: "<p>Test body</p>".into(),
                    ..outgoing()
                };
                let mut peer = Peer::new();
                peer.replies.insert(7, b"250 ok\r\n".to_vec());
                peer.replies.pop_back();
                let commands = peer.commands.clone();
                let copies = Rc::default();
                c.send_with(
                    m,
                    save.then(|| saver(Rc::clone(&copies))),
                    async |h, port| {
                        assert_eq!(h, host);
                        assert_eq!(port, 587);
                        Ok(peer)
                    },
                    Peer::upgrade,
                )
                .await
                .unwrap();
                let cmds = commands.borrow();
                assert_eq!(cmds[2], EHLO.as_bytes());
                assert_eq!(
                    cmds[3],
                    format!(
                        "AUTH PLAIN {}\r\n",
                        BASE64.encode(format!("\0{user}\0test-only").as_bytes())
                    )
                    .as_bytes()
                );
                assert_eq!(
                    cmds[4],
                    format!("MAIL FROM:<{user}> BODY=8BITMIME SMTPUTF8\r\n").as_bytes()
                );
                assert_eq!(cmds[5], b"RCPT TO:<to@example.test>\r\n");
                assert_eq!(cmds[6], b"RCPT TO:<hidden@example.test>\r\n");
                assert_eq!(cmds[7], b"DATA\r\n");
                let raw = &cmds[8];
                let text = std::str::from_utf8(raw).unwrap();
                assert!(text.contains("Auto-Submitted: auto-generated\r\n"));
                assert!(!text.contains("hidden@example.test"));
                let msg = mime::parse(raw).unwrap();
                assert!(msg.message_id.ends_with(&format!("@{host}")));
                assert_eq!(msg.message_id.matches('@').count(), 1);
                assert_eq!(cmds[9], b".\r\n");
                assert_eq!(cmds[10], b"QUIT\r\n");
                assert_eq!(copies.borrow().len(), want);
                if want == 1 {
                    assert_eq!(copies.borrow()[0], *raw);
                }
            }
            rt::stop();
        })
        .unwrap();
    }

    #[test]
    fn reply_all_alias_and_threading() {
        rt::run(async {
            let mut c = client("icloud", "owner@icloud.test");
            c.set_aliases(vec!["news@example.test".into()]);
            let original = Message {
                from: "to@example.test".into(),
                to: vec![
                    "Owner <owner@icloud.test>".into(),
                    "owner@icloud.test.attacker.test".into(),
                ],
                cc: vec!["you@x".into()],
                subject: "Original".into(),
                message_id: "<parent@example.test>".into(),
                references: vec!["<root@example.test>".into()],
                ..Default::default()
            };
            let reply = c.reply(
                &original,
                true,
                Outgoing {
                    from: "News <news@example.test>".into(),
                    cc: vec!["other@example.test".into()],
                    ..outgoing()
                },
            );
            assert_eq!(
                reply.cc,
                [
                    "owner@icloud.test.attacker.test",
                    "you@x",
                    "other@example.test"
                ]
            );
            let prepared = c.prepare(reply).await.unwrap();
            assert_eq!(prepared.sender, "news@example.test");
            let text = std::str::from_utf8(&prepared.raw).unwrap();
            assert!(text.contains("Subject: Re: Original\r\n"));
            assert!(text.contains("In-Reply-To: <parent@example.test>\r\n"));
            assert!(text.contains("References: <root@example.test> <parent@example.test>\r\n"));
            assert!(text.contains("\r\n.\r\n..dots\r\n"));
            assert!(
                std::str::from_utf8(prepared.stuffed.as_ref().unwrap())
                    .unwrap()
                    .contains("\r\n..\r\n...dots\r\n")
            );
            let reply = c.reply(&original, false, outgoing());
            let copies = Rc::default();
            let peer = Peer::new();
            let cmds = peer.commands.clone();
            c.send_with(
                reply,
                Some(saver(Rc::clone(&copies))),
                async |_, _| Ok(peer),
                Peer::upgrade,
            )
            .await
            .unwrap();
            assert_eq!(copies.borrow().len(), 1);
            let sent = String::from_utf8(cmds.borrow()[7].clone()).unwrap();
            assert_eq!(
                sent.replace("\r\n..", "\r\n.").as_bytes(),
                copies.borrow()[0]
            );
            rt::stop();
        })
        .unwrap();
    }

    #[test]
    fn no_downgrade_and_ambiguous_data() {
        rt::run(async {
            let c = client("icloud", "owner@example.test");
            for (index, response, ambiguous) in [
                (1, "250 no TLS\r\n", false),
                (2, "500 denied\r\n", false),
                (4, "535 bad auth\r\n", false),
                (6, "550 rejected\r\n", false),
                (7, "554 denied\r\n", false),
                (8, "", true),
                (8, "550 not accepted\r\n", true),
                (9, "", true),
            ] {
                let mut peer = Peer::new();
                peer.replies[index] = response.as_bytes().to_vec();
                peer.fail_write = index == 9;
                let copies = Rc::default();
                let result = c
                    .send_with(
                        outgoing(),
                        Some(saver(Rc::clone(&copies))),
                        async |_, _| Ok(peer),
                        Peer::upgrade,
                    )
                    .await;
                assert!(result.is_err());
                assert_eq!(
                    matches!(result, Err(Error::Unknown(..))),
                    ambiguous,
                    "{index}"
                );
                assert!(copies.borrow().is_empty());
            }
            let failed: SaveSent = Box::new(|_| Box::pin(async { Err("IMAP unavailable".into()) }));
            let err = c
                .send_with(
                    outgoing(),
                    Some(failed),
                    async |_, _| Ok(Peer::new()),
                    Peer::upgrade,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, Error::SentCopy(_)));
            assert!(err.to_string().contains("IMAP unavailable"));
            rt::stop();
        })
        .unwrap();
    }

    #[test]
    fn dropped_request_does_not_drop_accepted_copy() {
        let saved = Rc::new(Cell::new(false));
        let observed = saved.clone();
        rt::run(async move {
            let save: SaveSent = Box::new(move |raw| {
                Box::pin(async move {
                    saved.set(raw == b"message");
                    Ok(())
                })
            });
            drop(archive(save, b"message".to_vec()));
            rt::stop();
        })
        .unwrap();
        assert!(observed.get());
    }
}
