use super::*;
use imap::{Client, EventKind, FolderInfo, SyncEvent};
use session::{Gate, fingerprint};
use std::collections::{BTreeSet, HashSet};

pub(super) struct Monitor {
    owner: String,
    pub(super) account: String,
    fp: [u8; 32],
    stopped: Cell<bool>,
    done: Cell<bool>,
    ready: Cell<bool>,
    changed: Signal,
    gate: Gate,
    pending: RefCell<Option<Rc<Request>>>,
    progress: Cell<Instant>,
}
#[derive(Default)]
struct Request {
    actor: String,
    tx: String,
    folders: Vec<String>,
    started: Cell<bool>,
    applied: Cell<bool>,
    result: RefCell<Option<Result<()>>>,
}
struct Pending<'a>(&'a Monitor);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let m = self.0;
        if m.pending
            .borrow()
            .as_ref()
            .is_some_and(|r| !r.applied.get())
        {
            m.pending.replace(None);
        }
        m.changed.notify()
    }
}
impl Monitor {
    fn new(scope: &str, account: String, fp: [u8; 32]) -> Self {
        Self {
            owner: scope.into(),
            account,
            fp,
            stopped: Cell::new(false),
            done: Cell::new(false),
            ready: Cell::new(false),
            changed: Default::default(),
            gate: Default::default(),
            pending: Default::default(),
            progress: Cell::new(Instant::now()),
        }
    }
    pub(super) fn stop(&self) {
        self.stopped.set(true);
        self.changed.notify()
    }
    pub(super) async fn finished(&self) {
        self.changed.until(|| self.done.get()).await
    }
    async fn watch_progress(&self, interval: Duration) {
        loop {
            rt::sleep(interval).await;
            if self.progress.get().elapsed() > 180 * SECOND {
                return;
            }
        }
    }
    fn action(&self) -> bool {
        self.pending
            .borrow()
            .as_ref()
            .is_some_and(|r| !r.started.get() || r.applied.get())
    }
    fn actor(&self, folder: &str) -> String {
        self.pending
            .borrow()
            .as_ref()
            .filter(|r| {
                r.started.get() && (r.folders.is_empty() || r.folders.iter().any(|n| n == folder))
            })
            .map_or_else(|| "imap".into(), |r| r.actor.clone())
    }
    async fn request<T>(
        &self,
        actor: &str,
        tx: &str,
        folders: &[&str],
        apply: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.changed
            .guard(|| self.stopped.get(), async {
                let _permit = self.gate.enter().await?;
                self.changed.until(|| self.pending.borrow().is_none()).await;
                let r = Rc::new(Request {
                    actor: actor.into(),
                    tx: tx.into(),
                    folders: folders.iter().map(|s| s.to_string()).collect(),
                    ..Default::default()
                });
                self.pending.replace(Some(r.clone()));
                let _cleanup = Pending(self);
                self.changed.notify();
                self.changed.until(|| r.started.get()).await;
                let outcome = Box::pin(apply).await;
                match &outcome {
                    // A renumbered folder is refreshed before the caller sees the refusal.
                    Ok(_)
                    | Err(
                        Error::Imap(imap::Error::LocationChanged)
                        | Error::Smtp(smtp::Error::SentCopy(_))
                        | Error::Imap(imap::Error::DraftSaved { .. }),
                    ) => {}
                    Err(_) => return outcome,
                }
                r.applied.set(true);
                self.changed.notify();
                self.changed.until(|| r.result.borrow().is_some()).await;
                let refresh = r.result.take().unwrap();
                let value = outcome?;
                refresh?;
                Ok(value)
            })
            .await?
    }
}
impl Service {
    pub async fn start(&self, scope: &str) -> Result<()> {
        self.ensure(scope).await.map(drop)
    }
    pub(super) async fn ensure(&self, scope: &str) -> Result<Rc<Monitor>> {
        let state = self.state(scope)?;
        let (provider, account, password) = self.auth().mailbox_credentials(scope).await?;
        self.auth()
            .check_owner(auth::mailbox_owner(scope), true)
            .await
            .map_err(|_| Error::AccessPaused)?;
        if state.retired.get() || self.stopped() {
            return Err(Error::Stopped);
        }
        let fp = fingerprint(&provider, &account, &password);
        let provider = provider.parse()?;
        if let Some(m) = state.monitor.borrow().as_ref()
            && !m.stopped.get()
            && m.fp == fp
        {
            return Ok(m.clone());
        }
        let m = Rc::new(Monitor::new(scope, account, fp));
        let old = state.monitor.replace(Some(m.clone()));
        if let Some(prev) = &old {
            prev.stop()
        }
        let s = self.clone();
        struct Finish(Rc<Monitor>);
        impl Drop for Finish {
            fn drop(&mut self) {
                self.0.done.set(true);
                self.0.stop();
            }
        }
        let monitor = Finish(m.clone());
        self.spawn(async move {
            let m = &monitor.0;
            let _ = m
                .changed
                .guard(|| m.stopped.get(), async {
                    if let Some(prev) = old {
                        prev.finished().await;
                    }
                    s.auth()
                        .watch_access(
                            auth::mailbox_owner(&m.owner),
                            Box::pin(s.run_monitor(m, provider, &password)),
                        )
                        .await
                })
                .await;
        });
        Ok(m)
    }
    pub async fn wait_ready(&self, scope: &str) -> Result<()> {
        let m = self.ensure(scope).await?;
        m.changed.until(|| m.ready.get() || m.stopped.get()).await;
        if m.stopped.get() {
            Err(Error::Stopped)
        } else {
            Ok(())
        }
    }
    pub async fn refresh(
        &self,
        scope: &str,
        actor: &str,
        tx_id: &str,
        folders: &[&str],
    ) -> Result<()> {
        self.owner_work(scope, async {
            self.ensure(scope)
                .await?
                .request(actor, tx_id, folders, async { Ok(()) })
                .await
        })
        .await
    }
    async fn run_monitor(&self, m: &Monitor, provider: imap::Provider, password: &str) {
        let mut retry = SECOND;
        let mut mirror = Mirror {
            s: self,
            m,
            folders: Default::default(),
            order: vec![],
            quota: None,
            backfill: 0,
            base: None,
        };
        loop {
            let result = match Box::pin(Client::connect(
                provider,
                &m.account,
                password,
                imap::Mode::Sync,
            ))
            .await
            {
                Ok(mut wire) => {
                    m.progress.set(Instant::now());
                    let result = match mote::task::first(
                        m.watch_progress(15 * SECOND),
                        Box::pin(mirror.connected(&mut wire)),
                    )
                    .await
                    {
                        mote::task::Either::A(()) => {
                            failed("error", "mail sync stalled", &m.owner, &"no progress");
                            let _ = rt::timeout(5 * SECOND, Box::pin(mirror.stalled())).await;
                            Err(Error::Stopped)
                        }
                        mote::task::Either::B(result) => result,
                    };
                    let _ = Box::pin(wire.close()).await;
                    result
                }
                Err(e) => Err(e.into()),
            };
            if let Err(e) = &result {
                failed("warn", "mail sync reconnecting", &m.owner, e);
            }
            let (phase, msg) = if matches!(
                result,
                Err(Error::Imap(imap::Error::SyncAuthentication(_)))
            ) {
                (
                    "auth_failed",
                    if provider == imap::Provider::Gmail {
                        "Gmail rejected your app password. Relink your account to resume."
                    } else {
                        "iCloud rejected your app-specific password. Relink your account to resume."
                    },
                )
            } else {
                (
                    "reconnecting",
                    "Synchronization is temporarily unavailable. Retrying.",
                )
            };
            let _ = Box::pin(mirror.status(phase, "", msg)).await;
            let jitter = Duration::from_nanos(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos() as u64,
            );
            rt::sleep(retry + jitter * retry.as_secs() as u32 / 3).await;
            retry = (retry * 2).min(60 * SECOND);
        }
    }
}
impl Mailbox {
    pub async fn change<T>(
        &self,
        folders: &[&str],
        allow_rename: bool,
        apply: impl AsyncFnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        self.s
            .owner_work(&self.owner, async {
                rt::timeout(
                    30 * SECOND,
                    Box::pin(async {
                        let m = self.s.ensure(&self.owner).await?;
                        if m.account != self.account {
                            return Err(Error::AccountChanged);
                        }
                        m.request(&self.actor, &self.tx_id, folders, async {
                            let mut conn = self.connection().await?;
                            if !allow_rename {
                                store::check_rename(
                                    &mut *pg::get().await?,
                                    &self.owner,
                                    &self.account,
                                )
                                .await?;
                            }
                            Box::pin(apply(&mut conn)).await
                        })
                        .await
                    }),
                )
                .await?
            })
            .await
    }
}
/// Folder documents as JSON text. They last as long as the connection, and parsed ones take five times the memory.
#[derive(Default)]
struct Folders(HashMap<String, Box<str>>);
impl Folders {
    fn get(&self, name: &str) -> Result<Option<Doc>> {
        Ok(self.0.get(name).map(|s| Doc::parse(s)).transpose()?)
    }
    fn insert(&mut self, name: String, d: &Doc) {
        self.0.insert(name, d.json().into());
    }
    fn docs(&self) -> Result<Vec<Doc>> {
        Ok(self
            .0
            .values()
            .map(|s| Doc::parse(s))
            .collect::<store::Result<_>>()?)
    }
}
struct Mirror<'a> {
    s: &'a Service,
    m: &'a Monitor,
    folders: Folders,
    order: Vec<String>,
    quota: Option<imap::StorageQuota>,
    backfill: usize,
    base: Option<i64>,
}

