use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use mote_pg as pg;
use std::{
    net::{SocketAddr, TcpListener},
    rc::Rc,
};

#[test]
fn compose_replaces_lists_instead_of_sending_to_removed_recipients() {
    let body=br#"{"to":["old@example.test"],"to":["new@example.test"],"cc":["old@example.test"],"cc":[],"bcc":["old@example.test"],"bcc":null,"attachments":[{"filename":"old","mimeType":"text/plain","content":"QQ=="}],"attachments":[]}"#;
    for kind in ["send", "draft"] {
        let input::Submission::Direct(m) = input::compose(body, kind).unwrap() else {
            panic!()
        };
        assert_eq!(m.mail.to, ["new@example.test"]);
        assert!(m.mail.cc.is_empty() && m.mail.bcc.is_empty() && m.mail.attachments.is_empty());
    }
}
#[test]
fn compose_accepts_go_field_names() {
    let body=br#"{"To":["me@example.test"],"CC":["cc@example.test"],"BCC":["bcc@example.test"],"Subject":"hi","HTML":true}"#;
    let input::Submission::Direct(m) = input::compose(body, "send").unwrap() else {
        panic!()
    };
    assert_eq!(m.mail.to, ["me@example.test"]);
    assert_eq!(m.mail.cc, ["cc@example.test"]);
    assert_eq!(m.mail.bcc, ["bcc@example.test"]);
    assert!(m.mail.html);
    assert_eq!(m.mail.subject, "hi");
    let input::Submission::Queue(d) = input::compose(body, "outbox").unwrap() else {
        panic!()
    };
    assert_eq!(d.strings("bcc").unwrap(), m.mail.bcc);
    assert_eq!(d.raw("html"), Some("true"));
}
#[test]
fn compose_queued_files_match_go_byte_slices() {
    let body=br#"{"to":["me@example.test"],"attachments":[{"filename":"a","mimeType":"text/plain","content":[65,66,67]}]}"#;
    let input::Submission::Queue(d) = input::compose(body, "outbox").unwrap() else {
        panic!()
    };
    let files = Doc::array(d.raw("attachments").unwrap()).unwrap();
    assert_eq!(files[0].text("content"), "QUJD");
    let input::Submission::Queue(d) = input::compose(br#"{"attachments":[{"filename":"a","mimeType":"text/plain","content":null},{"filename":"b","mimeType":"text/plain","content":[] }]}"#, "outbox").unwrap() else { panic!() };
    let files = Doc::array(d.raw("attachments").unwrap()).unwrap();
    assert_eq!(files[0].raw("content"), Some("null"));
    assert_eq!(files[1].raw("content"), Some("\"\""));
    for bad in [
        br#"{"attachments":[{"content":"???"}]}"#.as_slice(),
        br#"{"attachments":[{"content":[256]}]}"#,
    ] {
        let err = input::compose(bad, "outbox").err().unwrap();
        assert_eq!(err.1, "invalid_json");
    }
}
#[test]
fn browser_subscription_and_strict_input() {
    for (extra, ok) in [
        ("", true),
        (r#","expirationTime":null"#, true),
        (r#","expirationTime":1795000000000"#, true),
        (r#","owner":"other""#, false),
        (r#","expirationTime":"tomorrow""#, false),
    ] {
        let d = format!(
            r#"{{"subscription":{{"endpoint":"https://push.example.test/device","keys":{{"auth":"test","p256dh":"test"}}{extra}}},"name":"Safari","zone":"Europe/Zagreb"}}"#
        );
        assert_eq!(input::document(d.as_bytes(), "push").is_ok(), ok);
    }
    for d in [
        r#"{"op":"read","validity":4294967296}"#,
        r#"{"id":42}"#,
        r#"{"read":"true"}"#,
        r#"{"op":"read"}{}"#,
        r#"{"owner":"other"}"#,
    ] {
        assert!(input::document(d.as_bytes(), "mutate").is_err())
    }
    for s in ["42junk", "+42", "0", "4294967296"] {
        assert!(!input::valid_message("INBOX", s))
    }
    assert!(!input::valid_message("bad\r\nfolder", "42"));
    assert!(input::valid_message("INBOX", "42"));
    assert!(input::compose(br#"{"draftId":"bad"}"#, "draft").is_err());
    assert!(input::compose(br#"{"replyId":"bad"}"#, "send").is_err());
    assert!(
        input::compose(
            br#"{"attachments":[{"filename":"a","content":"???"}]}"#,
            "send"
        )
        .is_err()
    );
    let input::Submission::Direct(m) = input::compose(
        br#"{"to":["a@b.c"],"body":"hi","attachments":[{"filename":"a","content":"AQID"}]}"#,
        "send",
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(m.mail.attachments[0].content, [1, 2, 3]);
}
async fn request(addr: SocketAddr, method: &str, path: &str, headers: &str, status: u16) -> String {
    let sock = rt::Io::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: mail.example.com\r\nConnection: close\r\n{headers}\r\n"
    );
    sock.write(req.as_bytes(), b"").await.unwrap();
    let mut bytes = vec![];
    while sock.read(&mut bytes, 1).await.unwrap() != 0 {
        assert!(bytes.len() < 1 << 20)
    }
    let response = String::from_utf8_lossy(&bytes).into_owned();
    let (head, _) = response.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        head.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap(),
        status,
        "{path}: {head}"
    );
    let lower = head.to_ascii_lowercase();
    for k in [
        "x-content-type-options: nosniff",
        "x-frame-options: deny",
        "referrer-policy: no-referrer",
        "content-security-policy:",
        "cache-control: no-store",
    ] {
        assert_eq!(lower.matches(k).count(), 1, "{head}")
    }
    response
}
#[test]
fn production_routes_and_browser_binding() {
    pg::test::run(async |schema| {
        pg::configure(schema.url().to_owned().leak(), 4);
        store::start(schema.url()).await.unwrap();
        let key = STANDARD.encode([0; 32]);
        let auth = Rc::new(auth::Service::new("https://mail.example.com", &key).unwrap());
        let service = Service::new(auth.clone(), &key).await.unwrap();
        let addr = mote::test::address();
        let listener = TcpListener::bind(addr).unwrap();
        let s = service.clone();
        let handler = Box::leak(Box::new(async move |r: &Req<'_>, c: &mut Ctx| {
            handle(r, c, &s).await
        }));
        rt::spawn(async move {
            upload::serve_on(listener, upload::Limits::default(), take, handler)
                .await
                .unwrap()
        });
        // A declared length over Go's 16 KiB cap needs no upload or 100 Continue.
        for (path, reason) in [
            ("/oauth/register", "invalid_client_metadata"),
            ("/oauth/token", "invalid_request"),
        ] {
            let sock = rt::Io::connect(addr).await.unwrap();
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: mail.example.com\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 16385\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
            );
            sock.write(head.as_bytes(), b"").await.unwrap();
            let mut data = Vec::new();
            while sock.read(&mut data, 1).await.unwrap() != 0 {
                assert!(
                    !data.starts_with(b"HTTP/1.1 100"),
                    "unexpected 100 Continue on {path}"
                );
            }
            let res = String::from_utf8(data).unwrap();
            assert!(res.starts_with("HTTP/1.1 400") && res.contains(reason));
            assert!(res.contains("Access-Control-Allow-Origin: *"));
        }
        #[cfg(all(feature = "count", debug_assertions))]
        {
            let response = request(addr, "GET", "/debug/allocs", "", 200).await;
            let (_, count) = response.split_once("\r\n\r\n").unwrap();
            assert!(count.trim().parse::<u64>().is_ok());
        }
        for (path, status) in [
            ("/", 200),
            ("/healthz", 200),
            ("/healthz/sync", 200),
            ("/api/me", 401),
            ("/api/mail/folders", 401),
            ("/api/mail/outbox", 401),
            ("/api/mail/preferences", 401),
            ("/mcp", 401),
            ("/.well-known/oauth-authorization-server", 200),
        ] {
            let response = request(addr, "GET", path, "", status).await;
            if path == "/mcp" {
                assert!(response.contains(r#"Bearer resource_metadata="https://mail.example.com/.well-known/oauth-protected-resource", scope="mail""#))
            }
        }
        request(
            addr,
            "POST",
            "/mcp",
            "Origin: https://other.example\r\nContent-Length: 0\r\n",
            403,
        )
        .await;
        schema
            .connect()
            .await?
            .batch(include_str!("../auth/fixtures/rows.sql"))
            .await?;
        let owner = "person@olegpustovit.com";
        let boxes = auth.mailboxes(owner).await.unwrap();
        for b in boxes {
            let headers = format!(
                "Cookie: __Host-mail_session=go-session\r\nX-Mail-Owner: {owner}\r\nX-Mail-Account: {}\r\n",
                b.address
            );
            let stale = request(
                addr,
                "GET",
                "/api/mail/preferences",
                &format!("{headers}X-Mail-Mailbox: stale\r\n"),
                409,
            )
            .await;
            assert!(stale.contains("X-Mail-Account-Changed: 1"));
            request(
                addr,
                "GET",
                "/api/mail/preferences",
                &headers.replace(owner, "other@example.test"),
                403,
            )
            .await;
            let headers = format!("{headers}X-Mail-Mailbox: {}\r\n", b.id);
            request(addr, "GET", "/api/mail/preferences", &headers, 200).await;
            request(
                addr,
                "GET",
                "/api/mail/message?folder=INBOX&id=42junk",
                &headers,
                400,
            )
            .await;
            request(addr, "GET", "/api/mail/messages?offset=-1", &headers, 400).await;
            request(
                addr,
                "POST",
                "/api/mail/mutate",
                &format!("{headers}Content-Length: 0\r\n"),
                403,
            )
            .await;
        }
        service.close().await.unwrap();
        Ok(())
    });
}
#[test]
fn only_get_message_prefetch_uses_background_actor() {
    assert_eq!(actor("GET", "/api/mail/message", "1", None), "prefetch:web");
    assert_eq!(actor("GET", "/api/mail/message", "", None), "web");
    assert_eq!(actor("POST", "/api/mail/mutate", "1", None), "web");
    assert_eq!(
        actor("GET", "/api/mail/message", "1", Some("id")),
        format!("prefetch:web:{}", &auth::hash("id")[..12])
    );
}
#[test]
fn oversized_uploads_rejected_before_body_and_without_losing_headers() {
    async fn limit(r: &Req<'_>, c: &mut Ctx) -> Reply {
        let max = match r.path {
            "/mcp" => MAX_MCP,
            "/api/mail/send" => MAX_BODY,
            _ => 1 << 20,
        };
        let res = match collect(c, max).await {
            Err(e) => e,
            Ok(_) => reply(200, ""),
        };
        secure(c, &res, false);
        res
    }
    rt::run(async{
        let addr=mote::test::address();let listener=TcpListener::bind(addr).unwrap();
        rt::spawn(async move{upload::serve_on(listener,upload::Limits::default(),take,&limit).await.unwrap()});
        for (path,size,status) in [("/api/mail/send",MAX_BODY,400),("/api/mail/mutate",1<<20,400),("/mcp",MAX_MCP,413)]{
            let req=format!("POST {path} HTTP/1.1\r\nHost: local\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",size+1);
            let res=mote::client::send(rt::Io::connect(addr).await.unwrap(),req.as_bytes()).await.unwrap();
            assert_eq!(res.status,status);assert_eq!(res.header("Content-Security-Policy"),Some(CSP));assert_eq!(res.header("X-Content-Type-Options"),Some("nosniff"));
        }
        rt::stop();
    }).unwrap()
}
