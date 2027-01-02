use super::outbox::{next_year, now};
use super::*;
use imap::Location;
use mote::client::Wire;
use store::sql;

pub(super) fn valid_folder(s: &str) -> bool {
    !s.is_empty() && s.len() <= 1000 && !s.contains(['\n', '\r', '\0'])
}
fn valid(l: &Location) -> bool {
    valid_folder(&l.folder) && l.validity > 0 && imap::parse_uid(&l.id).is_ok()
}
const RETENTION: i64 = 14 * 86400 * 1_000_000;

struct Move {
    id: String,
    owner: String,
    account: String,
    actor: String,
    transaction: String,
    kind: String,
    from: Location,
    target: String,
    current: Location,
    marker: String,
    until: Option<Timestamp>,
    state: String,
    back: String,
    undo: bool,
    cleanup: bool,
    next: Option<Timestamp>,
    created: Timestamp,
    expires: Option<Timestamp>,
}
impl From<sql::Move<'_>> for Move {
    fn from(r: sql::Move<'_>) -> Self {
        Self {
            id: r.id.into(),
            owner: r.owner.into(),
            account: r.account.into(),
            actor: r.actor.into(),
            transaction: r.transaction.into(),
            kind: r.kind.into(),
            from: Location {
                folder: r.from_folder.into(),
                id: r.from_uid.into(),
                validity: r.from_validity as u32,
            },
            target: r.target.into(),
            current: Location {
                folder: r.cur_folder.into(),
                id: r.cur_uid.into(),
                validity: r.cur_validity as u32,
            },
            marker: r.marker.into(),
            until: r.until,
            state: r.state.into(),
            back: r.return_target.into(),
            undo: r.undo,
            cleanup: r.cleanup,
            next: r.next_attempt,
            created: r.created,
            expires: r.expires,
        }
    }
}
impl Move {
    async fn save(&self) -> Result<()> {
        sql::save_move(
            &mut *pg::get().await?,
            &self.id,
            &self.owner,
            &self.account,
            &self.actor,
            &self.transaction,
            &self.kind,
            &self.from.folder,
            &self.from.id,
            self.from.validity.into(),
            &self.target,
            &self.current.folder,
            &self.current.id,
            self.current.validity.into(),
            &self.marker,
            self.until,
            &self.state,
            &self.back,
            self.undo,
            self.cleanup,
            self.next,
            "",
            self.created,
            self.expires,
        )
        .await?;
        Ok(())
    }
    async fn advance(&mut self, mail: &mut imap::Client<impl Wire>) -> Result<()> {
        match self.state.as_str() {
            "moving" => {
                self.current = mail
                    .relocate(&self.from, &self.target, &self.marker)
                    .await?;
                if self.kind == "unsnooze" {
                    let at = &self.current;
                    mail.mark_read(&at.folder, &at.id, at.validity, false)
                        .await?;
                }
                if self.kind == "snooze" {
                    self.state = "snoozed".into();
                    self.next = self.until;
                } else {
                    self.state = "moved".into();
                    self.next = Some(Timestamp(now().0 + RETENTION));
                }
                return self.save().await;
            }
            "waking" => {
                self.current = mail
                    .relocate(&self.current, &self.back, &format!("{}r", self.marker))
                    .await?;
                if self.kind == "snooze" && !self.undo {
                    let at = &self.current;
                    mail.mark_read(&at.folder, &at.id, at.validity, false)
                        .await?;
                }
                self.state = if self.undo { "undone" } else { "awake" }.into();
                self.cleanup = true;
                // A restart after removing either marker must not perform another MOVE.
                self.save().await?;
            }
            "moved" if self.next.is_some_and(|t| t <= now()) => self.state = "expired".into(),
            "awake" | "undone" if self.cleanup => (),
            "snoozed" | "expired" | "cancelled" | "moved" | "awake" | "undone" => return Ok(()),
            "failed" => return Err(imap::Error::LocationChanged.into()),
            _ => return Err(Error::Invalid("unknown relocation state")),
        }
        mail.clear_move_marker(&self.current, &self.marker).await?;
        if self.cleanup {
            mail.clear_move_marker(&self.current, &format!("{}r", self.marker))
                .await?;
        }
        self.cleanup = false;
        self.next = None;
        self.expires = Some(Timestamp(now().0 + RETENTION));
        self.save().await
    }
}