fn folder_fields(d: &mut Doc, f: &FolderInfo) {
    d.set("name", &f.name);
    d.set("role", &f.role);
    d.set("delimiter", &f.delimiter);
    d.set_strings("attributes", &f.attributes)
}
fn unchanged(old: &Doc, f: &FolderInfo) -> bool {
    number::<u32>(old, "uidValidity") == f.uid_validity
        && number::<u32>(old, "uidNext") == f.uid_next
        && number::<u64>(old, "highestModSeq") == f.highest_mod_seq
        && number::<u32>(old, "total") == f.total
        && number::<u32>(old, "unread") == f.unread
}
fn recent(d: &Doc, key: &str, seconds: i64) -> bool {
    Service::parse_timestamp(&d.text(key))
        .is_ok_and(|t| outbox::now().0 - t.0 < seconds * 1_000_000)
}
impl Mirror<'_> {
    async fn commit(&self, actor: &str, tx: &str, changes: &mut [Change]) -> Result<()> {
        if !changes.is_empty() {
            let mut w = store::write(&self.m.owner).await;
            w.commit(&mut *pg::get().await?, &self.m.account, actor, tx, changes)
                .await?;
            self.s.wake_jobs(); // a rule may apply
        }
        Ok(())
    }
    async fn stalled(&self) -> Result<()> {
        let mut d = self.s.status(&self.m.owner, &self.m.account).await?;
        d.set("phase", "stalled");
        d.set(
            "error",
            "Synchronization made no progress for three minutes.",
        );
        d.set("at", &stamp());
        self.commit("system", "", &mut [Change::put("status", &self.m.owner, d)])
            .await
    }
    async fn status(&self, phase: &str, mode: &str, problem: &str) -> Result<()> {
        let m = self.m;
        let mut d = Doc::default();
        d.set("_owner", &m.owner);
        d.set("_account", &m.account);
        d.set("phase", phase);
        d.set("mode", mode);
        set(&mut d, "ready", m.ready.get())?;
        let folders = self.folders.docs()?;
        for k in ["imported", "total"] {
            set(
                &mut d,
                k,
                folders.iter().map(|f| number::<i64>(f, k)).sum::<i64>(),
            )?
        }
        drop(folders);
        if !problem.is_empty() {
            d.set("error", problem)
        }
        if let Some(q) = self.quota {
            d.set_raw(
                "quota",
                &format!(r#"{{"used":{},"limit":{}}}"#, q.used, q.limit),
            )?
        }
        let mut old = self.s.status(&m.owner, &m.account).await?;
        if recent(&old, "at", 60) {
            old.remove("at");
            if let Some(raw) = old.raw("quota") {
                old.set_raw("quota", &Doc::parse(raw)?.json())?;
            }
            if old.json() == d.json() {
                return Ok(());
            }
        }
        d.set("at", &stamp());
        self.commit("system", "", &mut [Change::put("status", &m.owner, d)])
            .await
    }
    async fn discover(
        &mut self,
        wire: &mut Client<impl mote::client::Wire>,
        actor: &str,
        tx: &str,
        initial: bool,
    ) -> Result<()> {
        let listing = wire.folders().await?;
        if listing.len() > 65536 {
            return Err(Error::Busy);
        }
        let mut next = Folders::default();
        self.order.clear();
        for info in listing {
            let name = info.name.clone();
            let mut d = self.folders.get(&name)?.unwrap_or_default();
            self.folders.0.remove(&name);
            d.set("_owner", &self.m.owner);
            d.set("_account", &self.m.account);
            d.set(
                "key",
                &store::identity(&[&self.m.owner, &self.m.account, &name]),
            );
            folder_fields(&mut d, &info);
            self.order.push(name.clone());
            next.insert(name, &d);
        }
        for mut old in self.folders.docs()? {
            if initial {
                for k in ["uidValidity", "total", "unread"] {
                    set(&mut old, k, 0)?
                }
            }
            let key = old.text("key");
            self.commit(
                actor,
                tx,
                &mut [
                    Change {
                        op: "reset",
                        ..Change::put("folder", &key, old)
                    },
                    Change {
                        entity: "folder",
                        op: "del",
                        key,
                        ..Default::default()
                    },
                ],
            )
            .await?
        }
        self.folders = next;
        Ok(())
    }
    async fn refresh(
        &mut self,
        wire: &mut Client<impl mote::client::Wire>,
        r: &Request,
    ) -> Result<()> {
        let names = if r.folders.is_empty() {
            self.discover(wire, &r.actor, &r.tx, false).await?;
            self.order.clone()
        } else {
            r.folders.clone()
        };
        for name in names {
            Box::pin(self.reconcile(wire, &name, &r.actor, &r.tx, Work::Full)).await?
        }
        Ok(())
    }
    async fn service_request(&mut self, wire: &mut Client<impl mote::client::Wire>) -> Result<()> {
        let pending = self.m.pending.borrow().clone();
        let Some(r) = pending else { return Ok(()) };
        if !r.started.replace(true) {
            self.m.changed.notify();
            return Ok(());
        }
        if !r.applied.get() {
            return Ok(());
        }
        let refresh = self.refresh(wire, &r).await;
        let reconnect = refresh.is_err();
        let result = match refresh {
            Ok(()) => {
                async {
                    if !r.tx.is_empty() {
                        let mut w = store::write(&self.m.owner).await;
                        w.acknowledge(&mut *pg::get().await?, &self.m.account, &r.actor, &r.tx)
                            .await?;
                    }
                    Ok(())
                }
                .await
            }
            Err(e) => Err(Error::Message(format!(
                "mail operation applied; mirror refresh failed: {e}"
            ))),
        };
        self.m.pending.take();
        r.result.replace(Some(result));
        self.m.changed.notify();
        if reconnect {
            Err(Error::Stopped)
        } else {
            Ok(())
        }
    }
    async fn connected(&mut self, wire: &mut Client<impl mote::client::Wire>) -> Result<()> {
        let m = self.m;
        self.folders = Folders::default();
        for d in self.s.folders(&m.owner, &m.account).await? {
            self.folders.insert(d.text("name"), &d)
        }
        self.discover(wire, "imap", "", true).await?;
        let mut mode = String::from(if wire.can_idle() { "IDLE" } else { "POLL" });
        if wire.cond_store() {
            mode.push_str(" + CONDSTORE")
        }
        Box::pin(self.status("importing", &mode, "")).await?;
        for (i, name) in self.order.clone().into_iter().enumerate() {
            if !self.folders.0.contains_key(&name) {
                continue;
            }
            Box::pin(self.reconcile(wire, &name, &m.actor(&name), "", Work::Full)).await?;
            m.progress.set(Instant::now());
            if i == 0 {
                m.ready.set(true);
                m.changed.notify()
            }
            Box::pin(self.status("importing", &mode, "")).await?;
            if m.action() {
                Box::pin(self.service_request(wire)).await?
            }
        }
        match wire.quota().await {
            Ok(q) => self.quota = q,
            Err(e) => failed("warn", "read mail storage quota", &m.owner, &e),
        }
        let mut poll = Instant::now() + 30 * SECOND;
        loop {
            let complete = self.folders.docs()?.iter().all(|d| yes(d, "complete"));
            Box::pin(self.status(if complete { "live" } else { "importing" }, &mode, "")).await?;
            let wait = poll.saturating_duration_since(Instant::now());
            let wake = m.changed.until(|| m.action());
            let event = if m.action() || wait.is_zero() {
                None
            } else if complete {
                wire.idle_until(wait, wake).await?
            } else if let Some(e) = wire.pop_event() {
                Some(e)
            } else {
                let _ = rt::timeout(wait.min(Duration::from_millis(40)), wake).await;
                None
            };
            if let Some(event) = event {
                let name = if event.folder.is_empty() {
                    "INBOX"
                } else {
                    &event.folder
                };
                let work = if event.kind == EventKind::Overflow {
                    Work::Full
                } else {
                    Work::Event(&event)
                };
                Box::pin(self.reconcile(wire, name, &m.actor(name), "", work)).await?;
            } else if m.action() {
                Box::pin(self.service_request(wire)).await?
            } else if Instant::now() >= poll {
                poll += 30 * SECOND;
                Box::pin(self.poll(wire)).await?
            } else if !complete {
                for _ in 0..self.order.len() {
                    self.backfill %= self.order.len();
                    let name = self.order[self.backfill].clone();
                    self.backfill += 1;
                    if !yes(&self.folders.get(&name)?.unwrap_or_default(), "complete") {
                        Box::pin(self.reconcile(wire, &name, &m.actor(&name), "", Work::Backfill))
                            .await?;
                        break;
                    }
                }
            }
            m.progress.set(Instant::now());
        }
    }
    async fn poll(&mut self, wire: &mut Client<impl mote::client::Wire>) -> Result<()> {
        let current = wire.folder_statuses().await?;
        if !current.iter().map(|i| &i.name).eq(&self.order) {
            return self
                .refresh(
                    wire,
                    &Request {
                        actor: self.m.actor(""),
                        ..Default::default()
                    },
                )
                .await;
        }
        for info in current {
            let old = self.folders.get(&info.name)?.unwrap_or_default();
            if unchanged(&old, &info)
                && old.text("role") == info.role
                && old.strings("attributes")? == info.attributes
            {
                continue;
            }
            Box::pin(self.reconcile(wire, &info.name, &self.m.actor(&info.name), "", Work::Full))
                .await?;
        }
        Ok(())
    }
}
enum Work<'a> {
    Full,
    Backfill,
    Event(&'a SyncEvent),
}

