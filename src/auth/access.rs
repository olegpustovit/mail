use super::*;
use std::{
    future::poll_fn,
    pin::pin,
    task::{Poll, Waker},
};

// Only the same key waits. No blocking lock or database connection spans an HTTP request.
#[derive(Default)]
pub(super) struct Gates(Mutex<HashMap<String, Vec<Waker>>>);
struct Gate<'a> {
    gates: &'a Gates,
    key: &'a str,
    waiting: Option<Waker>,
}
impl Gates {
    pub async fn acquire<'a>(&'a self, key: &'a str) -> impl Drop + 'a {
        let mut guard = Gate {
            gates: self,
            key,
            waiting: None,
        };
        poll_fn(|cx| {
            let mut gates = self.0.lock().unwrap();
            if let Some(waiters) = gates.get_mut(key) {
                if !waiters.iter().any(|w| w.will_wake(cx.waker())) {
                    waiters.push(cx.waker().clone())
                }
                guard.waiting = Some(cx.waker().clone());
                Poll::Pending
            } else {
                gates.insert(key.into(), Vec::new());
                guard.waiting = None;
                Poll::Ready(())
            }
        })
        .await;
        guard
    }
}
impl Drop for Gate<'_> {
    fn drop(&mut self) {
        let mut gates = self.gates.0.lock().unwrap();
        if let Some(w) = &self.waiting {
            if let Some(waiters) = gates.get_mut(self.key) {
                waiters.retain(|v| !v.will_wake(w))
            }
        } else if let Some(waiters) = gates.remove(self.key) {
            drop(gates);
            for w in waiters {
                w.wake()
            }
        }
    }
}

