use super::*;
use std::{
    cell::{Cell, RefCell},
    future::pending,
    rc::Rc,
};

#[derive(Default)]
struct Peer {
    chunks: VecDeque<Vec<u8>>,
    log: Rc<RefCell<Vec<u8>>>,
    dropped: Rc<Cell<bool>>,
    shutdown: Rc<Cell<usize>>,
    stall: bool,
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.dropped.set(true)
    }
}
impl Wire for Peer {
    async fn read(&mut self, b: &mut Vec<u8>, _: u32) -> io::Result<usize> {
        if let Some(chunk) = self.chunks.pop_front() {
            let n = chunk.len();
            b.extend(chunk);
            Ok(n)
        } else if self.stall {
            pending().await
        } else {
            Ok(0)
        }
    }
    async fn write(&mut self, b: &[u8]) -> io::Result<()> {
        self.log.borrow_mut().extend(b);
        Ok(())
    }
    async fn shutdown(&mut self) -> io::Result<()> {
        self.shutdown.set(self.shutdown.get() + 1);
        assert!(self.chunks.is_empty());
        Ok(())
    }
}
impl Peer {
    fn new(raw: &str) -> Self {
        let mut p = Self::default();
        p.chunks.push_back(raw.as_bytes().into());
        p
    }
}
fn test(f: impl Future<Output = Result<()>> + 'static) {
    let done = Rc::new(Cell::new(false));
    let ok = done.clone();
    rt::run(async move {
        f.await.unwrap();
        ok.set(true);
        rt::stop();
    })
    .unwrap();
    assert!(done.get())
}
fn wire(c: &Client<Peer>) -> String {
    String::from_utf8(c.wire.as_ref().unwrap().io.log.borrow().clone()).unwrap()
}
async fn sync(raw: &str) -> Result<Client<Peer>> {
    Client::login(Peer::new(raw), Provider::ICloud, "u", "p", Mode::Sync).await
}
const SELECT: &str = "* 1 EXISTS\r\n* OK [UIDVALIDITY 42] valid\r\n";
async fn command(raw: &str, caps: &str) -> Result<Client<Peer>> {
    Client::login(
        Peer::new(&format!(
            "* PREAUTH [CAPABILITY IMAP4rev1 {caps}] ready\r\n{SELECT}A1 OK selected\r\n{raw}"
        )),
        Provider::ICloud,
        "u",
        "p",
        Mode::Command,
    )
    .await
}

#[test]
fn split_every_byte_boundary() {
    test(async {
        let input=b"* 1 FETCH (UID 7 FLAGS (\\Seen) BODY[HEADER.FIELDS (X Y)] {6}\r\na\r\n)\0b BODY[TEXT]<0> {2}\r\nok ENVELOPE (\"foo\\\"bar\" NIL))\r\nA1 OK [READ-ONLY] (done {\r\n";
        for i in 1..=input.len() {
            let mut p = Peer::default();
            p.chunks = if i == input.len() {
                input.iter().map(|&b| vec![b]).collect()
            } else {
                VecDeque::from([input[..i].into(), input[i..].into()])
            };
            let mut w = Reader::new(p);
            let row = w.row().await?;
            assert_eq!(
                field(row.fields(), "BODY[HEADER.FIELDS (X Y)]").bytes(),
                b"a\r\n)\0b"
            );
            assert_eq!(field(row.fields(), "BODY[TEXT]<0>").text(), "ok");
            assert_eq!(field(row.fields(), "ENVELOPE").list()[0].text(), "foo\"bar");
            assert!(w.row().await?.code("READ-ONLY"));
        }
        Ok(())
    })
}

#[test]
fn reject_oversize_and_malformed_wire() {
    test(async {
        for input in [
            "* 1 FETCH (BODY[] {20971522}\r\n".into(),
            "* 1 FETCH (BODY[TEXT] {1048577}\r\n".into(),
            "* 1 FETCH (BODY[] {1234567890123456789012}\r\n".into(),
            "* 1 FETCH (BODY[] {5}\r\nabc".into(),
            "* 1 FETCH (BODY[] \"x\r\n".into(),
            "* BAD nope\n".into(),
            format!("* LIST {}\r\n", "(".repeat(33)),
            format!("* LIST {}\r\n", "x".repeat(1 << 20)),
            format!("* LIST {}\r\n", "x ".repeat(65537)),
        ] {
            assert!(Reader::new(Peer::new(&input)).row().await.is_err());
        }
        let mut c = command("B3 OK wrong tag\r\n", "").await?;
        assert!(matches!(c.keep_alive().await, Err(Error::Protocol(_))));
        assert!(c.closed());
        assert!(events::expand(&events::ranges("1:4294967295")?).is_err());
        Ok(())
    })
}

#[test]
fn cancel_during_greeting_login_select_search_append_and_idle() {
    test(async {
        for greeting in [
            "",
            "* OK ready\r\n",
            "* OK ready\r\nA1 OK [CAPABILITY IMAP4rev1] logged in\r\n",
        ] {
            let mut p = Peer::default();
            if !greeting.is_empty() {
                p.chunks.push_back(greeting.as_bytes().into())
            }
            p.stall = true;
            let dropped = p.dropped.clone();
            let result = rt::timeout(
                Duration::from_millis(5),
                Client::login(p, Provider::ICloud, "u", "p", Mode::Command),
            )
            .await;
            assert!(result.is_err() && dropped.get());
        }
        for variant in ["search", "append", "idle"] {
            let mut c = match variant {
                "search" => command(&format!("{SELECT}A2 OK selected\r\n* SEARCH 7"), "").await?,
                "append" => {
                    command(
                        "* LIST (\\Sent) \"/\" Sent\r\nA2 OK list\r\n+ continue\r\n",
                        "",
                    )
                    .await?
                }
                _ => sync(&format!(
                    "* PREAUTH [CAPABILITY IMAP4rev1 IDLE] ready\r\n{SELECT}A1 OK\r\n+ waiting\r\n"
                ))
                .await?,
            };
            let p = &mut c.wire.as_mut().unwrap().io;
            p.stall = true;
            let dropped = p.dropped.clone();
            let cancelled = rt::timeout(Duration::from_millis(5), async {
                match variant {
                    "search" => c
                        .search_page("INBOX", "wait", &EmailFilters::default())
                        .await
                        .map(|_| ()),
                    "append" => c.save_sent(b"raw").await,
                    _ => c
                        .idle_until(Duration::from_secs(30), pending())
                        .await
                        .map(|_| ()),
                }
            })
            .await;
            assert!(cancelled.is_err() && dropped.get() && c.closed());
            assert!(matches!(c.keep_alive().await, Err(Error::Closed)));
        }
        Ok(())
    })
}

