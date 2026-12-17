//! A single timer per independent monitoring listener, polled by serve().
//! Record a late wake once and skip missed intervals instead of catching up.
use portable_atomic::AtomicU64;
use std::{fmt::Write, sync::atomic::Ordering::Relaxed, time::Duration};
use tokio::time::Instant;

const INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(crate) struct SchedulerLag {
    samples: AtomicU64,
    last_ns: AtomicU64,
    max_ns: AtomicU64,
    missed: AtomicU64,
}

impl SchedulerLag {
    pub(crate) async fn observe(&self) {
        loop {
            let deadline = Instant::now() + INTERVAL;
            tokio::time::sleep_until(deadline).await;
            let lag = Instant::now().saturating_duration_since(deadline);
            let ns = lag.as_nanos().min(u64::MAX as u128) as u64;
            self.last_ns.store(ns, Relaxed);
            self.max_ns.fetch_max(ns, Relaxed);
            self.missed.fetch_add((lag.as_nanos() / INTERVAL.as_nanos()) as u64, Relaxed);
            self.samples.fetch_add(1, Relaxed);
        }
    }

    pub(crate) fn append(&self, out: &mut String) {
        for (name, help, value) in [
            ("samples", "Completed scheduler wake-up observations.", self.samples.load(Relaxed)),
            ("missed_intervals", "Full 250ms intervals missed by the monitoring timer.", self.missed.load(Relaxed)),
        ] {
            let key = format!("rfrp_scheduler_{name}_total");
            writeln!(out, "# HELP {key} {help}\n# TYPE {key} counter\n{key} {value}").unwrap();
        }
        for (name, help, ns) in [
            ("last", "Delay of the latest monitoring timer wake-up.", self.last_ns.load(Relaxed)),
            ("max", "Longest monitoring timer delay since listener startup.", self.max_ns.load(Relaxed)),
        ] {
            let key = format!("rfrp_scheduler_{name}_delay_seconds");
            writeln!(out, "# HELP {key} {help}\n# TYPE {key} gauge\n{key} {}.{:09}",
                     ns / 1_000_000_000, ns % 1_000_000_000).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_thread_records_one_late_wake_then_recovers() {
        let observer = SchedulerLag::default();
        let timer = observer.observe();
        tokio::pin!(timer);
        assert!(futures::poll!(&mut timer).is_pending());
        // The runtime thread deliberately waits on a synchronous primitive.
        // Another OS thread observes the wait before releasing it.
        #[cfg(target_os = "linux")]
        let path = std::fs::read_link("/proc/thread-self").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let outside = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(560));
            #[cfg(target_os = "linux")]
            {
                let status = std::fs::read_to_string(std::path::Path::new("/proc").join(path).join("status")).unwrap();
                let state = status.lines().find(|l| l.starts_with("State:")).unwrap();
                assert!(state.contains("sleeping"), "{state}");
                println!("blocked_os_thread={state}");
            }
            tx.send(()).unwrap();
        });
        // Run the wait inside a worker poll, not the block_on caller.
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.worker_total_busy_duration(0);
        tokio::spawn(async move {
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
        }).await.unwrap();
        outside.join().unwrap();
        tokio::select! {
            _ = &mut timer => panic!("timer stopped"),
            _ = tokio::time::sleep(Duration::from_millis(30)) => {}
        }
        let peak = observer.max_ns.load(Relaxed);
        let busy = metrics.worker_total_busy_duration(0).saturating_sub(before);
        println!("worker_busy_during_wait_ms={}", busy.as_millis());
        assert!(busy >= Duration::from_millis(250));
        assert!(peak >= 250_000_000);
        assert!(observer.missed.load(Relaxed) >= 1);
        assert_eq!(observer.samples.load(Relaxed), 1);
        tokio::select! {
            _ = &mut timer => panic!("timer stopped"),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        let last = observer.last_ns.load(Relaxed);
        assert!(last < peak);
        assert_eq!(observer.max_ns.load(Relaxed), peak);
        let mut text = String::new();
        observer.append(&mut text);
        println!("{text}");
        assert!(text.contains("rfrp_scheduler_samples_total 2"));
    }
}
