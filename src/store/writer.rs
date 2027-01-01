//! FIFO owner mutex shared by all loops. Dropping even a waiting future
//! removes its ticket; no database session lock survives cancellation.
use std::{
    collections::{HashMap, VecDeque},
    future::poll_fn,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Poll, Waker},
};

type Queue = VecDeque<(u64, Waker)>;
static QUEUES: LazyLock<Mutex<HashMap<String, Queue>>> = LazyLock::new(Mutex::default);
static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Writer<'a> {
    pub(super) owner: &'a str,
    ticket: u64,
}

pub async fn write(owner: &str) -> Writer<'_> {
    let guard = Writer {
        owner,
        ticket: NEXT.fetch_add(1, Ordering::Relaxed),
    };
    poll_fn(|cx| {
        let mut queues = QUEUES.lock().unwrap();
        let queue = queues.entry(owner.to_owned()).or_default();
        if let Some((_, waker)) = queue.iter_mut().find(|(t, _)| *t == guard.ticket) {
            waker.clone_from(cx.waker());
        } else {
            queue.push_back((guard.ticket, cx.waker().clone()));
        }
        if queue[0].0 == guard.ticket {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    guard
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        let mut queues = QUEUES.lock().unwrap();
        let Some(queue) = queues.get_mut(self.owner) else {
            return;
        };
        let Some(index) = queue.iter().position(|(t, _)| *t == self.ticket) else {
            return;
        };
        queue.remove(index);
        if queue.is_empty() {
            queues.remove(self.owner);
        } else if index == 0 {
            let next = queue[0].1.clone();
            drop(queues);
            next.wake();
        }
    }
}

use mote::rt::Topic;
use std::sync::{Arc, Weak};
static WATCHES: LazyLock<Mutex<HashMap<String, Weak<Topic>>>> = LazyLock::new(Mutex::default);

pub fn changed(owner: &str) -> Arc<Topic> {
    let mut watches = WATCHES.lock().unwrap();
    if let Some(topic) = watches.get(owner).and_then(Weak::upgrade) {
        return topic;
    }
    watches.retain(|_, v| v.strong_count() != 0);
    let topic = Arc::new(Topic::new());
    watches.insert(owner.into(), Arc::downgrade(&topic));
    topic
}
pub(super) fn notify(owner: &str) {
    let topic = WATCHES.lock().unwrap().get(owner).and_then(Weak::upgrade);
    if let Some(topic) = topic {
        topic.publish(b"")
    }
}