#[test]
fn login_capability_provider_and_auth_failure() {
    test(async {
        for (name, host) in [("icloud", "imap.mail.me.com"), ("gmail", "imap.gmail.com")] {
            let provider = name.parse::<Provider>()?;
            assert_eq!(provider.host(), host);
        }
        assert!("somehost".parse::<Provider>().is_err());
        let p = Peer::new(&format!(
            "* OK [CAPABILITY IMAP4rev1] ready\r\nA1 OK welcome\r\n* CAPABILITY IMAP4rev1 MOVE UIDPLUS\r\nA2 OK caps\r\n{SELECT}A3 OK selected\r\n* BYE closing\r\nA4 OK logout\r\n"
        ));
        let mut c = Client::login(p, Provider::Gmail, "me", "pa\"s\\s", Mode::Command).await?;
        assert!(c.supports("move"));
        assert_eq!(c.provider(), Provider::Gmail);
        assert_eq!(c.username, "me");
        assert_eq!(
            wire(&c),
            "A1 LOGIN \"me\" \"pa\\\"s\\\\s\"\r\nA2 CAPABILITY\r\nA3 SELECT \"INBOX\"\r\n"
        );
        c.close().await?;
        assert!(c.closed());
        for mode in [Mode::Sync, Mode::Command] {
            let p = Peer::new("* OK ready\r\nA1 NO credentials echoed synthetic\r\n");
            let err = Client::login(p, Provider::Gmail, "me", "synthetic", mode)
                .await
                .err()
                .unwrap();
            assert!(!err.to_string().contains("synthetic"));
            assert_eq!(
                matches!(err, Error::SyncAuthentication(_)),
                mode == Mode::Sync
            );
        }
        Ok(())
    })
}

#[test]
fn gmail_localized_special_use_status_fallback() {
    test(async {
        let list = "* LIST (\\HasNoChildren) \"/\" INBOX\r\n* LIST () \"/\" Drafts\r\n* LIST (\\Noselect \\Drafts) \"/\" \"[Gmail]\"\r\n* LIST (\\HasChildren \\NonExistent) \"/\" \"[Google]\"\r\n* LIST (\\Drafts) \"/\" \"[Gmail]/Entwuerfe\"\r\n* LIST (\\Sent) \"/\" \"[Gmail]/Gesendet\"\r\n* LIST (\\Trash) \"/\" \"[Gmail]/Papierkorb\"\r\n";
        let mut raw = format!(
            "* PREAUTH [CAPABILITY IMAP4rev1 IDLE X-GM-EXT-1] ready\r\n{list}A1 OK list\r\n"
        );
        for (i, name) in [
            "INBOX",
            "Drafts",
            "[Gmail]/Entwuerfe",
            "[Gmail]/Gesendet",
            "[Gmail]/Papierkorb",
        ]
        .iter()
        .enumerate()
        {
            raw.push_str(&format!("* STATUS \"{name}\" (MESSAGES 0 UNSEEN 0 UIDNEXT 1 UIDVALIDITY 1)\r\nA{} OK status\r\n",i+2))
        }
        let mut c = Client::login(Peer::new(&raw), Provider::Gmail, "u", "p", Mode::Sync).await?;
        let folders = c.folder_statuses().await?;
        assert_eq!(
            folders.iter().map(|f| f.role.as_str()).collect::<Vec<_>>(),
            ["inbox", "", "drafts", "sent", "trash"]
        );
        assert!(folders.iter().all(|f| f.uid_validity == 1));
        assert!(!wire(&c).contains("RETURN"));
        assert_eq!(c.quota().await?, None);
        Ok(())
    })
}

#[test]
fn list_status_utf7_and_quota() {
    test(async {
        let name = "台北&L'été🌧";
        let encoded = folders::mailbox(name)?;
        assert!(encoded.starts_with("\"&U,BTFw-&-L'"));
        let mut c=sync(&format!("* PREAUTH [CAPABILITY IMAP4rev1 QUOTA CONDSTORE SPECIAL-USE LIST-STATUS] ready\r\n* LIST (\\Sent) \"/\" {encoded}\r\n* STATUS {encoded} (MESSAGES 8 UNSEEN 3 UIDNEXT 12 UIDVALIDITY 11 HIGHESTMODSEQ 5000000000)\r\n* LIST (\\NoSelect) NIL parent\r\n* LIST () NIL missing\r\nA1 OK list\r\n* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (MESSAGE 1 4 STORAGE 123 500)\r\nA2 OK quota\r\n")).await?;
        let f = c.folder_statuses().await?;
        assert_eq!(f.len(), 1);
        let f = &f[0];
        assert_eq!(
            (
                &*f.name,
                &*f.role,
                &*f.delimiter,
                f.total,
                f.unread,
                f.uid_next,
                f.uid_validity,
                f.highest_mod_seq
            ),
            (name, "sent", "/", 8, 3, 12, 11, 5000000000)
        );
        assert!(wire(&c).contains(
            "RETURN (SPECIAL-USE STATUS (MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ))"
        ));
        assert_eq!(
            c.quota().await?,
            Some(StorageQuota {
                used: 123 * 1024,
                limit: 500 * 1024
            })
        );
        Ok(())
    })
}

#[test]
fn idle_loopback_done_and_poll() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let addr = mote::test::address();
    let listener = TcpListener::bind(addr).unwrap();
    let server = std::thread::spawn(move || {
        let mut stream = BufReader::new(listener.accept().unwrap().0);
        stream
            .get_mut()
            .write_all(b"* PREAUTH [CAPABILITY IMAP4rev1 IDLE] ready\r\n")
            .unwrap();
        for (request, response) in [
            (
                "A1 EXAMINE \"INBOX\"",
                format!("{SELECT}A1 OK selected\r\n"),
            ),
            ("A2 IDLE", "+ idling\r\n* 2 EX".into()),
            ("DONE", "ISTS\r\nA2 OK done\r\n".into()),
            ("A3 IDLE", "+ idling\r\n".into()),
            ("DONE", "A3 OK done\r\n".into()),
            ("A4 IDLE", "+ waiting\r\n".into()),
            ("DONE", "A4 OK interrupted locally\r\n".into()),
            ("A5 NOOP", "A5 OK alive\r\n".into()),
        ] {
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            assert_eq!(line, format!("{request}\r\n"));
            stream.get_mut().write_all(response.as_bytes()).unwrap();
        }
    });
    test(async move {
        let mut c = Client::login(
            rt::Io::connect(addr).await?,
            Provider::ICloud,
            "u",
            "p",
            Mode::Sync,
        )
        .await?;
        let e = c
            .idle_until(Duration::from_secs(1), pending())
            .await?
            .unwrap();
        assert_eq!(e.kind, EventKind::Mailbox);
        assert_eq!(e.folder, "INBOX");
        assert!(
            c.idle_until(Duration::from_millis(1), pending())
                .await?
                .is_none()
        );
        let woke = Cell::new(false);
        assert!(
            c.idle_until(Duration::from_secs(30), async {
                rt::sleep(Duration::from_millis(5)).await;
                woke.set(true)
            })
            .await?
            .is_none()
        );
        assert!(woke.get());
        c.keep_alive().await?;
        let mut c = sync("* PREAUTH [CAPABILITY IMAP4rev1] ok\r\n").await?;
        assert!(
            c.idle_until(Duration::from_secs(1), async {})
                .await?
                .is_none()
        );
        assert!(wire(&c).is_empty());
        Ok(())
    });
    server.join().unwrap();
}

