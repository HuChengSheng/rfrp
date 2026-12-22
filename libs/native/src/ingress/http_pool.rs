//! An idle queue belongs to one published registration and policy. A borrower
//! holds only a weak reference so retirement cannot resurrect an old queue.
use super::{http::Upstream, Sender, Table};
use hyper::header::HeaderValue;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

const CAPACITY: usize = 32;
const IDLE: Duration = Duration::from_secs(10);

struct Idle {
    since: Instant,
    work: Upstream,
    _permit: OwnedSemaphorePermit,
}

#[derive(Default)]
pub(super) struct Pool(Mutex<VecDeque<Idle>>);

impl Pool {
    pub fn put(&self, work: Upstream, permit: OwnedSemaphorePermit) {
        let mut queue = self.0.lock().unwrap();
        if queue.len() < CAPACITY {
            queue.push_back(Idle { since: Instant::now(), work, _permit: permit });
        }
    }

    pub fn take(
        &self,
        table: &Arc<Table>,
        rule: usize,
        registration: &Sender,
        host: &HeaderValue,
    ) -> Option<Upstream> {
        let mut queue = self.0.lock().unwrap();
        let index = queue.iter().rposition(|idle| {
            idle.since.elapsed() < IDLE && idle.work.matches(table, rule, registration, host)
        })?;
        queue.remove(index).map(|idle| idle.work)
    }

    pub fn evict(&self) -> bool {
        let work = self.0.lock().unwrap().pop_front();
        work.is_some()
    }

    pub fn expire(&self) {
        let mut queue = self.0.lock().unwrap();
        if queue.is_empty() { return; }
        let mut retired = Vec::new();
        for i in (0..queue.len()).rev() {
            if queue[i].since.elapsed() >= IDLE || queue[i].work.closed() {
                retired.push(queue.remove(i).unwrap());
            }
        }
        drop(queue);
        drop(retired);
    }
}
