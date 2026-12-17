//! Fixed-cardinality samples from the runtime serving this scrape.
use std::fmt::Write;
use tokio::runtime::Handle;
mod locks;
mod lag;
pub use locks::{AsyncLock, LockStats, RegistryLock};
pub(super) use lag::SchedulerLag;

#[cfg(target_has_atomic = "64")]
#[derive(serde::Serialize)]
struct Worker {
    index: usize,
    busy_ns: u64,
    park_transitions: u64,
    parked: bool,
}

#[derive(serde::Serialize)]
pub struct RuntimeSnapshot {
    workers: usize,
    alive_tasks: usize,
    global_queue_depth: usize,
    #[cfg(target_has_atomic = "64")]
    worker_stats: Vec<Worker>,
}

impl RuntimeSnapshot {
    /// Observe the current Tokio runtime without creating one or retaining a handle.
    pub fn current() -> Option<Self> {
        let metrics = Handle::try_current().ok()?.metrics();
        Some(Self {
            workers: metrics.num_workers(),
            alive_tasks: metrics.num_alive_tasks(),
            global_queue_depth: metrics.global_queue_depth(),
            #[cfg(target_has_atomic = "64")]
            worker_stats: (0..metrics.num_workers().min(64)).map(|index| {
                let park_transitions = metrics.worker_park_unpark_count(index);
                Worker {
                    index,
                    busy_ns: metrics.worker_total_busy_duration(index).as_nanos().min(u64::MAX as u128) as u64,
                    park_transitions,
                    parked: park_transitions % 2 == 1,
                }
            }).collect(),
        })
    }
}

pub(super) fn append(out: &mut String) {
    // Both HTTP exporters render in spawn_blocking, which enters their runtime.
    // A synchronous caller outside Tokio has no scheduler to observe.
    let Some(metrics) = RuntimeSnapshot::current() else { return };
    for (name, help, value) in [
        (
            "rfrp_tokio_workers",
            "Number of scheduler workers in this Tokio runtime.",
            metrics.workers,
        ),
        (
            "rfrp_tokio_alive_tasks",
            "Number of live asynchronous tasks in this Tokio runtime, including waiting tasks.",
            metrics.alive_tasks,
        ),
        (
            "rfrp_tokio_global_queue_depth",
            "Number of tasks scheduled in the global queue of this Tokio runtime.",
            metrics.global_queue_depth,
        ),
    ] {
        writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}").unwrap();
    }
    #[cfg(target_has_atomic = "64")]
    {
        writeln!(out, "# HELP rfrp_tokio_worker_busy_seconds_total Time spent processing work, including blocking within a poll.\n# TYPE rfrp_tokio_worker_busy_seconds_total counter").unwrap();
        for worker in &metrics.worker_stats {
            writeln!(out, "rfrp_tokio_worker_busy_seconds_total{{worker=\"{}\"}} {}.{:09}",
                     worker.index, worker.busy_ns / 1_000_000_000, worker.busy_ns % 1_000_000_000).unwrap();
        }
        writeln!(out, "# HELP rfrp_tokio_worker_park_transitions_total Worker parks plus unparks.\n# TYPE rfrp_tokio_worker_park_transitions_total counter").unwrap();
        for worker in &metrics.worker_stats {
            writeln!(out, "rfrp_tokio_worker_park_transitions_total{{worker=\"{}\"}} {}",
                     worker.index, worker.park_transitions).unwrap();
        }
        writeln!(out, "# HELP rfrp_tokio_worker_parked Worker was parked at sample time.\n# TYPE rfrp_tokio_worker_parked gauge").unwrap();
        for worker in &metrics.worker_stats {
            writeln!(out, "rfrp_tokio_worker_parked{{worker=\"{}\"}} {}", worker.index, u8::from(worker.parked)).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Instant};
    use tokio::{runtime::Builder, sync::{mpsc, Mutex}};

    fn snapshot() -> [usize; 3] {
        let mut text = String::new();
        append(&mut text);
        ["workers", "alive_tasks", "global_queue_depth"].map(|name| {
            let key = format!("rfrp_tokio_{name} ");
            text.lines().find_map(|line| line.strip_prefix(&key)).unwrap().parse().unwrap()
        })
    }

    #[test]
    fn no_invented_runtime() {
        let mut text = String::new();
        append(&mut text);
        assert!(text.is_empty());
    }

    #[test]
    fn queued_waiting_cancelled_and_completed_tasks() {
        const N: usize = 32;
        let runtime = Builder::new_current_thread().enable_time().build().unwrap();
        let lock = Arc::new(Mutex::new(()));
        let guard = lock.clone().try_lock_owned().unwrap();
        let (ready, mut waiting) = mpsc::channel(N);
        // An external submitter fills the global queue before the first poll.
        let jobs: Vec<_> = (0..N).map(|_| {
            let (lock, ready) = (lock.clone(), ready.clone());
            runtime.spawn(async move {
                ready.try_send(()).unwrap();
                drop(lock.lock().await);
            })
        }).collect();
        drop(ready);
        let queued = {
            let _entered = runtime.enter();
            snapshot()
        };
        assert_eq!(queued, [1, N, N]);
        runtime.block_on(async {
            for _ in 0..N { waiting.recv().await.unwrap(); }
            let blocked = tokio::task::spawn_blocking(snapshot).await.unwrap();
            assert_eq!(blocked, [1, N, 0]);
            for job in &jobs[..N / 2] { job.abort(); }
            let mut jobs = jobs.into_iter();
            for job in jobs.by_ref().take(N / 2) {
                assert!(job.await.unwrap_err().is_cancelled());
            }
            assert_eq!(snapshot(), [1, N / 2, 0]);
            drop(guard);
            for job in jobs { job.await.unwrap(); }
            let recovered = snapshot();
            assert_eq!(recovered, [1, 0, 0]);
            let mut out = String::with_capacity(1024);
            let started = Instant::now();
            for _ in 0..1000 {
                out.clear();
                append(&mut out);
                std::hint::black_box(&out);
            }
            println!("queued={queued:?} waiting={blocked:?} recovered={recovered:?} render_1000_us={}",
                     started.elapsed().as_micros());
        });
    }
}