#[test]
fn overflow_preserves_queued_events_and_wakes_inbox_once() {
    test(async {
        let mut raw = format!("* PREAUTH [CAPABILITY IMAP4rev1] ready\r\n{SELECT}");
        for uid in 1..=64 {
            raw.push_str(&format!("* {uid} FETCH (UID {uid} FLAGS ())\r\n"));
        }
        raw.push_str(&format!("A1 OK done\r\n{SELECT}* VANISHED 7\r\nA2 OK done\r\n{SELECT}* 1 EXPUNGE\r\nA3 OK done\r\n"));
        let mut c = sync(&raw).await?;
        c.select("Archive").await?;
        c.select("Sent").await?;
        c.select("Drafts").await?;
        assert_eq!(c.events.len(), 64);
        let wake = c.idle_until(Duration::ZERO, pending()).await?.unwrap();
        assert_eq!(wake.kind, EventKind::Overflow);
        assert_eq!(wake.folder, "INBOX");
        for uid in 1..=64 {
            let event = c.pop_event().unwrap();
            assert_eq!(event.folder, "Archive", "UID {uid}");
            assert!(event.has_uid(uid));
        }
        assert!(c.pop_event().is_none());
        Ok(())
    })
}

#[test]
fn qresync_vanished_status_select_idle_and_flags() {
    test(async {
        let mut c=sync(&format!("* PREAUTH [CAPABILITY IMAP4rev1 ENABLE QRESYNC IDLE] ready\r\n* ENABLED QRESYNC\r\nA1 OK enabled\r\n{SELECT}* OK [HIGHESTMODSEQ 789] mod\r\n* VANISHED (EARLIER) 5:7\r\nA2 OK examined\r\n* VANISHED 9:8\r\n* STATUS INBOX (UIDVALIDITY 11)\r\nA3 OK status\r\n* 1 FETCH (FLAGS (\\Seen \\Flagged $MailFlagBit2) MODSEQ (789) UID 1)\r\nA4 OK fetch\r\n{SELECT}A5 OK inbox\r\n+ go\r\n* 12 FETCH (UID 133 FLAGS ())\r\n* 2 EXPUNGE\r\nA6 OK done\r\n")).await?;
        assert!(c.cond_store());
        c.select_qresync("Archive", 42, 500).await?;
        let e = c.pop_event().unwrap();
        assert_eq!(e.folder, "Archive");
        assert_eq!(e.kind, EventKind::Vanished);
        assert!(e.earlier && e.has_uid(6) && !e.has_uid(8));
        assert_eq!(c.uid_validity("INBOX").await?, 11);
        let e = c.pop_event().unwrap();
        assert!(!e.earlier);
        assert_eq!(e.numbers().unwrap(), [8, 9]);
        let flags = c.fetch("Archive", &[1], 500, true).await?;
        assert!(!flags[0].unread);
        assert_eq!(flags[0].flag_color, "blue");
        assert_eq!(flags[0].mod_seq, 789);
        let e = c
            .idle_until(Duration::from_secs(30), pending())
            .await?
            .unwrap();
        assert_eq!(e.kind, EventKind::Fetch);
        assert!(e.has_uid(133));
        assert_eq!(c.pop_event().unwrap().kind, EventKind::Expunge);
        let log = wire(&c);
        assert!(log.contains("ENABLE QRESYNC"));
        assert!(log.contains("EXAMINE \"Archive\" (QRESYNC (42 500))"));
        assert!(log.contains("UID FETCH 1 (UID FLAGS MODSEQ) (CHANGEDSINCE 500)"));
        assert!(log.contains("EXAMINE \"INBOX\" (CONDSTORE)"));
        Ok(())
    })
}

const ENV: &str = r#"("Wed, 28 Oct 2026 11:00:00 +0000" "Review" (("Mira" NIL "mira" "example.com")) NIL NIL ((NIL NIL "me" "example.com")) NIL NIL "<parent@example.com>" "<test@example.com>")"#;
const STRUCTURE: &str = r#"(("TEXT" "PLAIN" NIL NIL NIL "7BIT" 12 1)("APPLICATION" "PDF" NIL NIL NIL "BASE64" 44 NIL ("ATTACHMENT" ("FILENAME" "notes.pdf"))) "MIXED")"#;
fn envelope_row(uid: u32) -> String {
    format!("* 1 FETCH (UID {uid} FLAGS () ENVELOPE {ENV} BODYSTRUCTURE {STRUCTURE})\r\n")
}

