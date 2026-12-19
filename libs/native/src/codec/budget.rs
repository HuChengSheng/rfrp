//! Shared UDP queue accounting. A packet and a source each own their quota
//! until dequeued or released, even on cancellation.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, rename_all(deserialize = "camelCase"), deny_unknown_fields)]
pub struct Limits {
    pub(crate) max_sources: Option<usize>,
    pub(crate) max_queued_packets: Option<usize>,
    pub(crate) max_queued_bytes: Option<usize>,
}

impl Limits {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_sources.is_none_or(|n| (1..=65536).contains(&n)),
            "rfrpDatagramLimits.maxSources must be between 1 and 65536"
        );
        ensure!(
            self.max_queued_packets
                .is_none_or(|n| (1..=1048576).contains(&n)),
            "rfrpDatagramLimits.maxQueuedPackets must be between 1 and 1048576"
        );
        ensure!(
            self.max_queued_bytes
                .is_none_or(|n| (1..=1073741824).contains(&n)),
            "rfrpDatagramLimits.maxQueuedBytes must be between 1 and 1073741824"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct Usage {
    #[serde(flatten)]
    limits: Limits,
    active_sources: usize,
    queued_packets: usize,
    queued_bytes: usize,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Drops {
    proxy_sources: u64,
    session_sources: u64,
    proxy_packets: u64,
    session_packets: u64,
    proxy_bytes: u64,
    session_bytes: u64,
    stream_sources: u64,
    queue_full: u64,
    request_too_large: u64,
    reply_too_large: u64,
    invalid_source: u64,
    backend_error: u64,
}

#[derive(Default)]
struct Inner {
    usage: Usage,
    drops: Drops,
    dropped_packets: u64,
}

pub struct Account(Mutex<Inner>);

impl Account {
    pub fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Inner {
            usage: Usage {
                limits,
                ..Default::default()
            },
            ..Default::default()
        })))
    }
}

pub struct Budget {
    proxy: Arc<Account>,
    session: Arc<Account>,
}

#[derive(Clone, Copy)]
enum Resource {
    Source,
    Packet(usize),
}

pub struct Lease {
    budget: Arc<Budget>,
    resource: Resource,
}

pub struct Queued<T>(T, Lease);

impl<T> Queued<T> {
    pub fn take(self) -> T {
        drop(self.1);
        self.0
    }
}

#[derive(Clone, Copy)]
pub enum DropReason {
    StreamSources,
    QueueFull,
    RequestTooLarge,
    ReplyTooLarge,
    InvalidSource,
    BackendError,
}

