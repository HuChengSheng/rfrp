//! Per-registration visitor and backend outcomes. Do not store peer
//! addresses, certificate material or arbitrary errors in the status API.
use serde::Serialize;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct Stats(Mutex<Counts>);

#[derive(Default, Clone, Copy, Serialize)]
struct Counts {
    handshake_ok: u64,
    handshake_failed: u64,
    handshake_timeout: u64,
    dial_ok: u64,
    dial_failed: u64,
    dial_timeout: u64,
}

type Timed<T> = Result<std::io::Result<T>, tokio::time::error::Elapsed>;

fn record<T>(outcome: &Timed<T>, ok: &mut u64, failed: &mut u64, timed_out: &mut u64) {
    let counter = match outcome {
        Ok(Ok(_)) => ok,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => timed_out,
        Ok(Err(_)) => failed,
        Err(_) => timed_out,
    };
    *counter = counter.saturating_add(1);
}

impl Stats {
    pub(crate) fn handshake<T>(&self, result: &Timed<T>) {
        let mut counts = self.0.lock().unwrap();
        let Counts {
            handshake_ok,
            handshake_failed,
            handshake_timeout,
            ..
        } = &mut *counts;
        record(result, handshake_ok, handshake_failed, handshake_timeout);
    }

    pub(crate) fn dial<T>(&self, result: &Timed<T>) {
        let mut counts = self.0.lock().unwrap();
        let Counts {
            dial_ok,
            dial_failed,
            dial_timeout,
            ..
        } = &mut *counts;
        record(result, dial_ok, dial_failed, dial_timeout);
    }

    pub(crate) fn snapshot(&self) -> serde_json::Value {
        let counts = *self.0.lock().unwrap();
        serde_json::json!(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn tls2raw_timeouts_do_not_double_count_or_open_a_backend() {
        let stats = Stats::default();
        let stalled: Timed<()> =
            tokio::time::timeout(std::time::Duration::from_secs(10), std::future::pending()).await;
        stats.handshake(&stalled);
        stats.handshake::<()>(&Ok(Err(std::io::ErrorKind::InvalidData.into())));
        assert_eq!(stats.snapshot()["dial_failed"], 0);
        stats.handshake(&Ok(Ok(())));
        stats.dial(&stalled);
        stats.handshake(&Ok(Ok(())));
        stats.dial::<()>(&Ok(Err(std::io::ErrorKind::TimedOut.into())));
        stats.handshake(&Ok(Ok(())));
        stats.dial::<()>(&Ok(Err(std::io::ErrorKind::ConnectionRefused.into())));
        stats.handshake(&Ok(Ok(())));
        stats.dial(&Ok(Ok(())));
        assert_eq!(
            stats.snapshot(),
            serde_json::json!({
                "handshake_ok":4, "handshake_failed":1, "handshake_timeout":1,
                "dial_ok":1, "dial_failed":1, "dial_timeout":2
            })
        );
    }
}