#[test]
fn sync_metadata_peek_and_icloud_resilient_header() {
    test(async {
        let h = "References: <root@example.com> <parent@example.com>\r\nList-Id: Notes <notes.example.com>\r\nList-Unsubscribe: <https://notes.example.com/unsubscribe>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n";
        let text = "A real message preview, not the subject.\r\n";
        let good = format!(
            "* 1 FETCH (UID 941 FLAGS () ENVELOPE {ENV} INTERNALDATE \"29-Oct-2026 14:42:00 +0000\" RFC822.SIZE 510 BODY[HEADER.FIELDS (REFERENCES LIST-ID)] {{{}}}\r\n{h} BODY[TEXT]<0> {{{}}}\r\n{text})\r\n",
            h.len(),
            text.len()
        );
        let bad = "* 2 FETCH (UID 990 FLAGS () ENVELOPE (NIL))\r\n";
        let header = "Subject: Recovered\r\nFrom: mail@example.com\r\nContent-Type: multipart/mixed; boundary=broken\r\n\r\n";
        let fallback = format!(
            "* 2 FETCH (UID 990 FLAGS (\\Seen) BODY[HEADER] {{{}}}\r\n{header})\r\n",
            header.len()
        );
        let mut c=sync(&format!("* PREAUTH [CAPABILITY IMAP4rev1] ok\r\n{SELECT}A1 OK examined\r\n* SEARCH 990 941\r\nA2 OK search\r\n{good}{bad}A3 OK fetch\r\n{good}A4 OK fetch\r\n{bad}A5 OK fetch\r\n{fallback}A6 OK fetch\r\nA7 NO server unavailable\r\n")).await?;
        let ids = c.uids("INBOX").await?;
        assert_eq!(ids, [941, 990]);
        let (rows, broken) = c.fetch_resilient("INBOX", &ids, 0, false).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(broken, [990].into());
        let m = &rows[0];
        assert_eq!(m.snippet, text.trim());
        assert_eq!(m.list_id, "Notes <notes.example.com>");
        assert_eq!(m.references, ["root@example.com", "parent@example.com"]);
        assert!(m.unread && m.body_plain.is_empty() && m.body_html.is_empty());
        assert_eq!(m.uid_validity, 42);
        assert_eq!(m.size, 510);
        assert_eq!(m.message_id, "test@example.com");
        assert_eq!(m.from, "\"Mira\" <mira@example.com>");
        assert_eq!(rows[1].subject, "Recovered");
        assert!(!rows[1].unread && rows[1].has_attachments);
        assert!(matches!(
            c.fetch_resilient("INBOX", &ids, 0, false).await,
            Err(Error::Server(_))
        ));
        let log = wire(&c);
        assert!(!log.contains("BODYSTRUCTURE"));
        assert!(log.contains("BODY.PEEK[TEXT]<0.512>"));
        assert!(
            log.contains("UID FETCH 990 (UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])")
        );
        assert_eq!(log.matches("UID FETCH").count(), 5);
        Ok(())
    })
}

#[test]
fn batches_and_nomodseq() {
    test(async {
        let mut c=sync(&format!("* PREAUTH [CAPABILITY IMAP4rev1 CONDSTORE] ok\r\n{SELECT}* OK [NOMODSEQ] unsupported\r\nA1 OK selected\r\nA2 OK first\r\nA3 OK second\r\nA4 OK third\r\nA5 OK first\r\nA6 OK second\r\n")).await?;
        let ids = (1..=2501).collect::<Vec<_>>();
        c.fetch_resilient("A", &ids, 500, true).await?;
        c.fetch_resilient("A", &ids[..51], 0, false).await?;
        let log = wire(&c);
        assert!(!log.contains("CHANGEDSINCE") && !log.contains("MODSEQ"));
        for range in ["1:1000", "1001:2000", "2001:2501", "1:50", "51"] {
            assert!(log.contains(&format!("UID FETCH {range} (")))
        }
        Ok(())
    })
}

#[test]
fn full_body_and_attachment_are_bounded_and_do_not_use_envelope() {
    test(async {
        let raw = "From: Sender <sender@example.com>\r\nTo: recipient@example.com\r\nSubject: Path C:\\example\r\nMessage-ID: <test@example.com>\r\n\r\nMessage body";
        let multipart = "Content-Type: multipart/mixed; boundary=mail\r\n\r\n--mail\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=sample.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nAQIDBA==\r\n--mail--\r\n";
        let mut c=command(&format!("{SELECT}A2 OK selected\r\n* 2 FETCH (UID 99 FLAGS ())\r\n* 1 FETCH (UID 7 FLAGS (\\Seen) BODY[]<0> {{{}}}\r\n{raw})\r\nA3 OK fetched\r\n{SELECT}A4 OK\r\n* 2 FETCH (BODY[] {{{}}}\r\n{multipart} UID 8 FLAGS ())\r\nA5 OK\r\n{SELECT}A6 OK\r\n* 1 FETCH (UID 7 FLAGS () BODY[] {{20971522}}\r\n",raw.len(),multipart.len()),"").await?;
        let email = c.get_email("INBOX", "7").await?;
        assert_eq!(email.id, "7");
        assert_eq!(email.uid_validity, 42);
        assert!(!email.unread);
        assert_eq!(email.subject, r"Path C:\example");
        assert_eq!(email.message_id, "test@example.com");
        assert_eq!(email.from, "Sender <sender@example.com>");
        assert_eq!(email.to, ["recipient@example.com"]);
        assert_eq!(email.body_plain, "Message body");
        let file = c.get_attachment("INBOX", "8", "sample.bin").await?;
        assert_eq!(file.content, [1, 2, 3, 4]);
        assert!(wire(&c).contains("UID FETCH 7 (FLAGS UID BODY.PEEK[]<0.20971521>)"));
        assert!(!wire(&c).contains("ENVELOPE"));
        assert!(matches!(
            c.get_email("INBOX", "7").await,
            Err(Error::MessageTooLarge)
        ));
        assert!(c.closed());
        Ok(())
    })
}