impl Budget {
    pub fn new(session: Arc<Account>, limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            proxy: Account::new(limits),
            session,
        })
    }

    pub fn update(&self, limits: Limits) {
        self.proxy.0.lock().unwrap().usage.limits = limits;
    }

    pub fn snapshot(&self) -> Value {
        let (usage, drops, total, session) = {
            let proxy = self.proxy.0.lock().unwrap();
            let session = self.session.0.lock().unwrap();
            (
                proxy.usage,
                proxy.drops,
                proxy.dropped_packets,
                session.usage,
            )
        };
        json!({"proxy":usage, "session":session, "drops":drops, "dropped_packets":total})
    }

    pub fn discard(&self, reason: DropReason) {
        let mut proxy = self.proxy.0.lock().unwrap();
        let drops = &mut proxy.drops;
        let counter = match reason {
            DropReason::StreamSources => &mut drops.stream_sources,
            DropReason::QueueFull => &mut drops.queue_full,
            DropReason::RequestTooLarge => &mut drops.request_too_large,
            DropReason::ReplyTooLarge => &mut drops.reply_too_large,
            DropReason::InvalidSource => &mut drops.invalid_source,
            DropReason::BackendError => &mut drops.backend_error,
        };
        *counter = counter.saturating_add(1);
        proxy.dropped_packets = proxy.dropped_packets.saturating_add(1);
    }

    pub fn source(self: &Arc<Self>) -> Option<Lease> {
        self.reserve(Resource::Source)
    }

    pub fn queue_with<T>(
        self: &Arc<Self>,
        size: usize,
        build: impl FnOnce() -> T,
    ) -> Option<Queued<T>> {
        let slot = self.reserve(Resource::Packet(size))?;
        Some(Queued(build(), slot))
    }

    pub(super) fn packet(self: &Arc<Self>, size: usize) -> Option<Lease> {
        self.reserve(Resource::Packet(size))
    }

    fn reserve(self: &Arc<Self>, resource: Resource) -> Option<Lease> {
        // Both counters change together. Always lock proxy before session.
        // No locks are held across socket operations, polling or task joins.
        let mut proxy = self.proxy.0.lock().unwrap();
        let mut session = self.session.0.lock().unwrap();
        for (local, usage) in [(true, proxy.usage), (false, session.usage)] {
            let limits = usage.limits;
            let drops = &mut proxy.drops;
            let count = match resource {
                Resource::Source
                    if limits
                        .max_sources
                        .is_some_and(|n| usage.active_sources >= n) =>
                {
                    if local {
                        &mut drops.proxy_sources
                    } else {
                        &mut drops.session_sources
                    }
                }
                Resource::Packet(_)
                    if limits
                        .max_queued_packets
                        .is_some_and(|n| usage.queued_packets >= n) =>
                {
                    if local {
                        &mut drops.proxy_packets
                    } else {
                        &mut drops.session_packets
                    }
                }
                Resource::Packet(size)
                    if limits
                        .max_queued_bytes
                        .is_some_and(|n| usage.queued_bytes.saturating_add(size) > n) =>
                {
                    if local {
                        &mut drops.proxy_bytes
                    } else {
                        &mut drops.session_bytes
                    }
                }
                _ => continue,
            };
            *count = count.saturating_add(1);
            proxy.dropped_packets = proxy.dropped_packets.saturating_add(1);
            return None;
        }
        for usage in [&mut proxy.usage, &mut session.usage] {
            match resource {
                Resource::Source => usage.active_sources += 1,
                Resource::Packet(size) => {
                    usage.queued_packets += 1;
                    usage.queued_bytes += size;
                }
            }
        }
        Some(Lease {
            budget: self.clone(),
            resource,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut proxy = self.budget.proxy.0.lock().unwrap();
        let mut session = self.budget.session.0.lock().unwrap();
        for usage in [&mut proxy.usage, &mut session.usage] {
            match self.resource {
                Resource::Source => usage.active_sources -= 1,
                Resource::Packet(size) => {
                    usage.queued_packets -= 1;
                    usage.queued_bytes -= size;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudp_budget_rejects_whole_datagrams_and_returns_both_scopes() {
        let limits = Limits {
            max_sources: Some(2),
            max_queued_packets: Some(2),
            max_queued_bytes: Some(8),
        };
        let session = Account::new(limits);
        let a = Budget::new(
            session.clone(),
            Limits {
                max_sources: Some(1),
                max_queued_packets: Some(1),
                max_queued_bytes: Some(5),
            },
        );
        let b = Budget::new(session, Limits::default());
        let first = a.source().unwrap();
        let second = b.source().unwrap();
        assert!(a.source().is_none() && b.source().is_none());
        assert!(a.queue_with(6, || panic!("oversize allocated")).is_none());
        let data = a.queue_with(5, || 42).unwrap();
        assert!(a.queue_with(0, || ()).is_none() && b.queue_with(4, || ()).is_none());
        let empty = b.queue_with(0, || ()).unwrap();
        assert!(b.queue_with(0, || ()).is_none());
        assert_eq!(a.snapshot()["proxy"]["queued_bytes"], 5);
        assert_eq!(a.snapshot()["session"]["queued_packets"], 2);
        assert_eq!(a.snapshot()["drops"]["proxy_packets"], 1);
        assert_eq!(b.snapshot()["drops"]["session_bytes"], 1);
        assert_eq!(b.snapshot()["drops"]["session_packets"], 1);
        assert_eq!(data.take(), 42);
        drop((empty, first, second));
        let counters = b.snapshot();
        for key in ["queued_bytes", "queued_packets", "active_sources"] {
            assert_eq!(counters["session"][key], 0);
        }
        assert_eq!(counters["dropped_packets"], 3);
    }
}