const CHECK: Duration = Duration::from_secs(2);
const WATCH: Duration = Duration::from_secs(25);
async fn bounded<T>(task: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    rt::timeout(CHECK, Box::pin(task))
        .await
        .map_err(|_| Error::AccessUnavailable)?
}
fn decision(body: &[u8], subject: &str, client_id: &str) -> Result<Duration, Error> {
    let bad = || Error::AccessUnavailable;
    let obj = Object::read(body).ok_or_else(bad)?;
    let ttl = obj
        .int("lease_seconds")
        .filter(|n| (0..=60).contains(n))
        .ok_or_else(bad)?;
    if obj.text("subject") != Some(subject)
        || obj.text("client_id") != Some(client_id)
        || obj.int("policy_revision").unwrap_or(0) < 1
    {
        return Err(bad());
    }
    match (obj.boolean("allowed"), obj.text("reason_code")) {
        (Some(true), Some("group_grant" | "user_allow")) => Ok(Duration::from_secs(ttl as u64)),
        (
            Some(false),
            Some(
                "user_block" | "no_grant" | "user_disabled" | "app_disabled" | "email_not_eligible"
                | "unknown_user" | "unknown_app",
            ),
        ) => Err(Error::AccessDenied),
        _ => Err(bad()),
    }
}
impl Service {
    pub fn access_enabled(&self) -> bool {
        self.id.as_ref().is_some_and(|id| id.cfg.access_enabled)
    }
    pub async fn subject(&self, owner: &str) -> Result<String, Error> {
        if !allowed(owner) {
            return Err(Error::AccessDenied);
        }
        let mut sub = String::new();
        let mut db = pg::get().await.map_err(|_| Error::AccessUnavailable)?;
        sql::subject(&mut db, owner, |r| sub = r.subject.into())
            .await
            .map_err(|_| Error::AccessUnavailable)?;
        if sub.is_empty() {
            Err(Error::AccessDenied)
        } else {
            Ok(sub)
        }
    }
    pub(super) async fn check_subject(&self, subject: &str, fresh: bool) -> Result<(), Error> {
        let Some(id) = self.id.as_ref().filter(|v| v.cfg.access_enabled) else {
            return Ok(());
        };
        if subject.is_empty() {
            return Err(Error::AccessDenied);
        }
        if subject.len() > 128
            || !subject
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(Error::AccessUnavailable);
        }
        bounded(async {
            let _guard = self.checking.acquire(subject).await;
            if let Some(until) = self.leases.lock().unwrap().get(subject)
                && !fresh
                && Instant::now() < *until
            {
                return Ok(());
            }
            self.leases.lock().unwrap().remove(subject);
            let start = Instant::now();
            let body = id
                .access_check(subject)
                .await
                .ok_or(Error::AccessUnavailable)?;
            let ttl = decision(&body, subject, &id.cfg.client_id)?;
            if !ttl.is_zero() {
                let until = start + ttl;
                if Instant::now() >= until {
                    return Err(Error::AccessUnavailable);
                }
                let mut leases = self.leases.lock().unwrap();
                if leases.len() >= 1024 {
                    leases.clear()
                }
                leases.insert(subject.into(), until);
            }
            Ok(())
        })
        .await
    }
    async fn checked_subject(
        &self,
        owner: &str,
        expected: Option<&str>,
        fresh: bool,
    ) -> Result<String, Error> {
        bounded(async {
            if expected == Some("") {
                return Err(Error::AccessDenied);
            }
            let sub = self.subject(owner).await?;
            if expected.is_some_and(|v| v != sub) {
                return Err(Error::AccessDenied);
            }
            self.check_subject(&sub, fresh).await?;
            Ok(sub)
        })
        .await
    }
    pub(super) async fn check_record(&self, r: &Record, fresh: bool) -> Result<(), Error> {
        if self.access_enabled() {
            self.checked_subject(&r.email, Some(&r.subject), fresh)
                .await?;
        }
        Ok(())
    }
    pub async fn check_owner(&self, owner: &str, fresh: bool) -> Result<(), Error> {
        if self.access_enabled() {
            self.checked_subject(owner, None, fresh).await?;
        }
        Ok(())
    }
    /// Wrap the entire operation (including a stream's body). Revocation drops work,
    /// even while it is idle, and dropping this future releases the watch immediately.
    pub async fn watch_access<T>(
        &self,
        owner: &str,
        work: impl Future<Output = T>,
    ) -> Result<T, Error> {
        if !self.access_enabled() {
            return Ok(work.await);
        }
        let sub = self.checked_subject(owner, None, true).await?;
        watch(
            WATCH,
            async || {
                self.checked_subject(owner, Some(&sub), true)
                    .await
                    .map(|_| ())
            },
            work,
        )
        .await
    }
}
async fn watch<T>(
    period: Duration,
    check: impl AsyncFn() -> Result<(), Error>,
    work: impl Future<Output = T>,
) -> Result<T, Error> {
    let mut timer = pin!(async {
        let mut next = Instant::now() + period;
        loop {
            rt::sleep(next.saturating_duration_since(Instant::now())).await;
            if let Err(e) = check().await {
                return e;
            }
            next += period;
        }
    });
    let mut work = pin!(work);
    poll_fn(|cx| {
        if let Poll::Ready(e) = timer.as_mut().poll(cx) {
            return Poll::Ready(Err(e));
        }
        work.as_mut().poll(cx).map(Ok)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_watch_stops_and_drops_work() {
        assert_eq!(WATCH + CHECK, Duration::from_secs(27));
        rt::run(async {
            for e in [Error::AccessDenied, Error::AccessUnavailable] {
                let answer = watch(
                    Duration::from_millis(5),
                    async || {
                        Err(if matches!(e, Error::AccessDenied) {
                            Error::AccessDenied
                        } else {
                            Error::AccessUnavailable
                        })
                    },
                    std::future::pending::<()>(),
                )
                .await;
                assert_eq!(answer.unwrap_err().to_string(), e.to_string());
            }
            assert_eq!(
                watch(WATCH, async || panic!(), async { 1 }).await.unwrap(),
                1
            );
            rt::stop();
        })
        .unwrap();
    }
}

#[cfg(test)]
#[test]
#[ignore = "T_SLOW=1: observe the production idle timer and blocked decision timeout"]
fn idle_blocked_check_production_deadline() {
    rt::run(async {
        let start = Instant::now();
        let result = watch(
            WATCH,
            async || bounded(std::future::pending()).await,
            std::future::pending::<()>(),
        )
        .await;
        let elapsed = start.elapsed();
        assert!(matches!(result, Err(Error::AccessUnavailable)));
        assert!(
            elapsed >= WATCH + CHECK - Duration::from_millis(100)
                && elapsed < WATCH + CHECK + Duration::from_secs(1),
            "{elapsed:?}"
        );
        rt::stop();
    })
    .unwrap()
}
