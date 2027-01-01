use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::pin::pin;

// Local notifications. Drop removes the waiter even when a timeout wins a race.
#[derive(Default)]
pub(super) struct Signal(RefCell<Vec<(usize, Waker)>>, Cell<u64>, Cell<usize>);
impl Signal {
    pub(super) fn notify(&self) {
        self.1.set(self.1.get().wrapping_add(1));
        for (_, w) in self.0.take() {
            w.wake()
        }
    }
    pub(super) async fn until(&self, ready: impl Fn() -> bool) {
        struct Waiting<'a>(&'a Signal, usize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.0.borrow_mut().retain(|(id, _)| *id != self.1);
            }
        }
        let wait = Waiting(self, self.2.get());
        self.2.set(wait.1.wrapping_add(1));
        poll_fn(|cx| {
            if ready() {
                return Poll::Ready(());
            }
            let mut list = self.0.borrow_mut();
            if let Some((_, w)) = list.iter_mut().find(|(id, _)| *id == wait.1) {
                w.clone_from(cx.waker())
            } else {
                list.push((wait.1, cx.waker().clone()))
            }
            Poll::Pending
        })
        .await
    }
    pub(super) async fn guard<T>(
        &self,
        stopped: impl Fn() -> bool,
        work: impl Future<Output = T>,
    ) -> Result<T> {
        let mut stop = pin!(self.until(stopped));
        let mut work = Box::pin(work);
        poll_fn(|cx| {
            if stop.as_mut().poll(cx).is_ready() {
                Poll::Ready(Err(Error::Stopped))
            } else {
                work.as_mut().poll(cx).map(Ok)
            }
        })
        .await
    }
}
#[derive(Default)]
pub(super) struct Gate(RefCell<VecDeque<(usize, Option<Waker>)>>, Cell<usize>);
pub(super) struct Permit(Rc<Gate>, usize);
impl Gate {
    pub(super) async fn enter(self: &Rc<Self>) -> Result<Permit> {
        if self.0.borrow().len() >= 17 {
            return Err(Error::Busy);
        }
        let id = self.1.get();
        self.1.set(id.wrapping_add(1));
        self.0.borrow_mut().push_back((id, None));
        let permit = Permit(self.clone(), id);
        poll_fn(|cx| {
            let mut q = self.0.borrow_mut();
            if q[0].0 == id {
                return Poll::Ready(());
            }
            q.iter_mut().find(|v| v.0 == id).unwrap().1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
        Ok(permit)
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let mut q = self.0.0.borrow_mut();
        let i = q.iter().position(|v| v.0 == self.1).unwrap();
        q.remove(i);
        if i == 0
            && let Some((_, Some(w))) = q.front()
        {
            w.wake_by_ref()
        }
    }
}
#[derive(Default)]
pub(super) struct Slot {
    gate: Rc<Gate>,
    cached: RefCell<Option<Box<Connection>>>,
    fingerprint: Cell<[u8; 32]>,
}
#[derive(Default)]
pub(super) struct State {
    slots: [Rc<Slot>; 2],
    viewers: Cell<usize>,
    active: Cell<Option<Instant>>,
    pub(super) monitor: RefCell<Option<Rc<Monitor>>>,
    pub(super) retired: Cell<bool>,
    pub(super) stop: Signal,
}
impl State {
    pub(super) fn touch(&self) {
        self.active.set(Some(Instant::now()))
    }
    async fn close(&self) -> Result<()> {
        for slot in &self.slots {
            let _p = slot.gate.enter().await?;
            let old = slot.cached.take();
            if let Some(mut c) = old {
                let _ = c.mail.close().await;
            }
        }
        Ok(())
    }
    fn retire(&self) {
        self.retired.set(true);
        self.stop.notify();
        if let Some(m) = self.monitor.borrow().as_ref() {
            m.stop()
        }
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.0.viewers.set(self.0.viewers.get() - 1);
        self.0.touch()
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if !self.mail.closed() {
            self.slot.cached.replace(self.connection.take());
        }
    }
}
fn lane(actor: &str) -> usize {
    usize::from(actor.starts_with("mcp:") || actor.starts_with("prefetch:"))
}
pub(super) fn fingerprint(provider: &str, account: &str, pass: &str) -> [u8; 32] {
    mote::hash::sha256(format!("{provider}\0{account}\0{pass}").as_bytes())
}
impl Service {
    pub async fn new(auth: Rc<auth::Service>, encryption_key: &str) -> Result<Self> {
        let key = STANDARD
            .decode(encryption_key.replace(['\r', '\n'], ""))
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or(Error::Invalid("invalid mail encryption key"))?;
        let s = Self::init(auth, key);
        for worker in 0..5 {
            let service = s.clone();
            s.spawn(async move { Box::pin(service.worker(worker)).await });
        }
        Ok(s)
    }
    pub(super) fn init(auth: Rc<auth::Service>, key: [u8; 32]) -> Self {
        Self(Rc::new(Inner {
            auth,
            key,
            owners: Default::default(),
            push: Default::default(),
            jobs: Default::default(),
            stopped: Cell::new(false),
            stopping: Default::default(),
            tasks: Cell::new(0),
            drain: Default::default(),
            prefetch: Default::default(),
            queued: Default::default(),
        }))
    }
    pub fn auth(&self) -> &auth::Service {
        &self.0.auth
    }
    pub fn key(&self) -> &[u8; 32] {
        &self.0.key
    }
    pub fn configure_push(&self, subject: &str) {
        self.0.push.replace(Some(subject.into()));
    }
    pub fn push_subject(&self) -> String {
        self.0.push.borrow().clone().unwrap_or_default()
    }
    pub fn wake_jobs(&self) {
        self.0.jobs.notify()
    }
    pub fn stopped(&self) -> bool {
        self.0.stopped.get()
    }
    pub fn is_active(&self, scope: &str) -> bool {
        self.0.owners.borrow().get(scope).is_some_and(|s| {
            s.viewers.get() > 0 || s.active.get().is_some_and(|t| t.elapsed() < 60 * SECOND)
        })
    }
    pub fn watch(&self, scope: &str) -> Result<Watch> {
        let s = self.state(scope)?;
        s.touch();
        s.viewers.set(s.viewers.get() + 1);
        Ok(Watch(s))
    }
    pub fn changed(&self, scope: &str) -> Arc<mote::rt::Topic> {
        store::changed(scope)
    }
    pub(super) fn state(&self, scope: &str) -> Result<Rc<State>> {
        if self.stopped() {
            return Err(Error::Stopped);
        }
        let mut owners = self.0.owners.borrow_mut();
        if let Some(s) = owners.get(scope) {
            return Ok(s.clone());
        }
        if owners.len() >= 4096 {
            owners.retain(|_, s| {
                Rc::strong_count(s) > 1
                    || s.monitor.borrow().is_some()
                    || s.slots
                        .iter()
                        .any(|l| Rc::strong_count(l) > 1 || l.cached.borrow().is_some())
            });
            if owners.len() >= 4096 {
                return Err(Error::Busy);
            }
        }
        Ok(owners.entry(scope.into()).or_default().clone())
    }
    pub(super) fn spawn(&self, work: impl Future<Output = ()> + 'static) {
        struct Task(Service);
        impl Drop for Task {
            fn drop(&mut self) {
                let s = &self.0;
                s.0.tasks.set(s.0.tasks.get() - 1);
                s.0.drain.notify();
            }
        }
        let task = Task(self.clone());
        self.0.tasks.set(self.0.tasks.get() + 1);
        let work = Box::pin(work);
        rt::spawn(async move {
            let s = &task.0;
            let _ = s.0.stopping.guard(|| s.stopped(), work).await;
        });
    }
    pub async fn close(&self) -> Result<()> {
        self.0.stopped.set(true);
        self.0.stopping.notify();
        let owners = self.0.owners.take();
        for o in owners.values() {
            o.retire()
        }
        rt::timeout(35 * SECOND, async {
            self.0.drain.until(|| self.0.tasks.get() == 0).await;
            for o in owners.values() {
                o.close().await?
            }
            Ok(())
        })
        .await?
    }
    pub async fn validate(
        &self,
        scope: &str,
        provider: &str,
        address: &str,
        password: &str,
    ) -> Result<()> {
        let state = self.0.owners.borrow().get(scope).cloned();
        if let Some(s) = state {
            s.close().await?
        }
        let mut c =
            imap::Client::connect(provider.try_into()?, address, password, imap::Mode::Command)
                .await?;
        let list = c.list_folders().await;
        let closed = c.close().await;
        list?;
        closed?;
        Ok(())
    }
    pub async fn invalidate(&self, scope: &str, disconnect: bool) -> Result<()> {
        let old = self.0.owners.borrow_mut().remove(scope);
        if let Some(s) = old {
            s.retire();
            let monitor = s.monitor.take();
            if let Some(m) = monitor {
                m.finished().await;
            }
            s.close().await?
        }
        self.0
            .prefetch
            .borrow_mut()
            .retain(|(owner, _)| owner != scope);
        if !disconnect {
            return rt::timeout(10 * SECOND, self.start(scope)).await?;
        }
        let mut writer = store::write(scope).await;
        writer.unlink(&mut *pg::get().await?).await?;
        Ok(())
    }
    pub async fn account(&self, scope: &str) -> Result<String> {
        Ok(self.auth().mailbox_credentials(scope).await?.1)
    }
    pub async fn mailbox(&self, scope: &str, actor: &str) -> Result<Mailbox> {
        let m = self.ensure(scope).await?;
        if actor.starts_with("mcp:") {
            self.state(scope)?.touch()
        }
        Ok(Mailbox {
            s: self.clone(),
            owner: scope.into(),
            account: m.account.clone(),
            actor: actor.into(),
            tx_id: String::new(),
        })
    }
    pub async fn owner_work<T>(
        &self,
        scope: &str,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let s = self.state(scope)?;
        s.stop
            .guard(
                || s.retired.get(),
                self.auth()
                    .watch_access(auth::mailbox_owner(scope), Box::pin(work)),
            )
            .await?
            .map_err(|_| Error::AccessPaused)?
    }
    pub async fn acquire(&self, scope: &str, actor: &str) -> Result<Lease> {
        let s = self.state(scope)?;
        let slot = s.slots[lane(actor)].clone();
        s.stop
            .guard(|| s.retired.get(), async {
                let permit = slot.gate.enter().await?;
                let (provider, address, password) = self.auth().mailbox_credentials(scope).await?;
                let fp = fingerprint(&provider, &address, &password);
                let mut old = slot.cached.take();
                if let Some(c) = &mut old
                    && (slot.fingerprint.get() != fp || c.mail.closed())
                {
                    let _ = c.mail.close().await;
                    old = None;
                }
                let c = if let Some(c) = old {
                    c
                } else {
                    let mail = imap::Client::connect(
                        provider.as_str().try_into()?,
                        &address,
                        &password,
                        imap::Mode::Command,
                    )
                    .await?;
                    let sender = smtp::Client::new(&provider, address.clone(), password)?;
                    slot.fingerprint.set(fp);
                    Box::new(Connection {
                        mail,
                        sender,
                        address,
                    })
                };
                Ok(Lease {
                    slot,
                    connection: Some(c),
                    _permit: permit,
                })
            })
            .await?
    }
    pub async fn acquire_bulk(&self, scope: &str) -> Result<Lease> {
        self.acquire(scope, "prefetch:").await
    }
    async fn keep_sessions(&self) {
        let mut owners: Vec<_> = self
            .0
            .owners
            .borrow()
            .iter()
            .map(|(k, s)| (k.clone(), s.clone()))
            .collect();
        owners.sort_by_key(|(scope, _)| !self.is_active(scope));
        for (scope, s) in owners {
            for slot in &s.slots {
                if slot.cached.borrow().is_none() || !slot.gate.0.borrow().is_empty() {
                    continue;
                }
                let _ = rt::timeout(
                    20 * SECOND,
                    self.owner_work(&scope, async {
                        if !slot.gate.0.borrow().is_empty() {
                            return Ok(());
                        }
                        let _permit = slot.gate.enter().await?;
                        let old = slot.cached.take();
                        if let Some(mut c) = old {
                            if c.mail.keep_alive().await.is_ok() {
                                slot.cached.replace(Some(c));
                            } else {
                                let _ = c.mail.close().await;
                            }
                        }
                        Ok(())
                    }),
                )
                .await;
            }
        }
    }
    async fn worker(&self, kind: u8) {
        if kind == 0 {
            return Box::pin(self.run_prefetch()).await;
        }
        let interval = match kind {
            1 => SECOND / 4,
            4 => 60 * SECOND,
            _ => SECOND,
        };
        let mut next = Instant::now() + interval;
        loop {
            let delay = next.saturating_duration_since(Instant::now());
            if kind == 4 {
                rt::sleep(delay).await
            } else {
                let epoch = self.0.jobs.1.get();
                let _ =
                    rt::timeout(delay, self.0.jobs.until(|| self.0.jobs.1.get() != epoch)).await;
            }
            next = Instant::now() + interval;
            match kind {
                1 => {
                    if Box::pin(self.run_rule_application()).await.is_ok() {
                        let _ = Box::pin(self.run_rule_job()).await;
                    }
                }
                2 => {
                    if self.0.push.borrow().is_some() {
                        let _ = Box::pin(self.run_push()).await;
                    }
                }
                3 => {
                    let _ = Box::pin(self.run_rename()).await;
                    let _ = Box::pin(self.deliver_next()).await;
                    let _ = Box::pin(self.run_move()).await;
                }
                _ => {
                    if let Ok(mut db) = pg::get().await {
                        let _ = store::sweep(&mut db).await;
                    }
                    let _ = Box::pin(self.clean_outbox()).await;
                    Box::pin(self.keep_sessions()).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_scope_interactive_and_bulk_are_isolated() {
        assert_ne!(
            fingerprint("gmail", "a", "p"),
            fingerprint("icloud", "a", "p")
        );
        assert_ne!(
            fingerprint("gmail", "a", "p"),
            fingerprint("gmail", "a", "q")
        );
        rt::run(async {
            let state = State::default();
            let bulk = &state.slots[lane("mcp:agent")].gate;
            let _held = bulk.enter().await.unwrap();
            let web = state.slots[lane("web")].gate.enter().await.unwrap();
            assert!(
                rt::timeout(
                    Duration::from_millis(5),
                    state.slots[lane("prefetch:browser")].gate.enter()
                )
                .await
                .is_err()
            );
            assert_eq!(bulk.0.borrow().len(), 1);
            drop(web);
            drop(_held);
            assert!(bulk.0.borrow().is_empty());
            rt::stop();
        })
        .unwrap();
    }
    #[test]
    fn invalidation_cancels_nested_waits_and_drains_workers() {
        rt::run(async {
            let key = STANDARD.encode([0; 32]);
            let auth = Rc::new(auth::Service::new("https://mail.example.test", &key).unwrap());
            let s = Service::new(auth, &key).await.unwrap();
            let scope = "owner\nid";
            let watch = s.watch(scope).unwrap();
            assert!(s.is_active(scope));
            assert!(!s.is_active("owner"));
            drop(watch);
            let state = s.state(scope).unwrap();
            let stop = state.clone();
            rt::spawn(async move {
                rt::sleep(Duration::from_millis(5)).await;
                stop.retire()
            });
            let cancelled = s
                .owner_work(scope, async {
                    let _ = state.stop.guard(|| false, async {}).await;
                    std::future::pending::<Result<()>>().await
                })
                .await;
            assert!(matches!(cancelled, Err(Error::Stopped)));
            assert!(state.stop.0.borrow().is_empty());
            for _ in 0..50 {
                s.queue_prefetch(scope, "a")
            }
            assert_eq!(s.0.prefetch.borrow().len(), 16);
            s.close().await.unwrap();
            assert!(s.stopped());
            assert_eq!(s.0.tasks.get(), 0);
            assert!(s.watch(scope).is_err());
            rt::stop();
        })
        .unwrap()
    }
}
