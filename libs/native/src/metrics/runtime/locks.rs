//! Instance-local counters. Only the contended path reads the clock.
use portable_atomic::AtomicU64;
use std::{
    fmt::Write,
    sync::{Arc, LockResult, Mutex, MutexGuard, TryLockError, atomic::Ordering::Relaxed},
    time::Instant,
};

#[derive(Default)]
pub struct LockStats {
    waiting: AtomicU64,
    contended: AtomicU64,
    cancelled: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl LockStats {
    fn begin(&self) -> Wait<'_> {
        self.contended.fetch_add(1, Relaxed);
        self.waiting.fetch_add(1, Relaxed);
        Wait { stats: self, started: Instant::now(), acquired: false }
    }

    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "waiting": self.waiting.load(Relaxed), "contended": self.contended.load(Relaxed),
            "cancelled": self.cancelled.load(Relaxed), "wait_ns": self.total_ns.load(Relaxed),
            "max_wait_ns": self.max_ns.load(Relaxed),
        })
    }

    pub fn append_client(&self, out: &mut String) { self.append(out, "client_sources"); }

    fn append(&self, out: &mut String, name: &str) {
        for (key, kind, help, value) in [
            ("waiting", "gauge", "Current waiters.", self.waiting.load(Relaxed)),
            ("contended_total", "counter", "Acquisitions that had to wait.", self.contended.load(Relaxed)),
            ("cancelled_total", "counter", "Waits cancelled before acquisition.", self.cancelled.load(Relaxed)),
        ] {
            writeln!(out, "# HELP rfrp_lock_{key} {help}\n# TYPE rfrp_lock_{key} {kind}\nrfrp_lock_{key}{{lock=\"{name}\"}} {value}").unwrap();
        }
        for (key, kind, help, ns) in [
            ("wait_seconds_total", "counter", "Total elapsed wait including cancelled waits.", self.total_ns.load(Relaxed)),
            ("longest_wait_seconds", "gauge", "Longest completed or cancelled wait.", self.max_ns.load(Relaxed)),
        ] {
            writeln!(out, "# HELP rfrp_lock_{key} {help}\n# TYPE rfrp_lock_{key} {kind}\nrfrp_lock_{key}{{lock=\"{name}\"}} {}.{:09}",
                     ns / 1_000_000_000, ns % 1_000_000_000).unwrap();
        }
    }
}

struct Wait<'a> {
    stats: &'a LockStats,
    started: Instant,
    acquired: bool,
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.stats.total_ns.fetch_add(ns, Relaxed);
        self.stats.max_ns.fetch_max(ns, Relaxed);
        if !self.acquired { self.stats.cancelled.fetch_add(1, Relaxed); }
        self.stats.waiting.fetch_sub(1, Relaxed);
    }
}

#[derive(Default)]
pub struct RegistryLock<T> {
    inner: Mutex<T>,
    stats: LockStats,
}

impl<T> RegistryLock<T> {
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        match self.inner.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::Poisoned(err)) => Err(err),
            Err(TryLockError::WouldBlock) => {
                let mut wait = self.stats.begin();
                let result = self.inner.lock();
                wait.acquired = true;
                result
            }
        }
    }

    pub fn snapshot(&self) -> serde_json::Value { self.stats.snapshot() }
    pub fn append(&self, out: &mut String) { self.stats.append(out, "gateway_registry"); }
}

pub struct AsyncLock<T> {
    inner: Arc<tokio::sync::Mutex<T>>,
    stats: Arc<LockStats>,
}

impl<T> AsyncLock<T> {
    pub fn new(value: T, stats: Arc<LockStats>) -> Self {
        Self { inner: Arc::new(tokio::sync::Mutex::new(value)), stats }
    }

    pub async fn lock(&self) -> tokio::sync::OwnedMutexGuard<T> {
        if let Ok(guard) = self.inner.clone().try_lock_owned() { return guard; }
        let mut wait = self.stats.begin();
        let guard = self.inner.clone().lock_owned().await;
        wait.acquired = true;
        guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn async_wait_release_and_cancellation_are_distinct() {
        let stats = Arc::new(LockStats::default());
        let lock = Arc::new(AsyncLock::new(0usize, stats.clone()));
        let guard = lock.lock().await;
        assert_eq!(stats.snapshot()["contended"], 0);
        let before = tokio::time::timeout(Duration::from_millis(10), lock.lock()).await;
        assert!(before.is_err());
        assert_eq!(stats.snapshot()["waiting"], 0);
        let blocked = tokio::spawn({
            let lock = lock.clone();
            async move { *lock.lock().await += 1; }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while stats.waiting.load(Relaxed) == 0 { tokio::task::yield_now().await; }
        }).await.unwrap();
        drop(guard);
        blocked.await.unwrap();
        let result = stats.snapshot();
        assert_eq!(result["contended"], 2);
        assert_eq!(result["cancelled"], 1);
        assert_eq!(result["waiting"], 0);
        assert!(result["max_wait_ns"].as_u64().unwrap() > 0);
        assert_eq!(*lock.lock().await, 1);
        println!("client_sources={result}");
    }

    #[test]
    fn registry_wait_is_observable_without_acquiring_the_registry() {
        let lock = Arc::new(RegistryLock::<usize>::default());
        let guard = lock.lock().unwrap();
        let job = std::thread::spawn({
            let lock = lock.clone();
            move || { *lock.lock().unwrap() += 1; }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock.stats.waiting.load(Relaxed) == 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut out = String::new();
        lock.append(&mut out);
        assert!(out.contains("rfrp_lock_waiting{lock=\"gateway_registry\"} 1"));
        drop(guard);
        job.join().unwrap();
        let result = lock.snapshot();
        assert_eq!(result["waiting"], 0);
        assert_eq!(result["contended"], 1);
        assert_eq!(result["cancelled"], 0);
        assert_eq!(*lock.lock().unwrap(), 1);
        println!("gateway_registry={result}");
    }
}