impl Mailbox {
    async fn load_move(&self, id: &str) -> Result<Move> {
        let mut job = None;
        sql::load_move(
            &mut *pg::get().await?,
            id,
            &self.owner,
            &self.account,
            |r| job = Some(Move::from(r)),
        )
        .await?;
        job.ok_or(Error::Store(store::Error::Missing))
    }
    async fn advance_move(&self, c: &mut Connection, id: &str) -> Result<()> {
        store::check_rename(&mut *pg::get().await?, &self.owner, &self.account).await?;
        let mut job = self.load_move(id).await?;
        if c.address != job.account {
            return Err(Error::Invalid("iCloud account changed"));
        }
        let result = job.advance(&mut c.mail).await;
        if let Err(Error::Imap(e)) = &result
            && job.state != "failed"
        {
            let permanent = matches!(
                e,
                imap::Error::LocationChanged | imap::Error::MarkerUnsupported
            );
            sql::move_error(
                &mut *pg::get().await?,
                id,
                &self.owner,
                &self.account,
                permanent,
            )
            .await?;
        }
        result
    }
    async fn relocate(
        &self,
        from: &Location,
        target: &str,
        kind: &str,
        until: Option<Timestamp>,
    ) -> Result<()> {
        if !valid(from) || !valid_folder(target) || from.folder == target && kind != "snooze" {
            return Err(Error::Invalid("invalid relocation or snooze time"));
        }
        let mut mailbox = self.clone();
        if mailbox.tx_id.is_empty() {
            mailbox.tx_id = auth::random();
        }
        if mailbox.tx_id.len() > 100 {
            return Err(Error::Invalid("invalid transaction"));
        }
        let tx = &mailbox.tx_id;
        mailbox
            .change(&[], true, async |c| {
                if c.address != self.account {
                    return Err(Error::Invalid("iCloud account changed"));
                }
                if kind == "snooze"
                    && !c
                        .mail
                        .list_folders()
                        .await?
                        .iter()
                        .any(|name| name == target)
                {
                    c.mail.create_folder(target, "").await?;
                }
                let time = now();
                let id = store::identity(&[&self.owner, &self.account, tx]);
                let marker = format!("$terminalmail_{}", auth::random().to_ascii_lowercase());
                sql::insert_move(
                    &mut *pg::get().await?,
                    &id,
                    &self.owner,
                    &self.account,
                    &self.actor,
                    tx,
                    kind,
                    &from.folder,
                    &from.id,
                    from.validity.into(),
                    target,
                    "",
                    "",
                    0,
                    &marker,
                    until,
                    "moving",
                    "",
                    false,
                    false,
                    Some(time),
                    "",
                    time,
                    None,
                )
                .await?;
                self.advance_move(c, &id).await
            })
            .await
    }
    pub async fn move_with_validity(&self, from: &Location, target: &str) -> Result<()> {
        self.relocate(from, target, "move", None).await
    }
    async fn snoozed_at(&self, at: &Location) -> Result<Option<Move>> {
        let mut job = None;
        sql::snoozed_at(
            &mut *pg::get().await?,
            &self.owner,
            &self.account,
            &at.folder,
            &at.id,
            at.validity.into(),
            |r| job = Some(Move::from(r)),
        )
        .await?;
        Ok(job)
    }
    pub async fn snooze(&self, from: &Location, until: Option<Timestamp>) -> Result<()> {
        if until.is_some_and(|t| !Service::valid_snooze_time(t)) {
            return Err(Error::Invalid(
                "snooze must be in the future and within one year",
            ));
        }
        if from.folder.eq_ignore_ascii_case("Snoozed") && self.snoozed_at(from).await?.is_some() {
            return self
                .change(&[], false, async |_| {
                    let job = self
                        .snoozed_at(from)
                        .await?
                        .ok_or(Error::Store(store::Error::Missing))?;
                    if sql::reschedule(
                        &mut *pg::get().await?,
                        &job.id,
                        &self.owner,
                        &self.account,
                        until,
                        |_| {},
                    )
                    .await?
                        == 0
                    {
                        return Err(Error::Invalid("snooze changed before rescheduling"));
                    }
                    let key = store::message_key(
                        &self.owner,
                        &self.account,
                        &from.folder,
                        from.validity,
                        &from.id,
                    );
                    store::write(&self.owner)
                        .await
                        .update_snooze(
                            &mut *pg::get().await?,
                            &self.account,
                            &key,
                            until,
                            &self.actor,
                            &self.tx_id,
                        )
                        .await?;
                    Ok(())
                })
                .await;
        }
        self.relocate(from, "Snoozed", "snooze", until).await
    }
    async fn return_move(&self, transaction: &str, undo: bool) -> Result<()> {
        let id = store::identity(&[&self.owner, &self.account, transaction]);
        self.change(&[], false, async |c| {
            self.advance_move(c, &id).await?;
            let job = self.load_move(&id).await?;
            match job.state.as_str() {
                "undone" | "awake" => return Ok(()),
                "moved" | "snoozed" => {
                    let mut target = job.from.folder;
                    if job.kind == "snooze"
                        && (target.eq_ignore_ascii_case("Snoozed")
                            || c.mail.uid_validity(&target).await.is_err())
                    {
                        target = "INBOX".into();
                    }
                    sql::wake(
                        &mut *pg::get().await?,
                        &id,
                        &self.owner,
                        &self.account,
                        &target,
                        undo,
                        self.actor == "system",
                    )
                    .await?;
                }
                "waking" => (),
                _ => return Err(Error::Invalid("relocation can no longer be undone")),
            }
            self.advance_move(c, &id).await
        })
        .await
    }
    pub async fn undo_move(&self, original: &str) -> Result<()> {
        if original.is_empty() || original.len() > 100 {
            return Err(Error::Invalid("invalid original transaction"));
        }
        self.return_move(original, true).await
    }
    pub async fn unsnooze(&self, from: &Location) -> Result<()> {
        if !valid(from) {
            return Err(Error::Invalid("invalid snoozed message"));
        }
        match self.snoozed_at(from).await? {
            Some(job) => self.return_move(&job.transaction, false).await,
            None if from.folder.eq_ignore_ascii_case("Snoozed") => {
                self.relocate(from, "INBOX", "unsnooze", None).await
            }
            None => Err(store::Error::Missing.into()),
        }
    }
}
impl Service {
    pub fn valid_snooze_time(t: Timestamp) -> bool {
        let time = now();
        t > time && t < next_year(time)
    }
    pub(super) async fn run_move(&self) -> Result<()> {
        let mut job = None;
        sql::due_move(&mut *pg::get().await?, |r| job = Some(Move::from(r))).await?;
        let Some(job) = job else { return Ok(()) };
        let mailbox = Mailbox {
            s: self.clone(),
            owner: job.owner.clone(),
            account: job.account.clone(),
            actor: "system".into(),
            tx_id: String::new(),
        };
        let result = self
            .owner_work(&job.owner, async {
                if job.state == "snoozed" {
                    mailbox.return_move(&job.transaction, false).await
                } else {
                    mailbox
                        .change(&[], false, async |c| mailbox.advance_move(c, &job.id).await)
                        .await
                }
            })
            .await;
        if matches!(result, Err(Error::AccessPaused)) {
            sql::pause_moves(&mut *pg::get().await?, &job.id, &job.owner).await?;
            return Ok(());
        }
        if result.is_err() {
            sql::move_paused(&mut *pg::get().await?, &job.id, &job.owner, &job.account).await?;
            if job.kind == "snooze" {
                store::write(&job.owner)
                    .await
                    .snooze_failed(&mut *pg::get().await?, &job.account, &job.marker)
                    .await?;
            }
        }
        result
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{cell::RefCell, io};
    struct Peer(Vec<u8>, Rc<RefCell<String>>);
    impl Wire for Peer {
        async fn read(&mut self, buf: &mut Vec<u8>, _: u32) -> io::Result<usize> {
            let n = self.0.len();
            buf.append(&mut self.0);
            Ok(n)
        }
        async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.1
                .borrow_mut()
                .push_str(std::str::from_utf8(bytes).unwrap());
            Ok(())
        }
    }
    const INBOX: &str = "* 1 EXISTS\r\n* OK [UIDVALIDITY 42] selected\r\n";
    const DEST: &str = "* 3 EXISTS\r\n* OK [UIDVALIDITY 72] selected\r\n";
    pub(in crate::sync) async fn peer(
        rows: &[&str],
    ) -> (imap::Client<impl Wire + use<>>, Rc<RefCell<String>>) {
        let mut raw =
            format!("* PREAUTH [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n{INBOX}A1 OK\r\n");
        for (i, row) in rows.iter().enumerate() {
            let (fields, result) = row.split_once('|').unwrap_or((row, "OK"));
            raw.push_str(&format!("{fields}A{} {result}\r\n", i + 2));
        }
        let log = Rc::new(RefCell::new(String::new()));
        let client = imap::Client::login(
            Peer(raw.into_bytes(), log.clone()),
            imap::Provider::ICloud,
            "u",
            "p",
            imap::Mode::Command,
        )
        .await
        .unwrap();
        (client, log)
    }
    async fn reload() -> Move {
        let mut job = None;
        sql::load_move(
            &mut pg::get().await.unwrap(),
            "move",
            "owner",
            "account",
            |r| job = Some(Move::from(r)),
        )
        .await
        .unwrap();
        job.unwrap()
    }
    #[test]
    fn indefinite_snooze_and_wake_after_restart() {
        pg::test::run(async |schema| {
            pg::configure(schema.url().to_owned().leak(), 2);
            let mut db = schema.connect().await?;
            pg::migrate(&mut db, crate::db::MIGRATIONS).await?;
            sql::insert_move(
                &mut db,
                "move",
                "owner",
                "account",
                "web",
                "tx",
                "snooze",
                "INBOX",
                "1",
                42,
                "Snoozed",
                "",
                "",
                0,
                "$terminalmail_test",
                None,
                "moving",
                "",
                false,
                false,
                Some(Timestamp(0)),
                "",
                Timestamp(0),
                None,
            )
            .await?;
            let (mut mail, _) = peer(&[
                DEST,
                "* 3 FETCH (UID 3 FLAGS ($terminalmail_test))\r\n",
                INBOX,
                "* SEARCH\r\n",
            ])
            .await;
            reload().await.advance(&mut mail).await.unwrap();
            let job = reload().await;
            assert_eq!(job.state, "snoozed");
            assert_eq!(job.next, None);
            assert_eq!(sql::due_move(&mut db, |_| panic!()).await?, 0);
            assert_eq!(
                sql::reschedule(
                    &mut db,
                    "move",
                    "other",
                    "account",
                    Some(Timestamp(0)),
                    |_| panic!()
                )
                .await?,
                0
            );
            sql::reschedule(
                &mut db,
                "move",
                "owner",
                "account",
                Some(Timestamp(0)),
                |_| {},
            )
            .await?;
            assert_eq!(
                sql::due_move(&mut db, |r| assert_eq!(r.state, "snoozed")).await?,
                1
            );
            sql::wake(&mut db, "move", "owner", "account", "INBOX", false, true).await?;
            let (mut mail, log) = peer(&[
                INBOX,
                "* 1 FETCH (UID 5 FLAGS ($terminalmail_testr))\r\n",
                DEST,
                "* SEARCH\r\n",
                INBOX,
                "",
                INBOX,
                "",
                INBOX,
                "",
            ])
            .await;
            reload().await.advance(&mut mail).await.unwrap();
            assert!(log.borrow().contains(r"UID STORE 5 -FLAGS.SILENT (\Seen)"));
            assert!(!log.borrow().contains("UID MOVE"));
            assert_eq!(reload().await.state, "awake");
            assert_eq!(sql::due_move(&mut db, |_| panic!()).await?, 0);
            Ok(())
        });
    }
    #[test]
    fn lost_move_and_interrupted_return_cleanup() {
        pg::test::run(async |schema| {
            pg::configure(schema.url().to_owned().leak(), 2);
            let mut db = schema.connect().await?;
            pg::migrate(&mut db, crate::db::MIGRATIONS).await?;
            sql::insert_move(
                &mut db,
                "move",
                "owner",
                "account",
                "web",
                "tx",
                "move",
                "INBOX",
                "1",
                42,
                "Archive",
                "",
                "",
                0,
                "$terminalmail_test",
                None,
                "moving",
                "",
                false,
                false,
                Some(Timestamp(0)),
                "",
                Timestamp(0),
                None,
            )
            .await?;
            let empty = "* 0 EXISTS\r\n* OK [UIDVALIDITY 72] selected\r\n";
            let (mut mail, log) = peer(&[
                empty,
                INBOX,
                "* SEARCH 1\r\n",
                "",
                "* 1 FETCH (UID 1 FLAGS ($terminalmail_test))\r\n",
            ])
            .await;
            assert!(reload().await.advance(&mut mail).await.is_err());
            assert!(log.borrow().contains("UID MOVE 1"));
            let mut job = reload().await;
            assert_eq!(job.state, "moving");
            let (mut mail, log) = peer(&[
                DEST,
                "* 3 FETCH (UID 3 FLAGS ($terminalmail_test))\r\n",
                INBOX,
                "* SEARCH\r\n",
            ])
            .await;
            job.advance(&mut mail).await.unwrap();
            assert!(!log.borrow().contains("UID MOVE"));
            let job = reload().await;
            assert_eq!(job.state, "moved");
            assert_eq!(job.current.id, "3");
            sql::wake(&mut db, "move", "owner", "account", "INBOX", true, false).await?;
            // Return succeeded before the database checkpoint. Reconcile by the
            // second marker, then fail the first cleanup command.
            let (mut mail, log) = peer(&[
                INBOX,
                "* 1 FETCH (UID 5 FLAGS ($terminalmail_testr))\r\n",
                DEST,
                "* SEARCH\r\n",
                INBOX,
                "|NO interrupted",
            ])
            .await;
            assert!(reload().await.advance(&mut mail).await.is_err());
            assert!(!log.borrow().contains("UID MOVE"));
            let mut job = reload().await;
            assert!(job.cleanup);
            assert_eq!(job.state, "undone");
            assert_eq!(job.current.id, "5");
            let (mut mail, log) = peer(&[INBOX, "", INBOX, ""]).await;
            job.advance(&mut mail).await.unwrap();
            assert_eq!(log.borrow().matches("-FLAGS.SILENT").count(), 2);
            let job = reload().await;
            assert!(!job.cleanup && job.next.is_none() && job.expires.is_some());
            Ok(())
        });
    }
}
