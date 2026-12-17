//! FIFO allocation for pool misses. Only the session keeps the queue alive.
use crate::{admin::SessionStats, transport::Stream};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};

struct Pending {
    stream: oneshot::Sender<Stream>,
    deadline: Instant,
}

struct State {
    pending: BTreeMap<u64, Pending>,
    stats: Arc<SessionStats>,
}

pub(crate) struct Queue {
    state: Arc<Mutex<State>>,
    next: u64,
}

// Held by the requester, including while its wakeup is still in the channel.
// Dropping it on withdrawal or timeout removes that exact waiter immediately.
pub(crate) struct Ticket {
    state: Weak<Mutex<State>>,
    id: u64,
    pub(super) deadline: Instant,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else { return };
        let mut state = state.lock().unwrap();
        if let Some(entry) = state.pending.remove(&self.id) {
            state.stats.wait_abandoned(Instant::now() >= entry.deadline);
        }
    }
}

impl Queue {
    pub(crate) fn new(stats: Arc<SessionStats>) -> Self {
        let state = State { pending: BTreeMap::new(), stats };
        Self { state: Arc::new(Mutex::new(state)), next: 0 }
    }

    pub(crate) fn enqueue(&mut self, stream: oneshot::Sender<Stream>, wait: Duration) -> Ticket {
        // Config loading already bounds the positive seconds to a Go duration.
        let now = Instant::now();
        let deadline = now.checked_add(wait).unwrap_or(now);
        let id = self.next;
        self.next += 1;
        let mut state = self.state.lock().unwrap();
        state.pending.insert(id, Pending { stream, deadline });
        state.stats.miss();
        Ticket { state: Arc::downgrade(&self.state), id, deadline }
    }

    // The requesting task might not yet have polled its timeout. Check here
    // too, so late work is assigned to a live request or returned to idle.
    pub(crate) fn offer(&mut self, mut stream: Stream) -> Option<Stream> {
        loop {
            let (entry, stats) = {
                let mut state = self.state.lock().unwrap();
                let Some((_, entry)) = state.pending.pop_first() else { return Some(stream) };
                (entry, state.stats.clone())
            };
            if Instant::now() >= entry.deadline {
                stats.wait_abandoned(true);
                continue;
            }
            match entry.stream.send(stream) {
                Ok(()) => {
                    stats.wait_fulfilled();
                    return None;
                }
                Err(unused) => {
                    stats.wait_abandoned(false);
                    stream = unused;
                }
            }
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        let pending = std::mem::take(&mut state.pending);
        let now = Instant::now();
        for entry in pending.values() {
            state.stats.wait_abandoned(now >= entry.deadline);
        }
        drop(state);
        drop(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frp_wire::websocket::BoxedIo;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    fn stream() -> Stream {
        let io: BoxedIo = Box::new(tokio::io::duplex(64).0);
        Stream::Right(io.compat())
    }

    fn request(queue: &mut Queue, seconds: u64) -> (Ticket, oneshot::Receiver<Stream>) {
        let (tx, rx) = oneshot::channel();
        (queue.enqueue(tx, Duration::from_secs(seconds)), rx)
    }

    #[tokio::test(start_paused = true)]
    async fn expired_waiter_cannot_claim_work_before_its_task_resumes() {
        let stats = Arc::new(SessionStats::default());
        let mut queue = Queue::new(stats.clone());
        let (late, expired) = request(&mut queue, 2);
        tokio::time::advance(Duration::from_secs(1)).await;
        let (next, live) = request(&mut queue, 2);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(queue.offer(stream()).is_none());
        assert!(expired.await.is_err());
        assert!(live.await.is_ok());
        drop((late, next));
        assert_eq!(stats.work_waits(), [0, 1, 1, 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn withdrawal_removes_only_its_own_position_without_another_arrival() {
        let stats = Arc::new(SessionStats::default());
        let mut queue = Queue::new(stats.clone());
        let (first, one) = request(&mut queue, 5);
        let (cancelled, two) = request(&mut queue, 5);
        let (third, mut three) = request(&mut queue, 5);
        drop(cancelled);
        assert_eq!(queue.state.lock().unwrap().pending.len(), 2);
        assert!(two.await.is_err());
        assert_eq!(stats.work_waits(), [2, 0, 0, 1]);
        assert!(queue.offer(stream()).is_none());
        assert!(one.await.is_ok());
        assert!(futures::poll!(&mut three).is_pending());
        assert!(queue.offer(stream()).is_none());
        assert!(three.await.is_ok());
        drop((first, third));
        assert_eq!(stats.work_waits(), [0, 2, 0, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn late_or_cancelled_work_is_returned_to_idle_without_double_counting() {
        let stats = Arc::new(SessionStats::default());
        let mut queue = Queue::new(stats.clone());
        let (expired, late) = request(&mut queue, 0);
        let (cancelled, receiver) = request(&mut queue, 5);
        drop(receiver);
        assert!(queue.offer(stream()).is_some());
        assert!(late.await.is_err());
        drop((expired, cancelled));
        assert_eq!(stats.work_waits(), [0, 0, 1, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn session_replacement_releases_old_waiters_and_isolates_new_ones() {
        let stats = Arc::new(SessionStats::default());
        let mut old = Queue::new(stats.clone());
        let (ticket, receiver) = request(&mut old, 60);
        drop(old);
        assert!(receiver.await.is_err());
        assert_eq!(stats.work_waits(), [0, 0, 0, 1]);
        let fresh = Arc::new(SessionStats::default());
        let mut new = Queue::new(fresh.clone());
        let (next, rx) = request(&mut new, 10);
        drop(ticket);
        assert_eq!(fresh.work_waits(), [1, 0, 0, 0]);
        tokio::time::advance(Duration::from_secs(10)).await;
        drop(next);
        assert!(rx.await.is_err());
        assert!(new.state.lock().unwrap().pending.is_empty());
        assert_eq!(fresh.work_waits(), [0, 0, 1, 0]);
    }
}
