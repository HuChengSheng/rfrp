use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

// Each mapping owns a fresh counter set, even when its name and run ID
// match a withdrawn registration.
#[derive(Default, Clone)]
pub struct Feedback(Arc<Mutex<Counts>>);

#[derive(Default)]
struct Counts {
    attempts: u64,
    successes: u64,
    failures: u64,
    last_report: Option<Report>,
}

#[derive(Serialize)]
struct Report {
    success: bool,
    protocol: String,
    mode: u8,
    index: usize,
    elapsed_ms: u64,
}

impl Feedback {
    pub fn snapshot(&self) -> Value {
        let counts = self.0.lock().unwrap();
        json!({
            "source":"provider",
            "attempts":counts.attempts,
            "successes":counts.successes,
            "failures":counts.failures,
            "last_report":counts.last_report,
        })
    }
}

#[derive(Clone)]
pub(super) struct Attempt {
    feedback: Feedback,
    protocol: String,
    sent: Arc<Mutex<u8>>,
}

impl Attempt {
    pub(super) fn new(feedback: Feedback, protocol: &str) -> Self {
        Self { feedback, protocol: protocol.to_owned(), sent: Arc::default() }
    }

    // Both control writers must finish. Failed writes and pre-checks do
    // not count; no feedback ever counts as a failed business connection.
    pub(super) fn sent(&self) {
        let mut sent = self.sent.lock().unwrap();
        *sent += 1;
        if *sent == 2 {
            let mut counts = self.feedback.0.lock().unwrap();
            counts.attempts = counts.attempts.saturating_add(1);
        }
    }

    pub(super) fn delivered(&self) -> bool {
        *self.sent.lock().unwrap() == 2
    }

    pub(super) fn reported(&self, success: bool, mode: u8, index: usize, created: Instant) {
        let mut counts = self.feedback.0.lock().unwrap();
        if success {
            counts.successes = counts.successes.saturating_add(1);
        } else {
            counts.failures = counts.failures.saturating_add(1);
        }
        counts.last_report = Some(Report {
            success, mode, index, protocol: self.protocol.clone(),
            elapsed_ms: created.elapsed().as_millis() as u64,
        });
    }
}
