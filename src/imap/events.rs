use super::*;
use std::{future::poll_fn, task::Poll};

#[derive(Debug, PartialEq, Eq)]
pub enum EventKind {
    Overflow,
    Mailbox,
    Expunge,
    Fetch,
    Vanished,
}
#[derive(Debug)]
pub struct SyncEvent {
    pub kind: EventKind,
    pub folder: String,
    pub earlier: bool,
    ranges: Vec<(u32, u32)>,
}
impl SyncEvent {
    pub fn has_uid(&self, uid: u32) -> bool {
        let i = self.ranges.partition_point(|&(a, _)| a <= uid);
        i > 0 && self.ranges[i - 1].1 >= uid
    }
    pub fn numbers(&self) -> Option<Vec<u32>> {
        expand(&self.ranges).ok()
    }
}
pub(super) fn ranges(s: &str) -> Result<Vec<(u32, u32)>> {
    let mut out = Vec::new();
    for r in s.split(',') {
        if out.len() >= 65536 {
            return Err(Error::Limit("UID ranges"));
        }
        let (a, b) = r.split_once(':').unwrap_or((r, r));
        let a = parse_uid(a)?;
        let b = parse_uid(b)?;
        out.push((a.min(b), a.max(b)));
    }
    out.sort_unstable();
    out.dedup_by(|next, prev| {
        if next.0 > prev.1.saturating_add(1) {
            return false;
        }
        prev.1 = prev.1.max(next.1);
        true
    });
    Ok(out)
}
pub(super) fn expand(ranges: &[(u32, u32)]) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    for &(a, b) in ranges {
        if out.len() + (b - a) as usize >= MAX_UIDS {
            return Err(Error::Limit("UIDs"));
        }
        out.extend(a..=b);
    }
    Ok(out)
}
impl<W: Wire> Client<W> {
    pub fn pop_event(&mut self) -> Option<SyncEvent> {
        // Go has a separate one-slot wake channel; overflow never evicts a folder event.
        if std::mem::take(&mut self.overflow) {
            return Some(SyncEvent {
                kind: EventKind::Overflow,
                folder: "INBOX".into(),
                earlier: false,
                ranges: Vec::new(),
            });
        }
        self.events.pop_front()
    }
    pub(super) fn unsolicited(&mut self, row: &Row, command: &str) -> Result<()> {
        // A new generation announced while selected invalidates every UID read before it.
        if row.kind == "OK"
            && !matches!(command, "SELECT" | "EXAMINE")
            && let [key, value, ..] = row.data.as_slice()
            && key.is("UIDVALIDITY")
        {
            self.selected.uid_validity = value.number().unwrap_or(0);
        }
        if self.mode != Mode::Sync {
            return Ok(());
        }
        let mut earlier = false;
        let mut set = Vec::new();
        let kind = match row.kind.as_str() {
            "EXISTS" | "FLAGS" if !matches!(command, "SELECT" | "EXAMINE") => EventKind::Mailbox,
            "EXPUNGE" => EventKind::Expunge,
            "VANISHED" => {
                let (uids, modifiers) = row
                    .data
                    .split_last()
                    .ok_or(Error::Protocol("missing VANISHED set"))?;
                if !modifiers.is_empty() {
                    if modifiers.len() != 1 || !matches!(modifiers[0].list(),[v] if v.is("EARLIER"))
                    {
                        return Err(Error::Protocol("invalid VANISHED modifier"));
                    }
                    earlier = true;
                }
                set = ranges(uids.text())?;
                EventKind::Vanished
            }
            "FETCH" if command != "UID FETCH" => {
                if let Ok(uid) = field(row.fields(), "UID").number::<u32>()
                    && uid != 0
                {
                    set.push((uid, uid));
                }
                EventKind::Fetch
            }
            _ => return Ok(()),
        };
        if self.events.len() == 64 {
            self.overflow = true;
        } else {
            self.events.push_back(SyncEvent {
                kind,
                folder: self.selected.name.clone(),
                earlier,
                ranges: set,
            });
        }
        Ok(())
    }

    /// None means poll all folders or service a local wake. Pass a borrowed, pinned
    /// notification future to interrupt IDLE without cancelling the command itself.
    pub async fn idle_until(
        &mut self,
        wait: Duration,
        wake: impl Future<Output = ()>,
    ) -> Result<Option<SyncEvent>> {
        if self.closed() {
            return Err(Error::Closed);
        }
        if let Some(event) = self.pop_event() {
            return Ok(Some(event));
        }
        let wait = wait.min(Duration::from_secs(30));
        if !self.can_idle() {
            let _ = rt::timeout(wait, wake).await;
            return Ok(None);
        }
        self.select("INBOX").await?;
        if let Some(event) = self.pop_event() {
            return Ok(Some(event));
        }
        let mut wire = self.wire.take().ok_or(Error::Closed)?;
        let tag = self.next_tag();
        let mut budget = 64usize << 20;
        let begin = async {
            wire.io.write(format!("{tag} IDLE\r\n").as_bytes()).await?;
            loop {
                let row = wire.row().await?;
                budget = budget
                    .checked_sub(row.size)
                    .ok_or(Error::Limit("IDLE response"))?;
                if row.tag == "+" {
                    return Ok(true);
                }
                if row.tag == tag && matches!(row.kind.as_str(), "NO" | "BAD") {
                    return Ok(false);
                }
                if row.tag != "*" || row.kind == "BYE" {
                    return Err(Error::Closed);
                }
                self.unsolicited(&row, "IDLE")?;
            }
        };
        if !rt::timeout(Duration::from_secs(20), begin)
            .await
            .map_err(|_| Error::Timeout("IDLE".into(), 20))??
        {
            self.wire = Some(wire);
            self.idle_rejected = true;
            if let Some(event) = self.pop_event() {
                return Ok(Some(event));
            }
            let _ = rt::timeout(wait, wake).await;
            return Ok(None);
        }
        // Do not race a partial parser against the timer. Any partial line in the
        // reader is completed with the rest of the replies after DONE.
        if self.events.is_empty() && !wire.buffered() {
            let mut wake = std::pin::pin!(wake);
            let mut input = std::pin::pin!(wire.fill());
            let ready = poll_fn(|cx| {
                if wake.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Ok(()));
                }
                input.as_mut().poll(cx)
            });
            if let Ok(result) = rt::timeout(wait, ready).await {
                result?;
            }
        }
        let finish = async {
            wire.io.write(b"DONE\r\n").await?;
            loop {
                let row = wire.row().await?;
                budget = budget
                    .checked_sub(row.size)
                    .ok_or(Error::Limit("IDLE response"))?;
                if row.tag == tag && row.kind == "OK" {
                    return Ok(());
                }
                if row.tag != "*" || row.kind == "BYE" {
                    return Err(Error::Closed);
                }
                self.unsolicited(&row, "IDLE")?;
            }
        };
        rt::timeout(Duration::from_secs(20), finish)
            .await
            .map_err(|_| Error::Timeout("IDLE".into(), 20))??;
        self.wire = Some(wire);
        Ok(self.pop_event())
    }
}