#[test]
fn search_operator_validation_and_paging() {
    test(async {
        for q in [
            "after:yesterday",
            "after:2026-02-29",
            "after:2026-00-25",
            "is:unknown",
            "has:banana",
            "bad\0query",
            "\r\nNOOP",
        ] {
            assert!(Query::parse(q).is_err(), "{q}")
        }
        let q = Query::parse("in:sent from:mira is:UNREAD has:attachment after:2026-10-27")?;
        assert!(q.includes_folder("Envoyés", "sent"));
        assert!(!q.includes_folder("INBOX", "inbox"));
        assert!(!Query::default().includes_folder("Junk", "junk"));
        let one = envelope_row(1);
        let two = envelope_row(2);
        let mut c=command(&format!("{SELECT}A2 OK\r\n* SEARCH 1\r\nA3 OK\r\n{one}A4 OK\r\n{SELECT}A5 OK\r\n* SEARCH 1 2\r\nA6 OK\r\n{SELECT}A7 OK\r\n* SEARCH 1 2\r\nA8 OK\r\n{two}A9 OK\r\n{SELECT}A10 OK\r\n* SEARCH 1\r\nA11 OK\r\n{one}A12 OK\r\n{SELECT}A13 OK\r\n"),"").await?;
        let mut f = EmailFilters {
            advanced: true,
            limit: 200,
            ..Default::default()
        };
        let (mut mail,total)=c.search_emails("INBOX",r#"from:mira has:attachment "needle hidden" after:2026-10-27 before:2026-10-29 is:unread"#,&f).await?;
        assert_eq!((total, mail.len()), (1, 1));
        let m = &mut mail[0];
        assert!(q.matches_metadata(m));
        m.unread = false;
        assert!(!q.matches_metadata(m));
        assert_eq!(m.attachments[0].filename, "notes.pdf");
        assert!(m.body_plain.is_empty());
        assert_eq!(
            c.count_emails(
                "INBOX",
                &EmailFilters {
                    unread_only: true,
                    ..f
                }
            )
            .await?,
            2
        );
        f.limit = 1;
        let first = c.search_page("INBOX", "needle", &f).await?;
        assert_eq!(first.next_uid, 2);
        assert_eq!(first.messages[0].id, "2");
        f.before_uid = first.next_uid;
        f.expected_validity = first.uid_validity;
        let second = c.search_page("INBOX", "needle", &f).await?;
        assert_eq!(second.next_uid, 0);
        assert_eq!(second.messages[0].id, "1");
        f.expected_validity += 1;
        assert!(matches!(
            c.search_page("INBOX", "needle", &f).await,
            Err(Error::LocationChanged)
        ));
        let log = wire(&c);
        assert!(log.contains("FROM \"mira\" TEXT \"needle hidden\" UNSEEN"));
        assert!(log.contains("UID SEARCH UID 1:1 TEXT \"needle\""));
        assert!(!log.contains("BODY["));
        Ok(())
    })
}

#[test]
fn unicode_search_and_multi_folder_date_order() {
    test(async {
        let late = envelope_row(2).replace("28 Oct", "30 Oct");
        let early = envelope_row(1);
        let mut c=command(&format!("{SELECT}A2 OK\r\n+ go\r\n* SEARCH 1 2\r\nA3 OK\r\n{early}{late}A4 OK\r\n{SELECT}A5 OK\r\n+ go\r\n* SEARCH 1\r\nA6 OK\r\n{early}A7 OK\r\n"),"").await?;
        let f = EmailFilters {
            limit: 1,
            offset: 1,
            since: Some(0),
            ..Default::default()
        };
        let (rows, total) = c
            .search_folder_page(&["Work".into(), "Home".into()], "é", &f)
            .await?;
        assert_eq!((rows.len(), total), (1, 3));
        assert_eq!(rows[0].folder, "Home");
        assert_eq!(rows[0].id, "1");
        assert!(wire(&c).contains("CHARSET UTF-8 SINCE 01-Jan-1970 TEXT {2}\r\né\r\n"));
        Ok(())
    })
}

#[test]
fn email_json_matches_go_order_nil_escape_and_time() {
    let mut m = Email {
        from: "A <a@b>".into(),
        id: "9".into(),
        subject: "<&\u{2028}".into(),
        date: Some(1475417182),
        date_offset: -25200,
        uid_validity: 42,
        mod_seq: u64::MAX,
        ..Default::default()
    };
    m.inline_images.insert("z".into(), vec![1]);
    m.inline_images.insert("a".into(), vec![2]);
    let mut out = Vec::new();
    m.write_json(&mut out);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        r#"{"id":"9","from":"A \u003ca@b\u003e","to":[],"cc":[],"bcc":[],"subject":"\u003c\u0026\u2028","date":"2016-10-02T07:06:22-07:00","inlineImages":{"a":"Ag==","z":"AQ=="},"unread":false,"uidValidity":42,"modSeq":18446744073709551615}"#
    );
    let mut out = Vec::new();
    Email {
        recipients_null: true,
        ..Default::default()
    }
    .write_json(&mut out);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        r#"{"id":"","from":"","to":null,"cc":null,"bcc":null,"subject":"","date":"0001-01-01T00:00:00Z","unread":false,"uidValidity":0}"#
    );
}

#[test]
fn flags_uids_and_targeted_deletion() {
    test(async {
        for id in ["1", "4294967295"] {
            assert!(parse_uid(id).is_ok())
        }
        for id in [
            "",
            "0",
            "+1",
            "1junk",
            "-1",
            "4294967296",
            "1:*",
            "1\r\nNOOP",
        ] {
            assert!(parse_uid(id).is_err())
        }
        for (i, color) in ["red", "orange", "yellow", "green", "blue", "purple", "gray"]
            .iter()
            .enumerate()
        {
            let mut c = command(&format!("{SELECT}A2 OK\r\nA3 OK\r\nA4 OK\r\n"), "").await?;
            c.flag_email("INBOX", "1", 42, "follow-up", color).await?;
            let log = wire(&c);
            let flags = log
                .split("+FLAGS.SILENT (")
                .nth(1)
                .unwrap()
                .trim_end_matches(")\r\n")
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(flag_color(&flags), *color);
            assert_eq!(flags.len(), 2 + i.count_ones() as usize);
        }
        assert_eq!(flag_color(&["$MailFlagBit2".into()]), "");
        let mut c = command(
            &format!("{SELECT}A2 OK\r\nA3 OK\r\n{SELECT}A4 OK\r\nA5 OK\r\nA6 OK\r\n"),
            "UIDPLUS",
        )
        .await?;
        assert!(
            c.flag_email("INBOX", "2", 42, "follow-up", "teal")
                .await
                .is_err()
        );
        c.mark_read("INBOX", "7", 42, false).await?;
        c.delete_email("INBOX", "7", 42, true).await?;
        assert!(wire(&c).contains("UID STORE 7 -FLAGS.SILENT (\\Seen)"));
        assert!(
            wire(&c).ends_with("A5 UID STORE 7 +FLAGS.SILENT (\\Deleted)\r\nA6 UID EXPUNGE 7\r\n")
        );
        let mut c = command(&format!("{SELECT}A2 OK\r\n"), "").await?;
        assert!(c.delete_email("INBOX", "7", 42, true).await.is_err());
        assert!(!wire(&c).contains("STORE"));
        Ok(())
    })
}

#[test]
fn folder_mutations_and_nonempty_guard() {
    test(async {
        let mut c=command(&format!("A2 OK created\r\nA3 OK renamed\r\n{SELECT}A4 OK\r\n* SEARCH 1 4\r\nA5 OK\r\n{SELECT}A6 OK\r\n* SEARCH 1 4\r\nA7 OK\r\nA8 OK deleted\r\n"),"").await?;
        c.create_folder("Child", "Parent").await?;
        c.rename_folder("Parent/Child", "New").await?;
        assert!(c.rename_folder("inbox", "New").await.is_err());
        assert!(c.rename_folder("New", "X\r\nNOOP").await.is_err());
        assert!(matches!(
            c.delete_folder("New", false).await,
            Err(Error::FolderNotEmpty { count: 2, .. })
        ));
        assert!(!wire(&c).contains("DELETE"));
        assert_eq!(c.delete_folder("New", true).await?, (false, 2));
        assert!(
            wire(&c)
                .contains("A2 CREATE \"Parent/Child\"\r\nA3 RENAME \"Parent/Child\" \"New\"\r\n")
        );
        assert!(wire(&c).ends_with("DELETE \"New\"\r\n"));
        Ok(())
    })
}

