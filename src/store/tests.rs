use super::*;
use mote::rt;
use std::{cell::RefCell, rc::Rc, time::Duration};

fn run(
    test: impl AsyncFnOnce(&pg::test::Schema, &mut Pg) -> Result<()> + std::marker::Send + 'static,
) {
    pg::test::run(async move |schema| {
        let mut db = schema.connect().await?;
        pg::migrate(&mut db, crate::db::MIGRATIONS).await?;
        test(schema, &mut db).await.unwrap();
        Ok(())
    });
}
fn email(uid: &str) -> Doc {
    let mut d=Doc::parse(r#"{"id":"42","from":"Test <test@example.com>","to":["x@test.net"],"cc":null,"bcc":null,"subject":"Re: <Review>&","date":"1970-01-01T00:00:00Z","unread":false,"uidValidity":7,"attachments":[{"size":25,"filename":"A"}],"messageId":"id","folder":"INBOX","flags":["B","A"]}"#).unwrap();
    d.set("id", uid);
    d
}
fn message(uid: &str) -> Change {
    let mut d = email(uid);
    let key = message_key("o", "a", "INBOX", 7, uid);
    d.set("key", &key);
    d.set("_owner", "o");
    d.set("_account", "a");
    Change::put("msg", key, d)
}
fn folder() -> Change {
    Change::put("folder","inbox",Doc::parse(r#"{"name":"INBOX","uidValidity":7,"uidNext":502,"_owner":"o","_account":"a","_beforeUid":0,"_fullFlagSync":"0001-01-01T00:00:00Z"}"#).unwrap())
}
fn rule(id: &str) -> Doc {
    let mut job=Doc::parse(r#"{"_owner":"o","_account":"a","_sourceKey":"key","source":{"folder":"INBOX","id":"1","validity":7},"subject":"passed","actions":[{"action":"read","key":"one","rule_id":"x","condition_hash":"ch"}],"step":0,"state":"pending","created":"2026-01-01T00:00:00Z","_nextAttempt":"2026-01-01T00:00:00Z","_attempts":0,"_expires":null}"#).unwrap();
    job.set("id", id);
    job
}

#[test]
fn go_identity_and_fingerprint() {
    assert_eq!(
        message_key("a\n<&>", "b", "INBOX", 7, "42"),
        "hOzvD8PZE5ZqTaSWmQpIsWiX7PJo_Ju2Z5OzkNxKgyE"
    );
    assert_eq!(
        fingerprint(&email("42")).unwrap(),
        "U6aQeUn47o8xiFISwHamRiMarsHuZh46KUQnGcPEU3s"
    );
}

#[test]
fn cached_activity_survives_go_rollback() {
    run(async |_, db| {
        // Metadata and both fingerprints from Go, before and after MCP mark_read.
        let mut d = Doc::parse(
            r#"{"cc":[],"id":"2","to":["first@example.test"],"bcc":[],"date":"2024-01-02T12:02:00Z","from":"\"Alex\" <alex@example.test>","size":209,"folder":"INBOX","unread":true,"snippet":"Hello Notice","subject":"Notice","threadId":"BqFxQM7RBOdlDcwd1DrSKp5Ut7w8nIP9BVTMsl028WM","messageId":"first-2@example.test","uidValidity":42}"#,
        )?;
        let key = message_key("o", "a", "INBOX", 42, "2");
        d.set("key", &key);
        d.set("_owner", "o");
        d.set("_account", "a");
        let mut writer = write("o").await;
        writer
            .commit(
                db,
                "a",
                "imap",
                "",
                &mut [Change::put("msg", &key, d.clone())],
            )
            .await?;
        cache_body(db, &key, "o", "a", "Hello Notice\r\n", "", "null").await?;
        sql::cached(db, "o", "a", &key, |r| {
            assert_eq!(
                r.metadata().unwrap().text("_fingerprint"),
                "CwyfjCA2NRZ5RSWVywVKwGJ1NXoRGScTJqEJOSaSj1c"
            );
        })
        .await?;
        d.set_raw("unread", "false")?;
        d.set_strings("flags", &[r"\Seen".into()]);
        d.set("_fingerprint", &fingerprint(&d)?);
        let seq = writer
            .commit(db, "a", "mcp:x", "", &mut [Change::put("msg", &key, d)])
            .await?;
        assert_eq!(
            sql::cached(db, "o", "a", &key, |r| {
                let row = r.metadata().unwrap();
                assert_eq!(
                    row.text("_fingerprint"),
                    "y0wUzYkqeTkTYi1s1R3AuHXYLHuLO4BaHQGxQA093E8"
                );
                assert_eq!(row.raw("syncId"), Some(seq.to_string().as_str()));
            })
            .await?,
            1
        );
        assert_eq!(
            sql::changes(db, "o", "a", 0, |r| assert!(
                !r.data.0.contains("bodyPlain")
            ))
            .await?,
            2
        );
        Ok(())
    });
}

#[test]
fn journal_recovery_and_threading() {
    run(async |schema, db| {
        let mut mail = vec![];
        for (uid, mid, refs) in [
            ("3", "child", vec!["<parent>".into()]),
            ("2", "parent", vec!["root".into()]),
            ("1", "root", vec![]),
            ("4", "cycle", vec!["child".into(), "cycle".into()]),
        ] {
            let mut d = email(uid);
            d.set("messageId", mid);
            d.set_strings("references", &refs);
            d.set("bodyPlain", "not stored");
            mail.push(d);
        }
        assert!(prepare_batch(db, "o", "a", &mut mail).await?.is_empty());
        let thread = mail[0].text("threadId");
        assert!(
            mail.iter()
                .all(|m| m.text("threadId") == thread && m.raw("bodyPlain").is_none())
        );
        let mut changes: Vec<_> = mail
            .into_iter()
            .map(|d| Change::put("msg", d.text("key"), d))
            .collect();
        write("o")
            .await
            .commit(db, "a", "mcp:client", "tx", &mut changes)
            .await?;
        assert_eq!(sql::thread(db, "o", "a", &thread, |_| {}).await?, 4);
        assert_eq!(sql::changes(db, "other", "a", 0, |_| panic!()).await?, 0);
        cache_body(
            db,
            &message_key("o", "a", "INBOX", 7, "1"),
            "o",
            "a",
            "private",
            "html",
            "{}",
        )
        .await?;
        assert_eq!(
            sql::merged_threads(db, "o", "a", &[&thread], |r| {
                assert!(!r.body_cached);
                let doc = r.metadata().unwrap();
                for k in ["bodyPlain", "bodyHTML", "inlineImages", "_bodyCached"] {
                    assert!(doc.raw(k).is_none());
                }
            })
            .await?,
            4
        );
        sql::rule_preview(db, "o", "a", "INBOX", |r| {
            assert!(!r.data.0.contains("private"))
        })
        .await?;
        sql::rule_page(db, "o", "a", "INBOX", 7, "", |r| {
            assert!(!r.data.0.contains("private"))
        })
        .await?;
        let mut next = email("5");
        next.set("messageId", "<new>");
        next.set("subject", " FW:   Re:   <review>& ");
        let merges = prepare_batch(db, "o", "a", std::slice::from_mut(&mut next)).await?;
        assert!(next.text("threadId") == thread || merges.len() == 4);
        let mut late = email("6");
        late.set("messageId", "late");
        late.set("date", "1970-02-01T00:00:00Z");
        prepare_batch(db, "o", "a", std::slice::from_mut(&mut late)).await?;
        assert_ne!(late.text("threadId"), thread);
        db.batch("UPDATE mail_changelog SET committed=false WHERE seq=4; DELETE FROM mail_messages WHERE uid='4'").await?;
        assert_eq!(cursor(db, "o", "a").await?, 3);
        start(schema.url()).await?;
        recover(db, "o").await?;
        assert_eq!(cursor(db, "o", "a").await?, 4);
        assert_eq!(sql::thread(db, "o", "a", &thread, |_| {}).await?, 4);
        let mut found = 0;
        let count=mirror_search(db,"o","a",Search{folder:"INBOX",query:r#"from:test to:x@test.net subject:"Re: <Review>" has:attachment after:1969-12-30 before:1970-01-02"#,offset:0,limit:2},|_|found+=1).await?;
        assert_eq!((count, found), (4, 2));
        assert!(
            mirror_search(
                db,
                "o",
                "a",
                Search {
                    folder: "*",
                    query: "after:not-a-date",
                    offset: 0,
                    limit: 2
                },
                |_| {}
            )
            .await
            .is_err()
        );
        Ok(())
    });
}

#[test]
fn scoped_cache_survives_metadata_without_leaking_to_journal() {
    run(async |_, db| {
        let mut owner = write("o").await;
        let mut changes = [message("42")];
        owner.commit(db, "a", "imap", "", &mut changes).await?;
        let key = changes[0].key.clone();
        cache_body(db, &key, "o", "a", "private", "", "null").await?;
        changes[0]
            .document
            .as_mut()
            .unwrap()
            .set_raw("unread", "true")?;
        owner.commit(db, "a", "imap", "", &mut changes).await?;
        for (o, a, f, v, hit) in [
            ("o", "a", "INBOX", 7, 1),
            ("other", "a", "INBOX", 7, 0),
            ("o", "b", "INBOX", 7, 0),
            ("o", "a", "Archive", 7, 0),
            ("o", "a", "INBOX", 8, 0),
        ] {
            assert_eq!(
                sql::cached(db, o, a, &message_key(o, a, f, v, "42"), |r| {
                    let m = Doc::parse(r.data.0).unwrap();
                    assert_eq!(m.text("bodyPlain"), "private");
                    assert_eq!(m.raw("unread"), Some("true"));
                })
                .await?,
                hit
            );
        }
        assert_eq!(
            sql::changes(db, "o", "a", 0, |r| assert!(!r.data.0.contains("private"))).await?,
            2
        );
        let mut reset = folder();
        reset.op = "reset";
        owner
            .commit(
                db,
                "a",
                "imap",
                "",
                &mut [
                    reset,
                    Change {
                        entity: "folder",
                        op: "del",
                        key: "inbox".into(),
                        ..Change::default()
                    },
                ],
            )
            .await?;
        assert_eq!(sql::cached(db, "o", "a", &key, |_| panic!()).await?, 0);
        assert_eq!(sql::folders(db, "o", "a", |_| panic!()).await?, 0);
        Ok(())
    });
}

#[test]
fn concurrent_arrival_sent_attribution_and_history() {
    run(async |_, db| {
        let watch = changed("o");
        let initial = watch.seq();
        let mut owner = write("o").await;
        let mut arrival = message("1");
        arrival.arrival = true;
        let mut sent = message("2");
        sent.document
            .as_mut()
            .unwrap()
            .set("folder", "Sent Messages");
        let mut batch = [arrival, sent];
        owner.commit(db, "a", "mcp:agent", "tx", &mut batch).await?;
        assert!(watch.seq() > initial);
        sql::changes(db, "o", "a", 0, |r| {
            if r.seq == 1 {
                assert_eq!((r.actor, r.tx_id), ("imap", ""));
                assert!(!r.data.0.contains("agent"))
            }
        })
        .await?;
        owner.commit(db, "a", "web", "", &mut batch[1..]).await?;
        sql::changes(db, "o", "a", 2, |r| assert!(r.data.0.contains("mcp:agent"))).await?;
        let mut agent = vec![];
        activity(db, "o", "a", |r| agent.push(r.seq)).await?;
        assert_eq!(agent, [2]);
        assert_eq!(owner.acknowledge(db, "a", "web", "done").await?, 4);
        sql::acknowledged(db, "o", "a", "done", |r| assert_eq!(r.seq, 4)).await?;
        assert_eq!(owner.acknowledge(db, "b", "web", "next").await?, 5);
        db.batch("UPDATE mail_changelog SET at=now()-interval '16 days' WHERE seq<=2")
            .await?;
        sweep(db).await?;
        for (seq, missing) in [(0, false), (1, true), (2, false), (4, false), (5, true)] {
            sql::history_missing(db, "o", "a", seq, |r| assert_eq!(r.missing, missing)).await?;
        }
        Ok(())
    });
}

#[test]
fn max_encrypted_payload_roundtrip() {
    run(async |_, db| {
        let bytes = vec![17; (15 << 20) + 28];
        sql::queue(db, "large", "o", "a", &bytes, Timestamp(0), "web").await?;
        assert_eq!(
            sql::outbox_message(db, "large", "o", "a", |r| assert_eq!(
                r.payload.map(<[u8]>::len),
                Some(bytes.len())
            ))
            .await?,
            1
        );
        Ok(())
    });
}

#[test]
fn concurrent_owner_sequences_and_cancelled_waiter() {
    run(async |schema, db| {
        let first = write("o").await;
        assert!(
            rt::timeout(Duration::from_millis(2), write("o"))
                .await
                .is_err()
        );
        drop(write("other").await);
        let results = Rc::new(RefCell::new(Vec::new()));
        for i in 0..8 {
            let mut conn = schema.connect().await?;
            let results = results.clone();
            rt::spawn(async move {
                let mut w = write("o").await;
                let result = w.acknowledge(&mut conn, "a", "web", &i.to_string()).await;
                results.borrow_mut().push(result);
            });
        }
        drop(first);
        while results.borrow().len() < 8 {
            rt::sleep(Duration::from_millis(1)).await;
        }
        let values: Result<Vec<_>> = results.take().into_iter().collect();
        assert_eq!(values?, (1..=8).collect::<Vec<_>>());
        assert_eq!(cursor(db, "o", "a").await?, 8);
        Ok(())
    });
}

#[test]
fn preferences_defaults_patching_validation_and_unlink_scopes() {
    run(async |_, db| {
        db.batch("INSERT INTO mail_preferences VALUES ('o','{\"theme\":\"dark\"}')")
            .await?;
        let valid = |s: &str| s.contains('@');
        let p = preferences(db, "o").await?;
        assert_eq!(p.text("theme"), "dark");
        assert_eq!(p.raw("undoSeconds"), Some("10"));
        preferences::validate_preferences(&p, valid)?;
        let mut w = write("o").await;
        for raw in [
            r#"{"undoSeconds":11}"#,
            r#"{"identities":[{"address":"bad address"}]}"#,
            r#"{"rules":[{"id":"1","field":"from","match":"regex","value":".*","action":"move"}]}"#,
            r#"{"quietStart":"24:60"}"#,
            r#"{"unknown":true}"#,
        ] {
            assert!(
                w.patch_preferences(db, "a", &Doc::parse(raw)?, valid)
                    .await
                    .is_err()
            );
        }
        assert_eq!(cursor(db, "o", "a").await?, 0);
        for raw in [
            r#"{"keymap":{"next":"j"}}"#,
            r#"{"keymap":{"prev":"k"},"undoSeconds":20}"#,
        ] {
            w.patch_preferences(db, "a", &Doc::parse(raw)?, valid)
                .await?;
        }
        let p = preferences(db, "o").await?;
        let keys = Doc::parse(p.raw("keymap").unwrap())?;
        assert_eq!(keys.text("next"), "j");
        assert_eq!(keys.text("prev"), "k");
        w.unlink(db).await?;
        assert_eq!(preferences(db, "o").await?.text("theme"), "dark");
        assert_eq!(w.acknowledge(db, "new", "web", "tx").await?, 3);
        let mut linked = write("o\nuid").await;
        linked
            .patch_preferences(db, "a", &Doc::parse(r#"{"theme":"light"}"#)?, valid)
            .await?;
        linked.unlink(db).await?;
        assert_eq!(preferences(db, "o\nuid").await?.text("theme"), "system");
        assert_eq!(linked.acknowledge(db, "new", "web", "tx").await?, 1);
        Ok(())
    });
}

#[test]
fn rule_apply_pages_and_journal_recovery() {
    run(async |_, db| {
        let mut w = write("o").await;
        let mut batch = vec![folder()];
        batch.extend((1..=501).map(|uid| message(&uid.to_string())));
        w.commit(db, "a", "imap", "", &mut batch).await?;
        assert_eq!(sql::rule_preview(db, "o", "a", "INBOX", |_| {}).await?, 500);
        sql::insert_application(
            db,
            "apply",
            "o",
            "a",
            Some("[]"),
            "INBOX",
            7,
            501,
            "",
            0,
            0,
            "pending",
            "",
            Timestamp(0),
            None,
        )
        .await?;
        for _ in 0..3 {
            w.apply_page(db, "a", "apply", |_, m| Ok(Some(rule(&m.text("key")))))
                .await?;
        }
        assert_eq!(
            sql::applications(db, "o", "a", |a| assert_eq!(
                (a.scanned, a.matched, a.state),
                (501, 501, "done")
            ))
            .await?,
            1
        );
        assert_eq!(sql::rules_for_rename(db, "o", "a", |_| {}).await?, 501);
        let mut job = [Change::put("rule-job", "job", rule("job"))];
        w.commit(db, "a", "imap", "", &mut job).await?;
        // Restart after journaling the arrival, before inserting its rule job.
        db.batch("DELETE FROM mail_rule_jobs WHERE id='job'; UPDATE mail_changelog SET committed=false WHERE entity='rule-job'").await?;
        recover(db, "o").await?;
        assert_eq!(
            sql::rule(db, "job", "o", "a", |r| assert!(
                r.actions.0.contains("condition_hash")
            ))
            .await?,
            1
        );
        sql::advance_rule(db, "job", "o", "a", 1, true).await?;
        db.batch("UPDATE mail_changelog SET committed=false WHERE entity='rule-job'")
            .await?;
        recover(db, "o").await?;
        assert_eq!(
            db.query(
                "SELECT FROM mail_rule_jobs WHERE id='job' AND state='done' AND step=1",
                &[],
                |_| {}
            )
            .await?,
            1
        );
        db.batch(
            "UPDATE mail_changelog SET committed=false, owner='other' WHERE entity='rule-job'",
        )
        .await?;
        assert!(matches!(
            recover(db, "other").await,
            Err(Error::Invalid("invalid rule job journal scope"))
        ));
        Ok(())
    });
}

#[test]
fn delivery_claim_race_restore_and_receipt_retention() {
    run(async |schema, db| {
        let mut w = write("o").await;
        let key = outbox_key("o", "transaction");
        let send = || Send {
            id: &key,
            actor: "web",
            send_at: Timestamp(0),
            encrypted: b"original",
        };
        w.queue(db, "a", send(), |_| {}).await?;
        assert!(w.queue(db, "b", send(), |_| panic!()).await.is_err());
        assert!(w.restore(db, "a", &key, |_| Ok(())).await.is_err());
        assert_eq!(sql::outbox(db, "o", "b", |_| panic!()).await?, 0);
        assert_eq!(sql::cancel_send(db, &key, "o", "b", |_| panic!()).await?, 0);
        let counts = Rc::new(RefCell::new(Vec::new()));
        for _ in 0..2 {
            let mut conn = schema.connect().await?;
            let key = key.clone();
            let counts = counts.clone();
            rt::spawn(async move {
                let n = sql::claim_send(&mut conn, &key, |r| assert_eq!(r.status, "sending"))
                    .await
                    .unwrap();
                counts.borrow_mut().push(n);
            });
        }
        while counts.borrow().len() < 2 {
            rt::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(counts.take().iter().sum::<u32>(), 1);
        assert_eq!(sql::cancel_send(db, &key, "o", "a", |_| panic!()).await?, 0);
        start(schema.url()).await?;
        assert_eq!(sql::due_send(db, |_| panic!()).await?, 0);
        assert!(
            w.restore(db, "a", &key, |_| Err::<(), _>(Error::Invalid("decode")))
                .await
                .is_err()
        );
        assert_eq!(
            sql::outbox(db, "o", "a", |r| assert_eq!(r.status, "uncertain")).await?,
            1
        );
        for _ in 0..2 {
            assert_eq!(w.restore(db, "a", &key, Ok).await?, b"original");
        }
        db.batch("UPDATE mail_outbox SET payload_expires=now()-interval '1 hour'")
            .await?;
        sweep(db).await?;
        w.queue(db, "a", send(), |r| {
            assert_eq!(r.status, "restored");
            assert!(r.payload.is_none())
        })
        .await?;
        assert_eq!(sql::due_send(db, |_| panic!()).await?, 0);
        Ok(())
    });
}

#[test]
fn push_cursor_retries_rebind_revocation_and_keys() {
    run(async |_, db| {
        let mut w = write("o").await;
        sql::insert_keys(db, "original", b"private").await?;
        sql::insert_keys(db, "raced", b"different").await?;
        assert_eq!(
            sql::keys(db, |r| {
                assert_eq!(r.public, "original");
                assert_eq!(r.private, b"private")
            })
            .await?,
            1
        );
        let d = |session| Device {
            endpoint: "https://push.example.test/device",
            session,
            name: "Firefox",
            zone: "UTC",
            encrypted: b"cipher",
            now: Timestamp(0),
        };
        let (id, seq) = w.save_device(db, "a", d("session")).await?;
        assert_eq!(seq, 0);
        w.acknowledge(db, "a", "web", "tx").await?;
        sql::push_unavailable(db, &id, "o", "session", b"cipher").await?;
        assert_eq!(sql::due_devices(db, |_| panic!()).await?, 0);
        assert_eq!(w.save_device(db, "a", d("second")).await?.1, 0);
        sql::advance_device(db, &id, "o", "second", 1, Timestamp(0), "", b"cipher").await?;
        sql::drop_device(db, &id, "o", "session", b"cipher").await?;
        assert_eq!(
            sql::devices(db, "o", "a", |r| assert_eq!(r.cursor, 1)).await?,
            1
        );
        w.save_device(db, "other", d("third")).await?;
        sql::advance_device(db, &id, "o", "second", 15, Timestamp(0), "old", b"cipher").await?;
        assert_eq!(sql::devices(db, "o", "a", |_| panic!()).await?, 0);
        assert_eq!(
            sql::devices(db, "o", "other", |r| assert_eq!(r.cursor, 0)).await?,
            1
        );
        sql::drop_device(db, &id, "o", "third", b"cipher").await?;
        assert_eq!(sql::due_devices(db, |_| panic!()).await?, 0);
        Ok(())
    });
}

async fn seed_rename(db: &mut Pg) -> Result<()> {
    sql::insert_rename(
        db,
        "op",
        "o",
        "a",
        "web",
        "tx",
        "Clients",
        "Work",
        "/",
        r#"{"Clients":7,"Clients/Child":8}"#,
        7,
        "pending",
        Timestamp(0),
        Timestamp(0),
        None,
        false,
        "",
    )
    .await?;
    Ok(())
}
async fn seed_move(db: &mut Pg) -> Result<String> {
    let id = identity(&["o", "a", "txn"]);
    sql::insert_move(
        db,
        &id,
        "o",
        "a",
        "mcp:agent",
        "txn",
        "snooze",
        "Clients/Child",
        "1",
        7,
        "INBOX",
        "INBOX",
        "2",
        7,
        "$terminalmail_m",
        Some(Timestamp(0)),
        "snoozed",
        "",
        false,
        false,
        Some(Timestamp(0)),
        "",
        Timestamp(0),
        None,
    )
    .await?;
    Ok(id)
}

#[test]
fn stale_wake_cannot_override_a_reschedule() {
    run(async |_, db| {
        let id = seed_move(db).await?;
        assert_eq!(sql::due_move(db, |_| {}).await?, 1);
        sql::reschedule(db, &id, "o", "a", None, |_| {}).await?;
        sql::pause_moves(db, &id, "o").await?;
        sql::move_paused(db, &id, "o", "a").await?;
        sql::load_move(db, &id, "o", "a", |r| assert!(r.next_attempt.is_none())).await?;
        sql::wake(db, &id, "o", "a", "INBOX", false, true).await?;
        assert_eq!(
            sql::snoozed_at(db, "o", "a", "INBOX", "2", 7, |_| {}).await?,
            1
        );
        sql::wake(db, &id, "o", "a", "INBOX", false, false).await?;
        assert_eq!(
            sql::due_move(db, |r| assert_eq!(r.state, "waking")).await?,
            1
        );
        Ok(())
    });
}

#[test]
fn access_pauses_every_job_without_consuming_an_attempt() {
    run(async |_, db| {
        let id = seed_move(db).await?;
        seed_rename(db).await?;
        sql::insert_rule(db, "o", "a", &rule("rule").json()).await?;
        db.batch("UPDATE mail_rule_jobs SET attempts=3,next_attempt=now()-interval '1 minute'")
            .await?;
        sql::insert_application(
            db,
            "app",
            "o",
            "a",
            None,
            "INBOX",
            7,
            50,
            "",
            0,
            0,
            "pending",
            "",
            Timestamp(0),
            None,
        )
        .await?;
        sql::queue(db, "q", "o", "a", b"cipher", Timestamp(0), "web").await?;
        sql::queue(db, "q2", "other", "a", b"cipher", Timestamp(1), "web").await?;
        sql::pause_outbox(db, "q", "o").await?;
        sql::pause_moves(db, &id, "o").await?;
        sql::pause_folder_ops(db, "op", "o").await?;
        sql::pause_rule_jobs(db, "rule", "o").await?;
        sql::pause_rule_applications(db, "app", "o").await?;
        assert_eq!(
            sql::due_send(db, |r| assert_eq!(r.owner, "other")).await?,
            1
        );
        assert_eq!(sql::due_move(db, |_| panic!()).await?, 0);
        assert_eq!(sql::due_rename(db, |_| panic!()).await?, 0);
        assert_eq!(sql::due_application(db, |_| panic!()).await?, 0);
        assert_eq!(sql::due_rule(db, |_| panic!()).await?, 0);
        assert_eq!(
            sql::rule(db, "rule", "o", "a", |r| assert_eq!(r.attempts, 3)).await?,
            1
        );
        sql::rule_failed(db, "rule", "temporarily unavailable", 4).await?;
        sql::rule_failed(db, "rule", "permanent", 5).await?;
        sql::open_rules(db, "o", "a", |r| {
            assert_eq!(r.state, "failed");
            assert!(r.expires.is_some())
        })
        .await?;
        sql::retry_rule(db, "rule", "o", "a").await?;
        assert_eq!(
            sql::due_rule(db, |r| {
                assert_eq!(r.attempts, 0);
                assert!(r.expires.is_none())
            })
            .await?,
            1
        );
        Ok(())
    });
}

#[test]
fn lost_rename_restarts_rewrites_references_and_guards_cancellation() {
    run(async |schema, db| {
        let mut writer = write("o").await;
        let id = seed_move(db).await?;
        let prefs = Doc::parse(
            r#"{"rules":[{"id":"rule","field":"from","match":"contains","value":"example.com","action":"move","target":"Clients/Child","enabled":true}]}"#,
        )?;
        writer.patch_preferences(db, "a", &prefs, |_| true).await?;
        let mut job = rule("r");
        job.set_raw(
            "actions",
            r#"[{"action":"move","target":"Clients/Child","key":"one"}]"#,
        )?;
        sql::insert_rule(db, "o", "a", &job.json()).await?;
        sql::insert_application(
            db,
            "apply",
            "o",
            "a",
            prefs.raw("rules"),
            "Clients",
            7,
            42,
            "",
            0,
            0,
            "pending",
            "",
            Timestamp(0),
            None,
        )
        .await?;
        sql::queue(db, "q", "o", "a", b"cipher", Timestamp(0), "web").await?;
        sql::queue(db, "foreign", "b", "a", b"unrelated", Timestamp(0), "web").await?;
        seed_rename(db).await?;
        assert_eq!(
            sql::pending_renames(db, "other", "a", |_| panic!()).await?,
            0
        );
        assert_eq!(sql::cancellable(db, "op", "o", "a", |_| {}).await?, 1);
        assert_eq!(
            sql::cancel_rename(db, "op", "other", "a", |_| panic!()).await?,
            0
        );
        assert!(check_rename(db, "o", "a").await.is_err());
        writer
            .queue(
                db,
                "a",
                Send {
                    id: "q",
                    actor: "web",
                    send_at: Timestamp(0),
                    encrypted: b"new",
                },
                |r| assert_eq!(r.payload.unwrap(), b"cipher"),
            )
            .await?;
        assert!(
            writer
                .finish_rename(db, "a", "op", |_, _| Err(Error::Invalid("interrupted")))
                .await
                .is_err()
        );
        assert_eq!(
            sql::cancel_rename(db, "op", "o", "a", |_| panic!()).await?,
            0
        );
        start(schema.url()).await?;
        let event_loop = std::thread::current().id();
        writer
            .finish_rename(db, "a", "op", move |rename, payload| {
                assert_ne!(std::thread::current().id(), event_loop);
                assert_eq!(payload, b"cipher");
                assert_eq!(rename.path("ClientsOther"), "ClientsOther");
                Ok(Some(b"modified".to_vec()))
            })
            .await?;
        check_rename(db, "o", "a").await?;
        assert_eq!(
            sql::load_move(db, &id, "o", "a", |m| assert_eq!(
                m.from_folder,
                "Work/Child"
            ))
            .await?,
            1
        );
        assert_eq!(
            sql::rule(db, "r", "o", "a", |r| assert!(
                r.actions.0.contains("Work/Child")
            ))
            .await?,
            1
        );
        assert_eq!(
            sql::application(db, "apply", |r| {
                assert_eq!(r.folder, "Work");
                assert!(r.rules.unwrap().0.contains("Work/Child"))
            })
            .await?,
            1
        );
        assert!(
            preferences(db, "o")
                .await?
                .raw("rules")
                .unwrap()
                .contains("Work/Child")
        );
        sql::outbox_message(db, "q", "o", "a", |r| {
            assert_eq!(r.payload.unwrap(), b"modified")
        })
        .await?;
        let mut send = Doc::parse(
            r#"{"replyFolder":"Clients/Child","replyValidity":8,"draftFolder":"Clients","draftValidity":8}"#,
        )?;
        remap_sources(db, "o", "a", &mut send).await?;
        assert_eq!(send.text("replyFolder"), "Work/Child");
        assert_eq!(send.text("draftFolder"), "Clients");
        assert_eq!(cursor(db, "o", "a").await?, 3);
        Ok(())
    });
}

#[test]
fn move_snooze_activity_and_retry_isolation() {
    run(async |_, db| {
        let id = seed_move(db).await?;
        let mut w = write("o").await;
        let mut source = message("1").document.unwrap();
        source.set("folder", "Clients/Child");
        let mut target = message("2").document.unwrap();
        target.set_strings("flags", &["$terminalmail_m".into()]);
        decorate_moves(db, "o", "a", std::slice::from_mut(&mut target)).await?;
        assert_eq!(target.raw("snoozed"), Some("true"));
        assert_eq!(target.text("moveActor"), "mcp:agent");
        let key = target.text("key");
        let mut batch = [
            Change {
                entity: "msg",
                op: "del",
                key: source.text("key"),
                before: Some(source),
                ..Change::default()
            },
            Change::put("msg", &key, target),
        ];
        w.commit(db, "a", "mcp:agent", "txn", &mut batch).await?;
        assert_eq!(batch[0].move_transaction, "txn");
        assert_eq!(batch[1].move_transaction, "txn");
        let mut agent = vec![];
        activity(db, "o", "a", |r| agent.push(r.seq)).await?;
        assert_eq!(agent, [2]);
        assert_eq!(
            sql::snoozed_at(db, "o", "a", "INBOX", "2", 8, |_| panic!()).await?,
            0
        );
        assert_eq!(
            sql::snoozed_at(db, "o", "a", "INBOX", "2", 7, |_| {}).await?,
            1
        );
        db.batch("UPDATE mail_messages SET body_cached=true, data=data || '{\"bodyPlain\":\"cached body\"}'::jsonb").await?;
        w.snooze_failed(db, "a", "$terminalmail_m").await?;
        sql::message(db, "o", "a", &key, |r| {
            assert!(r.data.0.contains("RETURN: PAUSED"))
        })
        .await?;
        w.update_snooze(db, "a", &key, None, "web", "new").await?;
        sql::message(db, "o", "a", &key, |r| {
            assert!(!r.data.0.contains("snoozeError"))
        })
        .await?;
        assert_eq!(
            sql::changes(db, "o", "a", 2, |r| assert!(
                !r.data.0.contains("cached body")
            ))
            .await?,
            2
        );
        assert_eq!(
            sql::cached(db, "o", "a", &key, |r| assert!(
                r.data.0.contains("cached body")
            ))
            .await?,
            1
        );
        sql::wake(db, &id, "o", "a", "INBOX", true, false).await?;
        assert_eq!(
            sql::due_move(db, |r| assert!(r.undo && r.state == "waking")).await?,
            1
        );
        sql::move_error(db, &id, "o", "a", true).await?;
        sql::move_paused(db, &id, "o", "a").await?;
        assert_eq!(sql::due_move(db, |_| panic!()).await?, 0);
        assert_eq!(
            sql::load_move(db, &id, "o", "a", |r| assert!(
                r.next_attempt.is_none() && r.state == "failed"
            ))
            .await?,
            1
        );
        Ok(())
    });
}

#[test]
fn failed_journal_insert_does_not_skip_sync_ids() {
    run(async |schema, db| {
        let mut w = write("o").await;
        assert_eq!(w.acknowledge(db, "a", "web", "first").await?, 1);
        db.batch("ALTER TABLE mail_changelog ADD CHECK (key <> 'reject')")
            .await?;
        assert!(w.acknowledge(db, "a", "web", "reject").await.is_err());
        let mut restarted = schema.connect().await?;
        assert_eq!(w.acknowledge(&mut restarted, "a", "web", "retry").await?, 2);
        Ok(())
    });
}

#[test]
fn failed_batch_replays_before_new_write_and_bootstrap() {
    run(async |schema, db| {
        let mut w = write("o").await;
        let mut bad = message("2");
        bad.document.as_mut().unwrap().set("_owner", "foreign");
        assert!(matches!(
            w.commit(db, "a", "web", "", &mut [message("1"), bad]).await,
            Err(Error::Invalid("invalid mail message journal scope"))
        ));
        assert_eq!(
            sql::generation(db, "o", "a", "INBOX", 7, |_| panic!()).await?,
            0
        );
        assert_eq!(cursor(db, "o", "a").await?, 0);
        db.batch("UPDATE mail_changelog SET data=jsonb_set(data,'{message,_owner}',to_jsonb('o'::text)) WHERE seq=2").await?;
        let mut restarted = schema.connect().await?;
        let status = Doc::parse(
            r#"{"phase":"reconnecting","_owner":"o","_account":"a","at":"2001-01-01T00:00:00Z"}"#,
        )?;
        w.commit(
            &mut restarted,
            "a",
            "system",
            "",
            &mut [folder(), Change::put("status", "o", status)],
        )
        .await?;
        let (mut folders, mut messages, mut status) = (0, 0, 0);
        let seq = bootstrap(
            db,
            "o",
            "a",
            |_| folders += 1,
            |_| messages += 1,
            |_| status += 1,
        )
        .await?;
        assert_eq!((seq, folders, messages, status), (4, 1, 2, 1));
        let mut keys = vec![];
        sql::history(db, "o", "a", None, "", |m| {
            keys.push(m.metadata().unwrap().text("key"))
        })
        .await?;
        assert_eq!(
            sql::history(
                db,
                "o",
                "a",
                Some(Timestamp(-946684800000000)),
                &keys[0],
                |r| assert_eq!(r.metadata().unwrap().text("key"), keys[1])
            )
            .await?,
            1
        );
        sql::health(db, |r| {
            assert_eq!((r.phase, r.reconnects_1h), ("stalled", 1))
        })
        .await?;
        sql::status(db, "other", "a", |r| {
            assert!(r.data.0.contains("connecting"))
        })
        .await?;
        Ok(())
    });
}

#[test]
fn go_rule_ids_action_order_and_disabled_guard() -> Result<()> {
    let mut rules = Doc::array(
        r#"[{"id":"test-rule","enabled":true,"conditions":[{"field":"from","match":"ends","value":"@example.com"},{"field":"subject","match":"contains","value":"passed"}],"actions":[{"action":"move","target":"Archive"},{"action":"read"},{"action":"flag","target":"green"}]}]"#,
    )?;
    assert_eq!(
        rule_digest(&rules)?,
        "3y3JSJjZOdyuE7OBDZ9EwLlXKa065cRC9N2WGbDR39A"
    );
    let mut d = message("2").document.unwrap();
    d.set("from", "build@example.com");
    d.set("subject", "BUILD Passed");
    let job = rule_job(&rules, &d, "2026-01-01T00:00:00Z", str::to_owned)?.unwrap();
    let actions = Doc::array(job.raw("actions").unwrap())?;
    assert_eq!(
        actions[0].text("key"),
        "uTEdTM-wOp_ANew5HELTdVRH6cBZSrh8P_Xl1ZTgwQo"
    );
    assert_eq!(actions[2].text("action"), "move");
    assert!(action_enabled(&rules, &actions[0])?);
    rules[0].set_raw("enabled", "false")?;
    assert!(!action_enabled(&rules, &actions[0])?);
    let legacy = Doc::parse(
        r#"{"id":"legacy","field":"to","match":"equals","value":"x@test.net","action":"forward","target":"elsewhere@example.com","enabled":true}"#,
    )?;
    assert!(matches_rule(&legacy, &d, str::to_owned)?);
    d.set("autoSubmitted", "auto-generated");
    assert!(rule_job(&[legacy], &d, "2026-01-01T00:00:00Z", str::to_owned)?.is_none());
    Ok(())
}

#[test]
fn wire_projection_excludes_private_scope_and_rule_job() {
    run(async |_, db| {
        let mut w = write("o\nlinked").await;
        let mut job = rule("job");
        job.set("_owner", "o\nlinked");
        w.commit(
            db,
            "a",
            "imap",
            "",
            &mut [Change::put("rule-job", "job", job)],
        )
        .await?;
        w.patch_preferences(db, "a", &Doc::parse(r#"{"theme":"dark"}"#)?, |_| true)
            .await?;
        assert_eq!(
            sql::changes(db, "o\nlinked", "a", 0, |r| {
                let raw = r.public_json().unwrap();
                assert!(
                    !raw.contains("linked") && !raw.contains("ruleJob") && !raw.contains("_owner")
                );
                let d = Doc::parse(&raw).unwrap();
                if r.seq == 2 {
                    assert_eq!(d.text("key"), "o");
                }
            })
            .await?,
            2
        );
        Ok(())
    });
}

#[test]
fn outbox_preserves_paused_and_uncertain_payloads_clears_sent() {
    run(async |_, db| {
        for (id, result, status, cleared) in [
            ("s", Delivery::Sent, "sent", true),
            ("c", Delivery::SentCopyFailed, "sent", true),
            ("r", Delivery::RenamePending, "pending", false),
            ("u", Delivery::Uncertain, "uncertain", false),
        ] {
            sql::queue(db, id, "o", "a", b"bytes", Timestamp(0), "web").await?;
            assert_eq!(sql::claim_send(db, id, |_| {}).await?, 1);
            finish_send(db, id, "o", result).await?;
            sql::receipt(db, id, "o", |r| {
                assert_eq!(r.status, status);
                assert_eq!(r.payload.is_none(), cleared);
                assert_eq!(r.payload_expires.is_some(), cleared);
            })
            .await?;
        }
        assert_eq!(sql::due_send(db, |_| panic!()).await?, 0);
        Ok(())
    });
}

#[test]
fn push_cursor_does_not_skip_arrivals_or_overrun_page() {
    run(async |_, db| {
        db.batch(
            "INSERT INTO mail_changelog(id,owner,account,seq,entity,op,key,at,committed,data)
            SELECT n::text,'o','a',n,'msg','put',n::text,now(),true,
              jsonb_build_object('message','{}'::jsonb,'arrival',n>1000 AND n<=1032)
            FROM generate_series(1,1050) n",
        )
        .await?;
        let (page, reach) = push_window(db, "o", "a", 0).await?;
        assert!(page.is_empty());
        assert_eq!(reach, 1000);
        let (page, reach) = push_window(db, "o", "a", reach).await?;
        assert_eq!((page.len(), reach), (30, 1030));
        let (page, reach) = push_window(db, "o", "a", reach).await?;
        assert_eq!((page.len(), reach), (2, 1050));
        Ok(())
    });
}
