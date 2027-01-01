use super::*;
use mote_pg as pg;

fn doc(raw: &str) -> Doc {
    Doc::parse(raw).unwrap()
}

#[test]
fn stdio_discovery_and_invalid_calls_never_open_credentials() {
    rt::run(async {
        let line=async |request:&str|{
            let reply=stdio_line(request.as_bytes()).await.unwrap();
            assert!(reply.ends_with(b"\n"));
            let response=doc(std::str::from_utf8(&reply).unwrap());
            doc(response.raw("result").unwrap())
        };
        let init=line(r#"{"id":1,"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#).await;
        assert_eq!(doc(init.raw("serverInfo").unwrap()).text("name"),"Terminal Mail Server");
        assert!(stdio_line(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await.unwrap().is_empty());
        let result=line(r#"{"id":2,"jsonrpc":"2.0","method":"tools/list"}"#).await;
        let list=Doc::array(result.raw("tools").unwrap()).unwrap();assert_eq!(list.len(),15);
        assert_eq!(result.raw("ttlMs"),Some("0"));assert_eq!(result.text("cacheScope"),"public");
        for (item,tool) in list.iter().zip(&TOOLS){
            assert_eq!(item.text("name"),tool.name);
            assert_eq!(item.raw("inputSchema"),Some(tool.input));
            let hints=doc(item.raw("annotations").unwrap());
            assert!(hints.raw("openWorldHint").is_none());
            assert_eq!(hints.raw("readOnlyHint")==Some("true"),matches!(tool.name,"list_mailboxes"|"list_folders"|"count_emails"|"search_emails"|"get_email"|"get_attachment"));
        }
        for (name,args,why) in [
            ("get_email","{}",r#"required: missing properties: ["email_id"]"#),
            ("get_email",r#"{"email_id":5}"#,r#"type: 5 has type "integer", want "string""#),
            ("get_email",r#"{"email_id":""}"#,"minLength"),
            ("list_mailboxes",r#"{"mailbox":"other"}"#,"unexpected additional properties"),
            ("send_email",r#"{"to":[12],"subject":"hi","body":"ok"}"#,"oneOf"),
            ("send_email",r#"{"to":[],"subject":"hi","body":"ok"}"#,"to is required"),
            ("draft_email",r#"{"to":"not-an-email","subject":"hi","body":"ok"}"#,"invalid to email address"),
            ("flag_email",r#"{"email_id":"1","flag":"bad"}"#,"enum: bad"),
            ("flag_email",r#"{"email_id":"1","flag":"important","color":"pink"}"#,"enum: pink"),
            ("get_attachment",r#"{"email_id":"1","filename":"x","save_path":"/tmp/file"}"#,"save_path is unavailable"),
            ("create_folder",r#"{"name":"x","parent":"%"}"#,"invalid parent"),
            ("search_emails",r#"{"since":"bad"}"#,"invalid since format"),
            ("search_emails",r#"{"limit":201}"#,"maximum: 201/1"),
            ("count_emails",r#"{"last_days":1e30}"#,"last_days is too large"),
        ]{
            let req=format!(r#"{{"id":3,"jsonrpc":"2.0","method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#);
            let r=line(&req).await;
            assert_eq!(r.raw("isError"),Some("true"));
            let text=Doc::array(r.raw("content").unwrap()).unwrap()[0].text("text");
            assert!(text.contains(why),"{name}: {text}");
        }
        rt::stop();
    }).unwrap();
}

#[test]
fn only_the_principals_links_can_be_selected() {
    pg::test::run(async |schema| {
        pg::configure(schema.url().to_owned().leak(), 3);
        let mut db = pg::get().await?;
        pg::test::fixture(&mut db, include_str!("../auth/fixtures/schema.sql")).await?;
        db.batch("INSERT INTO accounts (email,icloud_email,secret) VALUES ('owner','primary@example.test','x');
        INSERT INTO linked_mailboxes VALUES ('owner','shared@example.test','gmail','owner-link','x'),('other','shared@example.test','gmail','other-link','x'),('other','private@example.test','gmail','private-link','x');").await?;
        drop(db);
        let auth = auth::Service::new(
            "https://mail.example.test",
            &crate::mime::BASE64.encode(&[0; 32]),
        )
        .unwrap();
        let owner = auth.mailboxes("owner").await.unwrap();
        let other = auth.mailboxes("other").await.unwrap();
        assert_eq!(owner.len(), 2);
        assert!(!list(&owner, "owner").contains("private"));
        assert!(!list(&other, "other").contains("primary"));
        for (boxes, key, want) in [
            (&owner, "", "owner"),
            (&owner, "SHARED@example.test", "owner-link"),
            (&other, "shared@example.test", "other-link"),
            (&other, "", "private-link"),
        ] {
            let mut selected = boxes.clone();
            select(&mut selected, key, false).unwrap();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].scope, want);
        }
        for key in [
            "private@example.test",
            "other-link",
            "private-link",
            "all",
            "*",
        ] {
            assert_eq!(select(&mut owner.clone(), key, false).unwrap_err(), MISSING);
        }
        for key in ["", "ALL", "*"] {
            let mut all = owner.clone();
            select(&mut all, key, true).unwrap();
            assert_eq!(all.len(), 2);
        }
        Ok(())
    });
}

#[test]
fn interrupted_waiter_does_not_cancel_an_inflight_mutation() {
    rt::run(async {
        let started = task::Cancel::new();
        let running = started.clone();
        let completed = task::Cancel::new();
        let done = completed.clone();
        let waiter = task::spawn(finish(async move {
            running.cancel();
            rt::sleep(Duration::from_millis(8)).await;
            done.cancel();
            Ok(String::new())
        }));
        started.cancelled().await;
        waiter.abort();
        assert!(waiter.join().await.is_err());
        completed.cancelled().await;
        assert!(unknown("send email").contains("check the mailbox before retrying"));
        rt::stop();
    })
    .unwrap();
}

#[test]
fn ui_serves_files_only_and_preserves_no_store() {
    rt::run(async {
        let addr = mote::test::address();
        let listener = std::net::TcpListener::bind(addr).unwrap();
        rt::spawn(async move {
            mote::http::serve_on(listener, Default::default(), &async |r: &Req<'_>, c: &mut Ctx| {
                static_file(r, c)
            }).await.unwrap()
        });
        for (path, status, kind) in [
            ("GET /", 200, "text/html; charset=utf-8"),
            ("HEAD /", 200, "text/html; charset=utf-8"),
            ("GET /sw.js", 200, "text/javascript; charset=utf-8"),
            ("GET /manifest.webmanifest", 200, "text/plain; charset=utf-8"),
            ("HEAD /fonts/font-0.ttf", 200, "font/ttf"),
            ("GET /not-a-file", 404, "text/plain; charset=utf-8"),
            ("POST /", 405, ""),
        ] {
            let io = rt::Io::connect(addr).await.unwrap();
            let request = format!("{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
            io.write(request.as_bytes(), b"").await.unwrap();
            let mut data = vec![];
            while io.read(&mut data, 1).await.unwrap() != 0 {
                assert!(data.len() < 100_000);
            }
            let response = String::from_utf8(data).unwrap();
            let (head, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with(&format!("HTTP/1.1 {status}")), "{head}");
            if !kind.is_empty() {
                assert!(head.contains(&format!("content-type: {kind}")), "{head}")
            }
            if status == 200 {
                assert!(head.contains("cache-control: no-store") && head.contains("accept-ranges: bytes"));
            }
            if path.starts_with("HEAD ") { assert!(body.is_empty()) }
            if status == 404 { assert_eq!(body, "404 page not found\n") }
        }
        rt::stop();
    }).unwrap();
}