#[test]
fn sent_special_use_seen_and_exact_octets() {
    test(async {
        let list = "* LIST () \"/\" Sent\r\n* LIST () \"/\" \"Sent Messages\"\r\n";
        let raw = b"From: owner@icloud.com\r\nSubject: Sent\r\n\r\nExact body\r\n";
        let mut c=command(&format!("{list}* LIST (\\Sent) \"/\" Gesendet\r\nA2 OK list\r\n+ go\r\nA3 OK appended\r\n{list}A4 OK list\r\n+ go\r\nA5 OK appended\r\n* LIST (\\Sent \\NoSelect) \"/\" Sent\r\nA6 OK list\r\n"),"").await?;
        c.save_sent(raw).await?;
        c.save_sent(raw).await?;
        assert_eq!(
            c.save_sent(raw).await.unwrap_err().to_string(),
            "sent mailbox not found"
        );
        for folder in ["Gesendet", "Sent Messages"] {
            assert!(wire(&c).contains(&format!(
                "APPEND \"{folder}\" (\\Seen) {{{}}}\r\n{}\r\n",
                raw.len(),
                String::from_utf8_lossy(raw)
            )))
        }
        Ok(())
    })
}

#[test]
fn gmail_draft_injection_reply_and_partial_success() {
    test(async {
        let raw = "Subject: Original\r\nMessage-ID: <a@example.com>\r\nIn-Reply-To: <parent@example.com>\r\n\r\nBody";
        let mut c=command(&format!("* LIST () \"/\" Drafts\r\n* LIST (\\Noselect \\Drafts) NIL parent\r\n* LIST (\\Drafts) \"/\" \"[Gmail]/Entwuerfe\"\r\nA2 OK list\r\n{SELECT}A3 OK\r\n{SELECT}A4 OK\r\n* 1 FETCH (UID 1 FLAGS () BODY[] {{{}}}\r\n{raw})\r\nA5 OK\r\n+ go\r\nA6 OK\r\n{SELECT}A7 OK\r\n* SEARCH 18\r\nA8 OK\r\nA9 NO busy\r\n",raw.len()),"UIDPLUS").await?;
        c.provider = Provider::Gmail;
        let from = "Me <me@example.com>";
        for (subject, to, bcc) in [
            (
                "subject\r\nBcc: victim@example.com",
                "u@example.com",
                "u@example.com",
            ),
            ("subject", "ok@example.com\r\nX: bad", "u@example.com"),
            ("subject", "ok@example.com", "bad address"),
        ] {
            assert!(
                c.save_draft(
                    from,
                    &[to.into()],
                    subject,
                    "body",
                    DraftOptions {
                        bcc: vec![bcc.into()],
                        ..Default::default()
                    }
                )
                .await
                .is_err()
            );
        }
        assert!(!wire(&c).contains("LIST"));
        let result = c
            .save_draft(
                from,
                &["you@example.com".into()],
                "Привіт",
                "body",
                DraftOptions {
                    replace_id: "12".into(),
                    replace_validity: 42,
                    reply_to_id: "1".into(),
                    reply_validity: 42,
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(result,Err(Error::DraftSaved{ref id,..}) if id=="18"));
        let log = wire(&c);
        assert!(log.contains("APPEND \"[Gmail]/Entwuerfe\" (\\Draft)"));
        assert!(log.contains("Subject: Re: Original\r\n"));
        assert!(log.contains("References: parent@example.com a@example.com\r\n"));
        let id = log
            .split("Message-ID: ")
            .nth(1)
            .unwrap()
            .lines()
            .next()
            .unwrap();
        assert!(id.ends_with("@imap.gmail.com>"));
        assert!(log.contains(&format!("UID SEARCH HEADER Message-ID \"{id}\"")));
        assert!(log.ends_with("UID STORE 12 +FLAGS.SILENT (\\Deleted)\r\n"));
        Ok(())
    })
}

const MARK: &str = "$TerminalMail_Unique_Test";
const DEST: &str = "* 3 EXISTS\r\n* OK [UIDVALIDITY 72] valid\r\n";
const EMPTY: &str = "* 0 EXISTS\r\n* OK [UIDVALIDITY 72] valid\r\n";
const MATCH: &str = "* 3 FETCH (UID 3 FLAGS (\\Seen $TerminalMail_Unique_Test))\r\n";
fn source() -> Location {
    Location {
        folder: "INBOX".into(),
        id: "1".into(),
        validity: 42,
    }
}
// Assemble numbered replies to a script of commands following the initial SELECT.
fn script(responses: &[&str]) -> String {
    let mut s = String::new();
    for (i, r) in responses.iter().enumerate() {
        let (data, status) = r.split_once('|').unwrap_or((r, "OK"));
        s.push_str(&format!("{data}A{} {status}\r\n", i + 2));
    }
    s
}
#[test]
fn move_and_copy_retry_after_lost_replies() {
    test(async {
        let marked = "* 1 FETCH (UID 1 FLAGS (\\Seen $terminalmail_unique_test))\r\n";
        let exists = "* SEARCH 1\r\n";
        for mode in [
            "MOVE",
            "UIDPLUS",
            "copy-response",
            "copy-disconnect",
            "expunge-before",
            "expunge-response",
        ] {
            let mut rows = vec![EMPTY, SELECT, exists, "", marked];
            let failure = mode.contains('-');
            if mode == "copy-response" {
                rows.push("|NO lost response");
            } else if mode != "copy-disconnect" {
                rows.extend(["", DEST, MATCH]);
                if mode != "MOVE" {
                    rows.extend([
                        SELECT,
                        exists,
                        "",
                        if failure { "|NO interrupted" } else { "" },
                    ]);
                }
            }
            let mut c = command(
                &script(&rows),
                if mode == "MOVE" {
                    "MOVE UIDPLUS"
                } else {
                    "UIDPLUS"
                },
            )
            .await?;
            let log = c.wire.as_ref().unwrap().io.log.clone();
            let result = c.relocate(&source(), "Archive", MARK).await;
            assert_eq!(result.is_err(), failure, "{mode} {result:?}");
            assert_eq!(c.closed(), mode == "copy-disconnect");
            let sent = String::from_utf8(log.borrow().clone()).unwrap();
            assert!(!sent.contains("SEARCH KEYWORD"));
            assert!(sent.contains("UID STORE 1 +FLAGS.SILENT ($terminalmail_unique_test)"));
            if mode == "MOVE" {
                assert!(sent.contains("UID MOVE 1 \"Archive\""));
                assert!(!sent.contains("EXPUNGE"))
            } else {
                assert_eq!(sent.matches("UID COPY 1").count(), 1)
            }
            let still_exists =
                matches!(mode, "copy-response" | "copy-disconnect" | "expunge-before");
            let mut retry = vec![
                DEST,
                MATCH,
                SELECT,
                if still_exists { exists } else { "* SEARCH\r\n" },
            ];
            if still_exists {
                retry.extend(["", ""])
            }
            retry.extend([DEST, ""]);
            let mut c = command(&script(&retry), "UIDPLUS").await?;
            let dest = c.relocate(&source(), "Archive", MARK).await?;
            assert_eq!(
                dest,
                Location {
                    folder: "Archive".into(),
                    id: "3".into(),
                    validity: 72
                }
            );
            if let Ok(first) = result {
                assert_eq!(first, dest)
            }
            c.clear_move_marker(&dest, MARK).await?;
            let log = wire(&c);
            assert!(!log.contains("UID COPY") && !log.contains("UID MOVE"));
            assert_eq!(log.contains("UID EXPUNGE 1"), still_exists);
            assert!(log.ends_with("UID STORE 3 -FLAGS.SILENT ($terminalmail_unique_test)\r\n"));
        }
        Ok(())
    })
}

// The server renumbers INBOX (UIDVALIDITY 42 -> 43) after Mail stored UID 1 or 7 with 42.
const RENUMBERED: &str = "* 1 EXISTS\r\n* OK [UIDVALIDITY 43] valid\r\n";
const ANNOUNCE: &str = "* OK [UIDVALIDITY 43] renumbered\r\n";
fn untouched(c: &Client<Peer>) {
    let log = wire(c);
    for verb in [
        "UID STORE",
        "UID COPY",
        "UID MOVE",
        "UID EXPUNGE",
        "EXPUNGE",
    ] {
        assert!(!log.contains(verb), "{verb} sent: {log}");
    }
}
#[test]
fn renumbered_before_each_write_changes_nothing() {
    test(async {
        let all = "UIDPLUS MOVE";
        let mut c = command(&script(&[RENUMBERED]), all).await?;
        assert!(matches!(
            c.mark_read("INBOX", "7", 42, true).await,
            Err(Error::LocationChanged)
        ));
        untouched(&c);
        let mut c = command(&script(&[RENUMBERED]), all).await?;
        let r = c.flag_email("INBOX", "7", 42, "follow-up", "red").await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        untouched(&c);
        let mut c = command(&script(&[RENUMBERED]), all).await?;
        let r = c.delete_email("INBOX", "7", 42, true).await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        untouched(&c);
        for caps in ["MOVE UIDPLUS", "UIDPLUS"] {
            let mut c = command(&script(&[EMPTY, RENUMBERED]), caps).await?;
            let r = c.move_email("INBOX", "Archive", "1", 42).await;
            assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
            untouched(&c);
        }
        // A validity Mail never stored is never guessed.
        let mut c = command(&script(&[SELECT]), all).await?;
        assert!(c.mark_read("INBOX", "7", 0, true).await.is_err());
        untouched(&c);
        Ok(())
    })
}
#[test]
fn renumbering_announced_while_selected_stops_the_next_command() {
    test(async {
        // Between the checked SELECT and the relocation marker.
        let searched = format!("{ANNOUNCE}* SEARCH 1\r\n");
        let mut c = command(&script(&[EMPTY, SELECT, &searched]), "UIDPLUS MOVE").await?;
        let r = c.relocate(&source(), "Archive", MARK).await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        untouched(&c);
        // Between \Deleted and UID EXPUNGE: the expunge is never sent.
        let mut c = command(&script(&[SELECT, ANNOUNCE]), "UIDPLUS").await?;
        let r = c.delete_email("INBOX", "7", 42, true).await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        assert!(!wire(&c).contains("EXPUNGE"));
        // Between clearing the old flag colour and setting the new one.
        let mut c = command(&script(&[SELECT, ANNOUNCE]), "UIDPLUS").await?;
        let r = c.flag_email("INBOX", "7", 42, "follow-up", "red").await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        assert_eq!(wire(&c).matches("UID STORE").count(), 1);
        Ok(())
    })
}
#[test]
fn renumbered_during_reconnect_stops_resumed_relocation() {
    test(async {
        // The COPY reply is lost with the connection; the folder is renumbered meanwhile.
        let marked = "* 1 FETCH (UID 1 FLAGS (\\Seen $terminalmail_unique_test))\r\n";
        let mut c = command(
            &script(&[EMPTY, SELECT, "* SEARCH 1\r\n", "", marked]),
            "UIDPLUS",
        )
        .await?;
        assert!(c.relocate(&source(), "Archive", MARK).await.is_err());
        assert!(c.closed());
        let mut c = command(&script(&[EMPTY, RENUMBERED]), "UIDPLUS").await?;
        let r = c.relocate(&source(), "Archive", MARK).await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        untouched(&c);
        // A resumed unsnooze marks the moved copy unread only in its own generation.
        let mut c = command(&script(&[RENUMBERED]), "UIDPLUS").await?;
        let r = c.mark_read("INBOX", "1", 42, false).await;
        assert!(matches!(r, Err(Error::LocationChanged)), "{r:?}");
        untouched(&c);
        Ok(())
    })
}

#[test]
fn keywordless_junk_and_copyuid_proof_before_expunge() {
    test(async {
        let no_keywords = format!("{SELECT}* OK [PERMANENTFLAGS (\\Seen \\Flagged)] none\r\n");
        let exists = "* SEARCH 1\r\n";
        let mut from = source();
        from.folder = "Junk".into();
        for dropped in [false, true] {
            let mut rows = vec![EMPTY, if dropped { SELECT } else { &no_keywords }, exists];
            if dropped {
                rows.extend(["", "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n"])
            }
            rows.extend([
                "|OK [COPYUID 72 1 3] copied",
                DEST,
                "",
                SELECT,
                exists,
                "",
                "",
            ]);
            let mut c = command(&script(&rows), "UIDPLUS MOVE").await?;
            let dest = c.relocate(&from, "Trash", MARK).await?;
            assert_eq!(dest.id, "3");
            assert_eq!(dest.validity, 72);
            let log = wire(&c);
            assert!(!log.contains("UID MOVE"));
            assert!(log.contains("UID COPY 1 \"Trash\""));
            assert!(
                log.find("UID STORE 3 +FLAGS.SILENT").unwrap() < log.find("UID EXPUNGE 1").unwrap()
            );
        }
        for reply in [
            "|OK copied",
            "|OK [COPYUID 72 4 3] mismatch",
            "|OK [COPYUID 99 1 3] changed",
            "|OK [COPYUID 72 1 0] invalid",
        ] {
            let mut c = command(
                &script(&[EMPTY, &no_keywords, exists, reply, DEST]),
                "UIDPLUS",
            )
            .await?;
            assert!(c.relocate(&from, "Trash", MARK).await.is_err());
            assert!(!wire(&c).contains("\\Deleted"));
        }
        let mut c = command(&script(&[EMPTY, &no_keywords]), "MOVE").await?;
        assert!(matches!(
            c.relocate(&from, "Trash", MARK).await,
            Err(Error::MarkerUnsupported)
        ));
        assert!(!wire(&c).contains("STORE"));
        Ok(())
    })
}

#[test]
fn stale_ambiguous_same_and_unsupported_moves() {
    test(async {
        let mut c = command(&script(&[EMPTY, SELECT]), "").await?;
        assert!(matches!(
            c.relocate(&source(), "Archive", MARK).await,
            Err(Error::MarkerUnsupported)
        ));
        assert!(!wire(&c).contains("COPY") && !wire(&c).contains("STORE"));
        let mut stale = source();
        stale.validity += 1;
        let mut c = command(&script(&[EMPTY, SELECT]), "UIDPLUS").await?;
        assert!(matches!(
            c.relocate(&stale, "Archive", MARK).await,
            Err(Error::LocationChanged)
        ));
        let duplicate = format!("{MATCH}{}", MATCH.replace("UID 3", "UID 5"));
        let mut c = command(&script(&[DEST, &duplicate]), "UIDPLUS").await?;
        assert!(matches!(
            c.relocate(&source(), "Archive", MARK).await,
            Err(Error::LocationChanged)
        ));
        let marked = MATCH.replace("UID 3", "UID 1");
        let mut c = command(
            &script(&[
                SELECT,
                "",
                SELECT,
                "* SEARCH 1\r\n",
                "",
                &marked,
                SELECT,
                &marked,
            ]),
            "UIDPLUS",
        )
        .await?;
        for _ in 0..2 {
            assert_eq!(c.relocate(&source(), "INBOX", MARK).await?, source())
        }
        for key in ["bad", "$TerminalMail_fail)", "$TerminalMail_\r\nNOOP"] {
            assert!(c.clear_move_marker(&source(), key).await.is_err())
        }
        assert!(!wire(&c).contains("EXPUNGE"));
        Ok(())
    })
}

#[test]
fn rev2_rejected_idle_unsolicited_fetch_and_esearch() {
    test(async {
        let mut c=sync(&format!("* PREAUTH [CAPABILITY IMAP4rev2] ok\r\n{SELECT}A1 OK\r\nA2 BAD unavailable\r\n* ESEARCH (TAG \"A3\") UID ALL 8:6,2,7:9\r\nA3 OK\r\n* 9 FETCH (UID 200 FLAGS ())\r\n* 1 FETCH (UID 2 FLAGS (\\seen $forwarded custom))\r\nA4 OK\r\n")).await?;
        assert!(c.can_idle());
        assert!(
            c.idle_until(Duration::from_secs(30), async {})
                .await?
                .is_none()
        );
        assert!(!c.can_idle());
        assert_eq!(c.uids("INBOX").await?, [2, 6, 7, 8, 9]);
        let result = c.fetch("INBOX", &[2], 0, true).await?;
        assert_eq!(result[0].flags, [r"\Seen", "$Forwarded", "custom"]);
        assert!(c.pop_event().unwrap().has_uid(200));
        assert!(c.mark_read("INBOX", "1", 42, true).await.is_err());
        assert!(!wire(&c).contains("STORE"));
        Ok(())
    })
}

#[test]
fn inbox_case_alias_never_expunges_on_retry() {
    test(async {
        let matched = MATCH.replace("UID 3", "UID 1");
        let mut c = command(&script(&[SELECT, &matched]), "UIDPLUS").await?;
        assert_eq!(c.relocate(&source(), "inbox", MARK).await?, source());
        assert!(!wire(&c).contains("EXPUNGE"));
        Ok(())
    })
}

#[test]
#[ignore = "real 20-second DONE deadline; T_SLOW=1 mote t stalled_done"]
fn stalled_done_drops_wire_at_command_deadline() {
    test(async {
        let mut c = sync(&format!(
            "* PREAUTH [CAPABILITY IMAP4rev1 IDLE] ready\r\n{SELECT}A1 OK\r\n+ idling\r\n"
        ))
        .await?;
        let p = &mut c.wire.as_mut().unwrap().io;
        p.stall = true;
        let dropped = p.dropped.clone();
        let log = p.log.clone();
        let result = c.idle_until(Duration::from_secs(30), async {}).await;
        assert!(matches!(result,Err(Error::Timeout(name,20)) if name=="IDLE"));
        assert!(log.borrow().ends_with(b"A2 IDLE\r\nDONE\r\n"));
        assert!(dropped.get() && c.closed());
        assert!(matches!(c.keep_alive().await, Err(Error::Closed)));
        Ok(())
    })
}

#[test]
fn orderly_close_notifies_wire_once_but_abort_does_not() {
    test(async {
        for mode in [Mode::Command, Mode::Sync] {
            let mut c = if mode == Mode::Command {
                command("* BYE closing\r\nA2 OK logged out\r\n", "").await?
            } else {
                sync("* PREAUTH [CAPABILITY IMAP4rev1] ready\r\n").await?
            };
            let p = &c.wire.as_ref().unwrap().io;
            let shutdown = p.shutdown.clone();
            let dropped = p.dropped.clone();
            let log = p.log.clone();
            c.close().await?;
            c.close().await?;
            assert!(c.closed() && dropped.get());
            assert_eq!(shutdown.get(), 1);
            assert_eq!(
                log.borrow().ends_with(b"A2 LOGOUT\r\n"),
                mode == Mode::Command
            );
        }
        let mut c = command("", "").await?;
        let shutdown = c.wire.as_ref().unwrap().io.shutdown.clone();
        c.wire = None;
        c.close().await?;
        assert_eq!(shutdown.get(), 0);
        Ok(())
    })
}