fn newest(all: &[u32], known: &BTreeSet<u32>, ready: bool) -> Vec<u32> {
    all.iter()
        .rev()
        .copied()
        .filter(|uid| !known.contains(uid))
        .take(if ready { 1000 } else { 500 })
        .collect()
}
impl Mirror<'_> {
    async fn reconcile(
        &mut self,
        wire: &mut Client<impl mote::client::Wire>,
        name: &str,
        actor: &str,
        tx: &str,
        work: Work<'_>,
    ) -> Result<()> {
        let started = Instant::now();
        let (owner, account) = (&self.m.owner, &self.m.account);
        let info = wire.status(name).await?;
        if self.base.is_none() {
            let mut base = 0;
            crate::db::sync::baseline(&mut *pg::get().await?, owner, |r| base = r.value).await?;
            self.base = Some(base);
        }
        let old = self.folders.get(name)?.unwrap_or_default();
        let validity = number::<u32>(&old, "uidValidity");
        let previous = number::<u32>(&old, "uidNext");
        let mod_seq = number::<u64>(&old, "highestModSeq");
        let reset = validity != 0 && validity != info.uid_validity;
        let ready = yes(&old, "ready") && !reset;
        let backfill = matches!(work, Work::Backfill);
        if ready {
            wire.select_qresync(name, info.uid_validity, mod_seq)
                .await?;
        }
        if ready
            && matches!(work, Work::Full)
            && wire.cond_store()
            && mod_seq > 0
            && unchanged(&old, &info)
        {
            return Ok(());
        }
        let mut folder = old.clone();
        let key = store::identity(&[owner, account, name]);
        folder.set("key", &key);
        folder.set("_owner", owner);
        folder.set("_account", account);
        folder.set("name", name);
        if folder.text("role").is_empty() {
            folder.set("role", &info.role)
        }
        for (k, v) in [
            ("uidValidity", info.uid_validity),
            ("uidNext", info.uid_next),
            ("total", info.total),
            ("unread", info.unread),
        ] {
            set(&mut folder, k, v)?
        }
        set(&mut folder, "highestModSeq", info.highest_mod_seq)?;
        if !ready {
            set(&mut folder, "imported", 0)?;
            set(&mut folder, "_beforeUid", 0)?;
            set(&mut folder, "ready", false)?;
            set(&mut folder, "complete", false)?;
            folder.set("_fullFlagSync", "0001-01-01T00:00:00Z");
        }
        let mut changes = vec![];
        if reset {
            changes.push(Change {
                op: "reset",
                ..Change::put("folder", &key, folder.clone())
            })
        }
        // Only UIDs live across network waits; load affected rows by generation-scoped key.
        let mut known = BTreeSet::new();
        let mut invalid = false;
        crate::db::sync::known(
            &mut *pg::get().await?,
            owner,
            account,
            name,
            info.uid_validity.into(),
            |r| match imap::parse_uid(r.uid) {
                Ok(uid) if known.len() < 2_000_000 => {
                    known.insert(uid);
                }
                _ => invalid = true,
            },
        )
        .await?;
        if invalid {
            return Err(Error::Invalid("invalid mailbox UID set"));
        }
        let mut deleted = vec![];
        let mut flags = vec![];
        let mut fetch = vec![];
        let mut since = 0;
        let mut targeted = false;
        if ready
            && let Work::Event(event) = work
            && !event.folder.is_empty()
        {
            let mut ids = vec![];
            match event.kind {
                EventKind::Vanished => {
                    deleted.extend(known.iter().copied().filter(|uid| event.has_uid(*uid)));
                    mote::log::event(
                        "info",
                        "mail sync VANISHED",
                        &[
                            ("folder", mote::log::F::S(&event.folder)),
                            ("known_uids", mote::log::F::N(deleted.len() as i64)),
                            (
                                "earlier",
                                mote::log::F::S(if event.earlier { "true" } else { "false" }),
                            ),
                        ],
                    );
                    if deleted.is_empty() {
                        return Ok(());
                    }
                    targeted = true;
                }
                EventKind::Fetch => {
                    ids = event.numbers().unwrap_or_default();
                }
                EventKind::Mailbox
                    if (1..=1000).contains(&info.uid_next.saturating_sub(previous)) =>
                {
                    ids.extend(previous..info.uid_next);
                }
                _ => {}
            }
            if !ids.is_empty() && ids.len() <= 1000 {
                targeted = true;
                (flags, fetch) = ids.into_iter().partition(|id| known.contains(id));
            }
        }
        if !targeted
            && (!ready
                || backfill
                || number::<u32>(&old, "total") != info.total
                || previous != info.uid_next)
        {
            let all = wire.uids(name).await?;
            let live: HashSet<_> = all.iter().copied().collect();
            deleted.extend(known.iter().copied().filter(|u| !live.contains(u)));
            fetch = newest(&all, &known, ready);
        }
        for uid in &deleted {
            known.remove(uid);
        }
        let get_keys = |uids: &[u32]| {
            uids.iter()
                .map(|id| {
                    store::message_key(owner, account, name, info.uid_validity, &id.to_string())
                })
                .collect::<Vec<_>>()
        };
        let removed = get_keys(&deleted);
        for d in metadata(owner, account, &removed).await? {
            changes.push(Change {
                entity: "msg",
                op: "del",
                key: d.text("key"),
                before: Some(d),
                ..Default::default()
            })
        }
        let mut added = vec![];
        let mut broken = HashSet::new();
        if !fetch.is_empty() {
            let (mails, bad) = wire.fetch_resilient(name, &fetch, 0, false).await?;
            broken = bad;
            for email in mails {
                known.insert(imap::parse_uid(&email.id)?);
                added.push(mailbox::document(&email)?);
            }
        }
        if !targeted && !known.is_empty() && (!backfill || reset) {
            flags.extend(known.iter());
            if wire.cond_store() && info.highest_mod_seq > 0 && !reset {
                since = mod_seq;
                if since == info.highest_mod_seq {
                    flags.clear()
                }
            } else if recent(&folder, "_fullFlagSync", 3600) && flags.len() > 2000 {
                flags.drain(..flags.len() - 2000);
            } else {
                folder.set("_fullFlagSync", &stamp());
            }
        }
        let (updates, bad) = wire.fetch_resilient(name, &flags, since, true).await?;
        let counts = [added.len(), updates.len(), deleted.len()].map(|n| mote::log::F::N(n as i64));
        if (!fetch.is_empty() || !flags.is_empty())
            && wire.status(name).await?.uid_validity != info.uid_validity
        {
            return Err(Error::Invalid(
                "mailbox generation changed during reconciliation",
            ));
        }
        let mut arrivals = false;
        if !added.is_empty() {
            let merged =
                store::prepare_batch(&mut *pg::get().await?, owner, account, &mut added).await?;
            let deleted: HashSet<_> = removed.iter().collect();
            changes.extend(merged.into_iter().filter(|c| {
                !deleted.contains(&c.key)
                    && !(reset
                        && c.document.as_ref().is_some_and(|d| {
                            d.text("folder") == name
                                && number::<u32>(d, "uidValidity") != info.uid_validity
                        }))
            }));
            let inbox =
                ready && (name.eq_ignore_ascii_case("INBOX") || folder.text("role") == "inbox");
            let rules = if inbox {
                let prefs = self.s.preferences(owner).await?;
                Doc::array(prefs.raw("rules").filter(|s| *s != "null").unwrap_or("[]"))?
            } else {
                vec![]
            };
            for mut d in added {
                let uid = imap::parse_uid(&d.text("id"))?;
                if broken.contains(&uid) {
                    set(&mut d, "_broken", true)?
                }
                let arrival = inbox && uid >= previous;
                arrivals |= arrival;
                let job = if arrival {
                    store::rule_job(&rules, &d, &stamp(), rules::address)?
                } else {
                    None
                };
                changes.push(Change {
                    arrival,
                    ..Change::put("msg", d.text("key"), d)
                });
                if let Some(job) = job {
                    changes.push(Change::put("rule-job", job.text("id"), job))
                }
            }
        }
        if !updates.is_empty() {
            let ids = updates
                .iter()
                .map(|e| imap::parse_uid(&e.id))
                .collect::<imap::Result<Vec<_>>>()?;
            let mut docs = HashMap::new();
            for d in metadata(owner, account, &get_keys(&ids)).await? {
                docs.insert(d.text("key"), d);
            }
            for c in &changes {
                if c.entity == "msg"
                    && let Some(d) = &c.document
                {
                    docs.insert(c.key.clone(), d.clone());
                }
            }
            for update in updates {
                let k = store::message_key(owner, account, name, info.uid_validity, &update.id);
                let Some(before) = docs.remove(&k) else {
                    continue;
                };
                // Go's persisted fingerprint may include a body. Compare just what FLAGS can change.
                let broken = bad.contains(&imap::parse_uid(&update.id)?);
                let mut flags = before.strings("flags")?;
                flags.sort_unstable();
                let mut incoming = update.flags.clone();
                incoming.sort_unstable();
                if flags == incoming
                    && yes(&before, "unread") == update.unread
                    && before.text("flagColor") == update.flag_color
                    && number::<u64>(&before, "modSeq") == update.mod_seq
                    && (!broken || yes(&before, "_broken"))
                {
                    continue;
                }
                let mut next = before.clone();
                mailbox::update_flags(&mut next, &update)?;
                if update.mod_seq == 0 {
                    next.remove("modSeq")
                } else {
                    set(&mut next, "modSeq", update.mod_seq)?
                }
                if broken {
                    set(&mut next, "_broken", true)?
                }
                next.set("_fingerprint", &store::fingerprint(&next)?);
                changes.push(Change {
                    before: Some(before),
                    ..Change::put("msg", k, next)
                })
            }
        }
        let complete = known.len() >= info.total as usize;
        set(&mut folder, "ready", true)?;
        set(&mut folder, "imported", known.len())?;
        set(&mut folder, "complete", complete)?;
        if complete {
            set(&mut folder, "_beforeUid", 0)?
        } else if !targeted && let Some(uid) = fetch.last() {
            set(&mut folder, "_beforeUid", uid)?
        }
        if old.json() != folder.json() {
            changes.push(Change::put("folder", key, folder.clone()))
        }
        let mut docs: Vec<_> = changes
            .iter_mut()
            .filter(|c| c.entity == "msg" && c.op == "put")
            .filter_map(|c| c.document.take())
            .collect();
        if !docs.is_empty() {
            store::decorate_moves(&mut *pg::get().await?, owner, account, &mut docs).await?;
            for (c, d) in changes
                .iter_mut()
                .filter(|c| c.entity == "msg" && c.op == "put")
                .zip(docs)
            {
                c.document = Some(d)
            }
        }
        // Go commits a copy. Updates since this monitor started carry the original
        // sequence and actor in their journal before image, not the current mirror row.
        let base = self.base.unwrap();
        let seqs: Vec<i64> = changes
            .iter()
            .filter_map(|c| c.before.as_ref())
            .map(|d| number(d, "syncId"))
            .filter(|seq| *seq > base)
            .collect();
        if !seqs.is_empty() {
            let mut previous = HashMap::new();
            for batch in seqs.chunks(1000) {
                crate::db::sync::previous(&mut *pg::get().await?, owner, account, batch, |r| {
                    previous.insert(r.seq, (r.version, r.actor.to_owned()));
                })
                .await?;
            }
            for before in changes.iter_mut().filter_map(|c| c.before.as_mut()) {
                if let Some((version, actor)) = previous.get(&number::<i64>(before, "syncId")) {
                    set(before, "syncId", version)?;
                    before.set("actor", actor);
                }
            }
        }
        self.commit(actor, tx, &mut changes).await?;
        self.folders.insert(name.into(), &folder);
        let [fetched, flags, deleted] = counts;
        mote::log::event(
            "info",
            "mail sync reconcile",
            &[
                ("folder", mote::log::F::S(name)),
                (
                    "duration_ms",
                    mote::log::F::N(started.elapsed().as_millis() as i64),
                ),
                ("fetched", fetched),
                ("flags", flags),
                ("deleted", deleted),
            ],
        );
        if arrivals && name.eq_ignore_ascii_case("INBOX") {
            self.s.queue_prefetch(owner, account)
        }
        Ok(())
    }
}
pub(super) async fn metadata(owner: &str, account: &str, keys: &[String]) -> Result<Vec<Doc>> {
    let mut rows = Rows::default();
    for chunk in keys.chunks(1000) {
        let refs: Vec<_> = chunk.iter().map(String::as_str).collect();
        crate::db::sync::metadata(&mut *pg::get().await?, owner, account, &refs, |r| {
            rows.add(r.data.0)
        })
        .await?;
        if rows.error.is_some() {
            break;
        }
    }
    rows.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::io;
    struct Peer(Vec<u8>);
    impl mote::client::Wire for Peer {
        async fn read(&mut self, out: &mut Vec<u8>, _: u32) -> io::Result<usize> {
            let n = self.0.len();
            out.append(&mut self.0);
            Ok(n)
        }
        async fn write(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
        async fn shutdown(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    async fn wire(responses: &[&str]) -> Client<Peer> {
        let mut raw = String::from("* PREAUTH [CAPABILITY IMAP4rev1] ready\r\n");
        for (i, r) in responses.iter().enumerate() {
            raw.push_str(&format!("{r}A{} OK done\r\n", i + 1))
        }
        Client::login(
            Peer(raw.into_bytes()),
            imap::Provider::ICloud,
            "a",
            "p",
            imap::Mode::Sync,
        )
        .await
        .unwrap()
    }
    const STATUS: &str = "* STATUS INBOX (UIDVALIDITY 7 UIDNEXT 2 MESSAGES 1 UNSEEN 1)\r\n";
    const SELECT: &str = "* 1 EXISTS\r\n* OK [UIDVALIDITY 7] valid\r\n";
    const FETCH: &str = "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 9000000 ENVELOPE (\"1 Jan 2026 10:00:00 +0000\" \"mail\" NIL NIL NIL NIL NIL NIL NIL NIL))\r\n";
    const FLAGS: &str = "* 1 FETCH (UID 1 FLAGS ())\r\n";
    const EMPTY: &str = "* STATUS INBOX (UIDVALIDITY 8 UIDNEXT 1 MESSAGES 0 UNSEEN 0)\r\n";
    fn service() -> Service {
        let key = STANDARD.encode([0; 32]);
        Service::init(
            Rc::new(auth::Service::new("https://mail.example.test", &key).unwrap()),
            [0; 32],
        )
    }
    fn fixture<'a>(s: &'a Service, m: &'a Monitor) -> Mirror<'a> {
        Mirror {
            s,
            m,
            folders: Default::default(),
            order: vec![],
            quota: None,
            backfill: 0,
            base: None,
        }
    }
    #[test]
    fn generation_fence_import_delta_cache_arrival_and_unlink() {
        pg::test::run(async |schema| {
            pg::configure(schema.url().to_owned().leak(), 3);
            pg::migrate(&mut *pg::get().await?, crate::db::MIGRATIONS).await?;
            let s = service();
            let m = Monitor::new("o", "a".into(), [0; 32]);
            let mut mirror = fixture(&s, &m);
            let mut wire1 = wire(&[STATUS, SELECT, "* SEARCH 1\r\n", FETCH, FLAGS, EMPTY]).await;
            assert!(
                mirror
                    .reconcile(&mut wire1, "INBOX", "imap", "", Work::Full)
                    .await
                    .is_err()
            );
            assert_eq!(s.cursor("o", "a").await.unwrap(), 0);
            let mut client = wire(&[
                "* LIST () \"/\" INBOX\r\n",
                STATUS,
                SELECT,
                "* SEARCH 1\r\n",
                FETCH,
                FLAGS,
                STATUS,
            ])
            .await;
            mirror
                .discover(&mut client, "imap", "", true)
                .await
                .unwrap();
            mirror
                .reconcile(&mut client, "INBOX", "imap", "", Work::Full)
                .await
                .unwrap();
            m.ready.set(true);
            mirror.status("live", "POLL", "").await.unwrap();
            let boot = s.bootstrap("o", "a").await.unwrap();
            let page = s
                .history("o", "a", (None, ""), 250, ("", ""))
                .await
                .unwrap();
            assert_eq!(page.rows, 1);
            assert!(yes(&boot.folders[0], "complete"));
            assert_eq!(boot.status.text("phase"), "live");
            assert_eq!(s.sync_health().await.unwrap().phase, "live");
            mirror.status("live", "POLL", "").await.unwrap();
            assert_eq!(s.cursor("o", "a").await.unwrap(), boot.cursor);
            assert!(
                s.changes("o", "a", 0)
                    .await
                    .unwrap()
                    .iter()
                    .all(|(_, v)| !v.contains("arrival") && !v.contains("_owner"))
            );
            let key = page.last().unwrap().text("key");
            store::cache_body(
                &mut *pg::get().await?,
                &key,
                "o",
                "a",
                "body",
                "",
                r#"{"one":"AQI="}"#,
            )
            .await
            .unwrap();
            let mut unchanged = wire(&[STATUS, SELECT, FLAGS, STATUS]).await;
            mirror
                .reconcile(&mut unchanged, "INBOX", "imap", "", Work::Full)
                .await
                .unwrap();
            assert!(
                s.changes("o", "a", boot.cursor)
                    .await
                    .unwrap()
                    .iter()
                    .all(|(_, raw)| Doc::parse(raw).unwrap().text("entity") != "msg")
            );
            let mut mailbox = Mailbox {
                s: s.clone(),
                owner: "o".into(),
                account: "a".into(),
                actor: "web".into(),
                tx_id: String::new(),
            };
            assert!(
                mailbox
                    .cached_email("INBOX", "1", 8)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                mailbox
                    .cached_email("Other", "1", 7)
                    .await
                    .unwrap()
                    .is_none()
            );
            mailbox.owner = "other".into();
            assert!(
                mailbox
                    .cached_email("INBOX", "1", 7)
                    .await
                    .unwrap()
                    .is_none()
            );
            mailbox.owner = "o".into();
            let cached = mailbox.get_email("INBOX", "1").await.unwrap();
            assert_eq!(cached.body_plain, "body");
            assert_eq!(cached.inline_images["one"], [1, 2]);
            let status2 = "* STATUS INBOX (UIDVALIDITY 7 UIDNEXT 3 MESSAGES 2 UNSEEN 1)\r\n";
            let mut c = wire(&[
                status2,
                SELECT,
                "* SEARCH 1 2\r\n",
                &FETCH.replace("UID 1", "UID 2"),
                "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n",
                status2,
            ])
            .await;
            mirror
                .reconcile(&mut c, "INBOX", "mcp:x", "tx", Work::Full)
                .await
                .unwrap();
            let updates = s.changes("o", "a", boot.cursor).await.unwrap();
            assert!(
                updates.iter().any(
                    |(_, v)| v.contains("\"arrival\":true") && v.contains("\"actor\":\"imap\"")
                )
            );
            assert!(updates.iter().all(|(_, v)| !v.contains("bodyPlain")));
            let flag = updates
                .iter()
                .map(|(_, v)| Doc::parse(v).unwrap())
                .find(|d| d.raw("before").is_some())
                .unwrap();
            let before = Doc::parse(flag.raw("before").unwrap()).unwrap();
            assert_eq!(before.text("actor"), "");
            assert_eq!(before.raw("syncId"), Some("0"));
            assert!(!mailbox.get_email("INBOX", "1").await.unwrap().unread);
            // The same monitor keeps the initial attribution; a restart loads the committed row.
            let mut expected = (0_i64, String::new());
            for restart in [false, true] {
                if restart {
                    mirror.base = None;
                    let row = metadata("o", "a", std::slice::from_ref(&key))
                        .await
                        .unwrap()
                        .pop()
                        .unwrap();
                    expected = (number(&row, "syncId"), row.text("actor"));
                    assert!(expected.0 > 0);
                    assert_eq!(expected.1, "web");
                }
                let cursor = s.cursor("o", "a").await.unwrap();
                let flags = if restart {
                    "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n"
                } else {
                    FLAGS
                };
                let mut c = wire(&[status2, SELECT, flags, status2]).await;
                mirror
                    .reconcile(&mut c, "INBOX", "web", "", Work::Full)
                    .await
                    .unwrap();
                let updates = s.changes("o", "a", cursor).await.unwrap();
                let before = updates
                    .iter()
                    .find_map(|(_, data)| {
                        let row = Doc::parse(data).unwrap();
                        Doc::parse(row.raw("before")?).ok()
                    })
                    .unwrap();
                assert_eq!((number(&before, "syncId"), before.text("actor")), expected);
            }
            let mut vanished = wire(&[
                "* 2 EXISTS\r\n* OK [UIDVALIDITY 7] valid\r\n* VANISHED 2:99\r\n",
                STATUS,
            ])
            .await;
            vanished.select("INBOX").await.unwrap();
            let event = vanished.pop_event().unwrap();
            mirror
                .reconcile(&mut vanished, "INBOX", "imap", "", Work::Event(&event))
                .await
                .unwrap();
            let page = s
                .history("o", "a", (None, ""), 250, ("", ""))
                .await
                .unwrap();
            assert_eq!(page.rows, 1);
            let mut reset = wire(&[
                EMPTY,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 8] new\r\n",
                "* SEARCH\r\n",
            ])
            .await;
            mirror
                .reconcile(&mut reset, "INBOX", "imap", "", Work::Full)
                .await
                .unwrap();
            assert!(
                mailbox
                    .cached_email("INBOX", "1", 7)
                    .await
                    .unwrap()
                    .is_none()
            );
            let page = s
                .history("o", "a", (None, ""), 250, ("", ""))
                .await
                .unwrap();
            assert_eq!(page.rows, 0);
            m.progress.set(Instant::now() - 181 * SECOND);
            m.watch_progress(Duration::from_millis(1)).await;
            mirror.stalled().await.unwrap();
            let status = s.status("o", "a").await.unwrap();
            assert_eq!(status.text("phase"), "stalled");
            assert_eq!(status.text("mode"), "POLL");
            let mut gone = wire(&[""]).await;
            mirror.discover(&mut gone, "imap", "", true).await.unwrap();
            assert!(s.folders("o", "a").await.unwrap().is_empty());
            s.invalidate("o", true).await.unwrap();
            assert_eq!(s.cursor("o", "a").await.unwrap(), 0);
            s.close().await.unwrap();
            Ok(())
        });
    }
    #[test]
    fn blocked_mutation_does_not_hold_monitor_and_cancels_cleanly() {
        rt::run(async {
            let m = Rc::new(Monitor::new("o", "a".into(), [0; 32]));
            let other = m.clone();
            let s = service();
            let mut mirror = fixture(&s, &m);
            let mut client = wire(&[]).await;
            let done = Rc::new(Cell::new(false));
            let flag = done.clone();
            rt::spawn(async move {
                assert!(
                    rt::timeout(
                        Duration::from_millis(30),
                        other.request(
                            "mcp:x",
                            "tx",
                            &["Drafts"],
                            std::future::pending::<Result<()>>()
                        )
                    )
                    .await
                    .is_err()
                );
                flag.set(true);
                other.changed.notify()
            });
            m.changed.until(|| m.action()).await;
            mirror.service_request(&mut client).await.unwrap();
            assert_eq!(m.actor("Drafts"), "mcp:x");
            assert_eq!(m.actor("INBOX"), "imap");
            assert!(!m.action());
            m.changed.until(|| done.get()).await;
            assert!(m.pending.borrow().is_none());
            s.close().await.unwrap();
            rt::stop();
        })
        .unwrap()
    }
    #[test]
    fn backfill_is_bounded_and_newest_first() {
        let uids: Vec<_> = (1..=2000).collect();
        let known = BTreeSet::from([2000]);
        let first = newest(&uids, &known, false);
        assert_eq!((first.len(), first[0], first[499]), (500, 1999, 1500));
        assert_eq!(newest(&uids, &known, true).len(), 1000)
    }
    #[test]
    fn idle_frame_sizes() {
        rt::run(async {
            let s = service();
            let m = Monitor::new("o", "a".into(), [0; 32]);
            let mut mirror = fixture(&s, &m);
            let mut c = wire(&[]).await;
            let core = size_of::<Monitor>() + size_of::<State>() + 2 * size_of::<Slot>();
            let task = size_of_val(&s.run_monitor(&m, imap::Provider::ICloud, "password"));
            let idle = size_of_val(&mirror.connected(&mut c));
            eprintln!(
                "core {core} monitor {task} connected {idle} tls {}",
                size_of::<mote_tls::Tls>()
            );
            assert!(core < 2048);
            s.close().await.unwrap();
            rt::stop()
        })
        .unwrap()
    }
}
