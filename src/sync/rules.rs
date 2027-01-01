use super::outbox::{now, source_message, stamp};
use super::*;
use imap::Location;
use store::sql;

pub(super) fn address(raw: &str) -> String {
    mime::parse_address(raw).map_or_else(|_| raw.trim().to_owned(), |a| a.address)
}
fn rules(raw: Option<&str>) -> store::Result<Vec<Doc>> {
    match raw {
        None | Some("null") => Ok(vec![]),
        Some(s) => Doc::array(s),
    }
}
fn digest(p: &Doc) -> Result<String> {
    let raw = p.raw("rules");
    if raw == Some("null") {
        return Ok(store::identity(&["null"]));
    }
    Ok(store::rule_digest(&rules(raw)?)?)
}
fn status(id: &str, state: &str, created: Timestamp, error: &str) -> Doc {
    let mut d = Doc::default();
    d.set("id", id);
    d.set("state", state);
    d.set("created", &stamp(created));
    if !error.is_empty() {
        d.set("error", error)
    }
    d
}
fn counts(scanned: i32, matched: i32) -> Result<Doc> {
    let mut d = Doc::default();
    d.set_raw("scanned", &scanned.to_string())?;
    d.set_raw("matched", &matched.to_string())?;
    Ok(d)
}
fn application(
    id: &str,
    state: &str,
    created: Timestamp,
    error: &str,
    folder: &str,
    scanned: i32,
    matched: i32,
) -> Result<Doc> {
    let mut d = status(id, state, created, error);
    d.set("folder", folder);
    d.set_raw("scanned", &scanned.to_string())?;
    d.set_raw("matched", &matched.to_string())?;
    Ok(d)
}
fn job(r: sql::RuleJob<'_>) -> Result<Doc> {
    let mut d = status(r.id, r.state, r.created, r.error);
    let mut source = Doc::default();
    source.set("folder", r.source_folder);
    source.set("id", r.source_uid);
    source.set_raw("validity", &r.source_validity.to_string())?;
    d.set_raw("source", &source.json())?;
    d.set("subject", r.subject);
    d.set_raw("step", &r.step.to_string())?;
    let mut actions = Doc::array(r.actions.0)?;
    for a in &mut actions {
        for key in ["key", "rule_id", "condition_hash", "index"] {
            a.remove(key);
        }
    }
    d.set_docs("actions", &actions);
    Ok(d)
}
fn forward(mut original: mime::Message, target: &str, tx: &str) -> Result<Doc> {
    let files = &mut original.attachments;
    if files.len() > 30
        || files.iter().map(|f| f.content.len()).sum::<usize>() > mime::MAX_ATTACHMENTS
    {
        return Err(Error::Invalid("forward attachments exceed 10 MB"));
    }
    for file in files.iter_mut() {
        if file.mime_type.is_empty() {
            file.mime_type = "application/octet-stream".into();
        }
    }
    mime::validate_attachments(files)?;
    let date = original
        .date
        .and_then(|ts| u64::try_from(ts + i64::from(original.date_offset)).ok())
        .filter(|t| *t <= 253402300799)
        .map(|t| {
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(t);
            httpdate::fmt_http_date(t)
                .replace("GMT", if original.date_offset == 0 { "UTC" } else { "" })
        })
        .unwrap_or_else(|| "Mon, 01 Jan 0001 00:00:00 UTC".into());
    let header = format!(
        "---------- Forwarded message ----------\nFrom: {}\nDate: {date}\nSubject: {}\nTo: {}",
        original.from,
        original.subject,
        original.to.join(", ")
    );
    let mut d = Doc::default();
    d.set_strings("to", &[target.to_owned()]);
    d.set("subject", &format!("Fwd: {}", original.subject));
    d.set("transactionId", tx);
    d.set_raw("automated", "true")?;
    if original.body_html.is_empty() {
        d.set("body", &format!("{header}\n\n{}", original.body_plain));
    } else {
        let escaped = header
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\'', "&#39;")
            .replace('"', "&#34;");
        d.set(
            "body",
            &format!("<pre>{escaped}</pre>{}", original.body_html),
        );
        d.set_raw("html", "true")?;
    }
    if !files.is_empty() {
        let attachments = files
            .iter()
            .map(|f| {
                let mut a = Doc::default();
                a.set("filename", &f.filename);
                a.set("mimeType", &f.mime_type);
                a.set("content", &mime::BASE64.encode(&f.content));
                a
            })
            .collect::<Vec<_>>();
        d.set_docs("attachments", &attachments);
    }
    Ok(d)
}
impl Service {
    pub async fn rules_status(&self, owner: &str) -> Result<Doc> {
        let account = self.account(owner).await?;
        let prefs = self.preferences(owner).await?;
        let mut d = Doc::default();
        d.set("digest", &digest(&prefs)?);
        let mut jobs = vec![];
        let mut apps = vec![];
        let mut db = pg::get().await?;
        sql::open_rules(&mut db, owner, &account, |r| jobs.push(job(r))).await?;
        sql::applications(&mut db, owner, &account, |r| {
            apps.push(application(
                r.id, r.state, r.created, r.error, r.folder, r.scanned, r.matched,
            ))
        })
        .await?;
        d.set_docs("jobs", &jobs.into_iter().collect::<Result<Vec<_>>>()?);
        d.set_docs(
            "applications",
            &apps.into_iter().collect::<Result<Vec<_>>>()?,
        );
        Ok(d)
    }
    pub async fn preview_rule(&self, owner: &str, rule: &Doc) -> Result<Doc> {
        store::validate_rule(rule, |s| {
            mime::parse_address(s).is_ok_and(|a| a.address == s)
        })?;
        let account = self.account(owner).await?;
        let mut inbox = "INBOX".to_owned();
        for f in self.folders(owner, &account).await? {
            if f.text("role") == "inbox" {
                inbox = f.text("name");
            }
        }
        let mut matched = 0;
        let mut problem = None;
        let scanned =
            sql::rule_preview(&mut *pg::get().await?, owner, &account, &inbox, |r| match r
                .metadata()
                .and_then(|d| store::matches_rule(rule, &d, address))
            {
                Ok(true) => matched += 1,
                Ok(false) => (),
                Err(e) => problem = Some(e),
            })
            .await?;
        if let Some(e) = problem {
            return Err(e.into());
        }
        counts(scanned as i32, matched)
    }
    pub async fn apply_rules(&self, owner: &str, expected: &str) -> Result<Doc> {
        let account = self.account(owner).await?;
        let prefs = self.preferences(owner).await?;
        if digest(&prefs)? != expected {
            return Err(Error::Invalid("rules changed; refresh before applying"));
        }
        let inbox = self
            .folders(owner, &account)
            .await?
            .into_iter()
            .find(|f| f.text("role") == "inbox" || f.text("name").eq_ignore_ascii_case("INBOX"))
            .unwrap_or_default();
        let validity = inbox
            .raw("uidValidity")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_default();
        if validity == 0 || inbox.raw("complete") != Some("true") {
            return Err(Error::Invalid("wait for Inbox history to finish importing"));
        }
        let next = inbox
            .raw("uidNext")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_default();
        let name = inbox.text("name");
        let id = store::identity(&[
            owner,
            &account,
            "apply",
            expected,
            &name,
            &validity.to_string(),
            &next.to_string(),
        ]);
        let time = now();
        sql::insert_application(
            &mut *pg::get().await?,
            &id,
            owner,
            &account,
            prefs.raw("rules"),
            &name,
            validity.into(),
            next.wrapping_sub(1).into(),
            "",
            0,
            0,
            "pending",
            "",
            time,
            None,
        )
        .await?;
        application(&id, "pending", time, "", &name, 0, 0)
    }
    pub async fn retry_rule_job(&self, owner: &str, id: &str) -> Result<()> {
        let account = self.account(owner).await?;
        sql::retry_rule(&mut *pg::get().await?, id, owner, &account).await?;
        self.wake_jobs();
        Ok(())
    }
    pub(super) async fn run_rule_application(&self) -> Result<()> {
        let mut item = None;
        sql::due_application(&mut *pg::get().await?, |r| {
            item = Some((r.id.to_owned(), r.owner.to_owned()))
        })
        .await?;
        let Some((id, owner)) = item else {
            return Ok(());
        };
        let result = self
            .owner_work(&owner, async {
                let mut writer = store::write(&owner).await;
                let account = self.account(&owner).await?;
                let mut parsed = None;
                writer
                    .apply_page(&mut *pg::get().await?, &account, &id, |raw, m| {
                        if parsed.is_none() {
                            parsed = Some(rules(raw)?);
                        }
                        store::rule_job(
                            parsed.as_deref().unwrap_or_default(),
                            m,
                            &stamp(now()),
                            address,
                        )
                    })
                    .await?;
                Ok(())
            })
            .await;
        if matches!(result, Err(Error::AccessPaused)) {
            sql::pause_rule_applications(&mut *pg::get().await?, &id, &owner).await?;
            return Ok(());
        }
        result
    }
    async fn forward_rule(
        &self,
        owner: &str,
        account: &str,
        source: &Location,
        key: &str,
        action: &Doc,
    ) -> Result<()> {
        let tx = format!("rule:{}", store::identity(&[key, &action.text("key")]));
        let mut exists = false;
        sql::forwarded(
            &mut *pg::get().await?,
            &store::outbox_key(owner, &tx),
            owner,
            account,
            |r| exists = r.sent,
        )
        .await?;
        if exists {
            return Ok(());
        }
        let target = action.text("target");
        if target.eq_ignore_ascii_case(account) {
            return Err(Error::Invalid(
                "a forwarding rule cannot target the linked account",
            ));
        }
        let mut conn = self.acquire_bulk(owner).await?;
        if conn.address != account {
            return Err(Error::Invalid("linked account changed"));
        }
        store::check_rename(&mut *pg::get().await?, owner, account).await?;
        let original =
            source_message(&mut conn.mail, &source.folder, &source.id, source.validity).await?;
        drop(conn);
        let message = mote::rt::blocking(move || forward(original, &target, &tx)).await??;
        self.schedule(owner, account, message, "rule").await?;
        Ok(())
    }
    async fn advance_rule(&self, id: &str, owner: &str, account: &str) -> Result<()> {
        if self.account(owner).await? != account {
            return Err(Error::Invalid("linked account changed"));
        }
        store::check_rename(&mut *pg::get().await?, owner, account).await?;
        loop {
            let mut item = None;
            sql::rule(&mut *pg::get().await?, id, owner, account, |r| {
                item = Some((
                    r.step,
                    r.source_key.to_owned(),
                    Location {
                        folder: r.source_folder.into(),
                        id: r.source_uid.into(),
                        validity: r.source_validity as u32,
                    },
                    Doc::array(r.actions.0),
                ))
            })
            .await?;
            let (step, key, source, actions) = item.ok_or(store::Error::Missing)?;
            let actions = actions?;
            let Some(action) = actions.get(step as usize) else {
                return Ok(());
            };
            let prefs = self.preferences(owner).await?;
            if store::action_enabled(&rules(prefs.raw("rules"))?, action)? {
                let mailbox = Mailbox {
                    s: self.clone(),
                    owner: owner.into(),
                    account: account.into(),
                    actor: "rule".into(),
                    tx_id: format!("{id}:{step}"),
                };
                let kind = action.text("action");
                let mut target = action.text("target");
                match kind.as_str() {
                    "forward" => {
                        self.forward_rule(owner, account, &source, &key, action)
                            .await?
                    }
                    "move" | "archive" => {
                        if kind == "archive" {
                            target = self
                                .folders(owner, account)
                                .await?
                                .iter()
                                .find(|f| f.text("role") == "archive")
                                .map(|f| f.text("name"))
                                .unwrap_or_default();
                            if target.is_empty() {
                                return Err(Error::Invalid("archive folder unavailable"));
                            }
                        }
                        if source.folder != target {
                            mailbox.move_with_validity(&source, &target).await?;
                        }
                    }
                    "read" | "flag" => {
                        mailbox
                            .change(&[&source.folder], false, async |c| {
                                if c.mail.uid_validity(&source.folder).await? != source.validity {
                                    return Err(Error::Invalid("mailbox generation changed"));
                                }
                                if kind == "read" {
                                    c.mail.mark_read(&source.folder, &source.id, true).await?
                                } else {
                                    c.mail
                                        .flag_email(
                                            &source.folder,
                                            &source.id,
                                            "follow-up",
                                            &target,
                                        )
                                        .await?
                                }
                                Ok(())
                            })
                            .await?
                    }
                    _ => (),
                }
            }
            let done = step as usize + 1 >= actions.len();
            sql::advance_rule(&mut *pg::get().await?, id, owner, account, step + 1, done).await?;
            if done {
                return Ok(());
            }
        }
    }
    pub(super) async fn run_rule_job(&self) -> Result<()> {
        let mut job = None;
        sql::due_rule(&mut *pg::get().await?, |r| {
            job = Some((
                r.id.to_owned(),
                r.owner.to_owned(),
                r.account.to_owned(),
                r.attempts,
            ))
        })
        .await?;
        let Some((id, owner, account, attempts)) = job else {
            return Ok(());
        };
        match self
            .owner_work(&owner, self.advance_rule(&id, &owner, &account))
            .await
        {
            Ok(()) => (),
            Err(Error::AccessPaused | Error::Stopped) => {
                sql::pause_rule_jobs(&mut *pg::get().await?, &id, &owner).await?
            }
            Err(Error::Store(store::Error::RenamePending)) => {
                sql::rule_wait_rename(&mut *pg::get().await?, &id).await?
            }
            Err(e) => {
                sql::rule_failed(&mut *pg::get().await?, &id, &e.to_string(), attempts + 1).await?
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forward_keeps_distinct_parts_with_the_same_name() {
        pg::test::run(async |_| {
            let status = "* STATUS INBOX (UIDVALIDITY 7)\r\n";
            let select = "* 1 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n";
            let raw = "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=x.txt\r\n\r\none\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=x.txt\r\n\r\ntwo\r\n--b--\r\n";
            let body = format!(
                "* 1 FETCH (UID 1 FLAGS () BODY[] {{{}}}\r\n{raw})\r\n",
                raw.len()
            );
            let (mut mail, _) = super::super::moves::tests::peer(&[status, select, &body]).await;
            let original = source_message(&mut mail, "INBOX", "1", 7).await.unwrap();
            let message = forward(original, "a@example.test", "tx").unwrap();
            let files = Doc::array(message.raw("attachments").unwrap()).unwrap();
            assert_eq!(files.len(), 2);
            assert_eq!(files[0].text("content"), "b25l");
            assert_eq!(files[1].text("content"), "dHdv");
            Ok(())
        });
    }
    #[test]
    fn forward_source_checks_selected_generation() {
        pg::test::run(async |_| {
            let (mut mail, log) = super::super::moves::tests::peer(&[
                "* STATUS INBOX (UIDVALIDITY 7)\r\n",
                "* 1 EXISTS\r\n* OK [UIDVALIDITY 8] new\r\n",
            ])
            .await;
            assert!(matches!(
                source_message(&mut mail, "INBOX", "1", 7).await,
                Err(Error::Imap(imap::Error::LocationChanged))
            ));
            assert!(!log.borrow().contains("UID FETCH"));
            Ok(())
        });
    }
    #[test]
    fn restart_after_forward_consumes_receipt_and_disabled_action() {
        pg::test::run(async |schema| {
            let s = super::super::outbox::tests::service(schema).await;
            let mut db = schema.connect().await?;
            let account = "me@example.test";
            let rule=Doc::parse(r#"{"id":"test-rule","enabled":true,"field":"subject","match":"contains","value":"passed","actions":[{"action":"forward","target":"forward@example.test"},{"action":"read"}]}"#).unwrap();
            let mut patch = Doc::default();
            patch.set_docs("rules", &[rule]);
            s.patch_preferences("o", &patch).await.unwrap();
            let prefs = s.preferences("o").await.unwrap();
            let rules = rules(prefs.raw("rules")).unwrap();
            let message=Doc::parse(r#"{"_owner":"o","_account":"me@example.test","key":"k","subject":"passed","folder":"INBOX","id":"1","uidValidity":7}"#).unwrap();
            let job = store::rule_job(&rules, &message, &stamp(now()), address)
                .unwrap()
                .unwrap();
            let actions = Doc::array(job.raw("actions").unwrap()).unwrap();
            sql::insert_rule(&mut db, "o", account, &job.json()).await?;
            let status = s.rules_status("o").await.unwrap();
            assert!(!status.json().contains("condition_hash"));
            assert!(s.apply_rules("o", "stale").await.is_err());
            let tx = format!("rule:{}", store::identity(&["k", &actions[0].text("key")]));
            let m = forward(
                mime::Message {
                    from: "Build <from@example.test>".into(),
                    subject: "passed".into(),
                    body_html: "<b>body</b>".into(),
                    attachments: vec![mime::Attachment {
                        filename: "note.txt".into(),
                        mime_type: "text/plain".into(),
                        content: vec![65],
                    }],
                    ..Default::default()
                },
                "forward@example.test",
                &tx,
            )
            .unwrap();
            assert!(m.text("body").contains("&lt;from@example.test&gt;"));
            let id = s
                .schedule("o", account, m.clone(), "rule")
                .await
                .unwrap()
                .text("id");
            // The queue committed but the action step did not. The original UID is gone.
            s.forward_rule(
                "o",
                account,
                &Location {
                    folder: "INBOX".into(),
                    id: "1".into(),
                    validity: 7,
                },
                "k",
                &actions[0],
            )
            .await
            .unwrap();
            let mut disabled = rules[0].clone();
            disabled.set_raw("enabled", "false").unwrap();
            patch.set_docs("rules", &[disabled]);
            s.patch_preferences("o", &patch).await.unwrap();
            s.run_rule_job().await.unwrap();
            assert_eq!(
                db.query(
                    "SELECT FROM mail_rule_jobs WHERE step=2 AND state='done'",
                    &[],
                    |_| {}
                )
                .await?,
                1
            );
            let q = s.outbox("o").await.unwrap();
            assert_eq!(q.len(), 1);
            assert_eq!(q[0].text("actor"), "rule");
            let message = s.outbox_message("o", &id).await.unwrap();
            assert_eq!(message.raw("automated"), Some("true"));
            assert_eq!(
                Doc::array(message.raw("attachments").unwrap()).unwrap()[0].text("content"),
                "QQ=="
            );
            // The account changes after fetching the source, before queueing its contents.
            crate::db::auth::save_primary(
                &mut db,
                "o",
                "other@example.test",
                &auth::seal(s.key(), b"o", b"fixture"),
                "gen2",
            )
            .await?;
            let mut next = m;
            next.set("transactionId", "new-forward");
            assert!(s.schedule("o", account, next, "rule").await.is_err());
            assert!(s.outbox("o").await.unwrap().is_empty());
            Ok(())
        });
    }
}
