//! Unreliable packets are scoped to a live public UDP work stream.
//! The connection supplies authentication and unique, non-recycled stream IDs.
//! No packet can open a socket, select a destination or extend another login.
use super::Tunnel;
use hyper::body::Bytes;
use portable_atomic::AtomicU64;
use std::{
    collections::HashMap,
    sync::{atomic::Ordering::Relaxed, Mutex},
};
use tokio::sync::mpsc;

pub(crate) const TAG: usize = 8;
const MAX_PAYLOAD: usize = 1200;
const DEPTH: usize = 16;

#[derive(Default)]
pub(crate) struct Counters {
    sent: AtomicU64,
    received: AtomicU64,
    rejected: AtomicU64,
    reliable: AtomicU64,
}

impl Counters {
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "sent": self.sent.load(Relaxed), "received": self.received.load(Relaxed),
            "dropped": self.rejected.load(Relaxed), "stream_packets": self.reliable.load(Relaxed),
        })
    }
}

#[derive(Default)]
pub(super) struct Routes(Mutex<HashMap<u64, mpsc::Sender<Bytes>>>);

impl Routes {
    pub(super) fn subscribe(&self, tunnel: &Tunnel, id: u64) -> Option<Flow> {
        if id == 0 || tunnel.conn.max_datagram_size().is_none() {
            return None;
        }
        let (tx, rx) = mpsc::channel(DEPTH);
        let mut routes = self.0.lock().unwrap();
        let std::collections::hash_map::Entry::Vacant(entry) = routes.entry(id) else {
            return None;
        };
        entry.insert(tx);
        Some(Flow {
            tx: Sender {
                tunnel: tunnel.clone(),
                id,
            },
            rx,
        })
    }

    pub(super) fn deliver(&self, data: Bytes, stats: &Counters) {
        if (TAG..=TAG + MAX_PAYLOAD).contains(&data.len()) {
            let id = u64::from_be_bytes(data[..TAG].try_into().unwrap());
            let routes = self.0.lock().unwrap();
            if let Some(tx) = routes.get(&id) {
                if tx.try_send(data.slice(TAG..)).is_ok() {
                    stats.received.fetch_add(1, Relaxed);
                    return;
                }
            }
        }
        stats.rejected.fetch_add(1, Relaxed);
    }
}

pub(crate) struct Flow {
    pub(crate) tx: Sender,
    pub(crate) rx: mpsc::Receiver<Bytes>,
}

pub(crate) struct Sender {
    tunnel: Tunnel,
    id: u64,
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.tunnel.routes.0.lock().unwrap().remove(&self.id);
    }
}

impl Sender {
    // A datagram that cannot fit on this path uses the existing framed
    // stream. Never split an application packet or retry an accepted send.
    pub(crate) fn send(&self, payload: &[u8], compress: bool) -> anyhow::Result<Option<usize>> {
        let size = TAG + payload.len();
        let conn = &self.tunnel.conn;
        if payload.len() <= MAX_PAYLOAD
            && !(compress && payload.len() >= crate::codec::MIN_COMPRESS)
            && conn.max_datagram_size().is_some_and(|max| size <= max)
        {
            let mut data = Vec::with_capacity(size);
            data.extend_from_slice(&self.id.to_be_bytes());
            data.extend_from_slice(payload);
            match conn.send_datagram(data.into()) {
                Ok(()) => {
                    self.tunnel.stats.sent.fetch_add(1, Relaxed);
                    return Ok(Some(size));
                }
                Err(quinn::SendDatagramError::TooLarge) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(None)
    }

    pub(crate) fn record_stream_packet(&self) {
        self.tunnel.stats.reliable.fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_registered_ids_receive_bounded_packets_without_waiting() {
        let routes = Routes::default();
        let stats = Counters::default();
        let (tx, mut rx) = mpsc::channel(1);
        routes.0.lock().unwrap().insert(1, tx);
        let fragment = Bytes::from(1u64.to_be_bytes().to_vec());
        for invalid in [
            fragment.slice(..7),
            Bytes::from(vec![0; TAG]),
            Bytes::from(3u64.to_be_bytes().to_vec()),
            Bytes::from(vec![0; MAX_PAYLOAD + TAG + 1]),
        ] {
            routes.deliver(invalid, &stats);
        }
        routes.deliver(fragment.clone(), &stats);
        routes.deliver(fragment.clone(), &stats);
        assert_eq!(rx.try_recv().unwrap().len(), 0);
        routes.0.lock().unwrap().remove(&1);
        routes.deliver(fragment, &stats);
        assert_eq!(stats.received.load(Relaxed), 1);
        assert_eq!(stats.rejected.load(Relaxed), 6);
        assert!(rx.try_recv().is_err());
    }
}
