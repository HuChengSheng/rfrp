//! Per-operation counters. Drop also accounts for a future abandoned by the
//! session owner, without retaining request bodies or plugin replies.
use serde::Serialize;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub(super) enum Failure {
    Busy,
    Timeout,
    Closed,
    Encode,
    Connect,
    Http(u16),
    Read,
    Oversized,
    InvalidJson,
    MissingContent,
    InvalidChange,
}

impl Failure {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Timeout => "timeout",
            Self::Closed => "closed",
            Self::Encode => "encode",
            Self::Connect => "connect",
            Self::Http(_) => "http_status",
            Self::Read => "read",
            Self::Oversized => "response_too_large",
            Self::InvalidJson => "invalid_json",
            Self::MissingContent => "missing_content",
            Self::InvalidChange => "invalid_change",
        }
    }
}

#[derive(Default, Clone, Serialize)]
pub(super) struct Counts {
    pub active: u64,
    pub ok: u64,
    pub modified: u64,
    pub rejected: u64,
    pub failed: u64,
    pub timed_out: u64,
    pub busy: u64,
    pub cancelled: u64,
    pub last_ms: Option<u64>,
    pub last_problem: Option<&'static str>,
    pub last_http_status: Option<u16>,
    pub last_problem_unix: Option<u64>,
}

pub(super) enum Outcome {
    Ok { modified: bool },
    Rejected,
    Error(Failure),
    Cancelled,
}

#[derive(Default)]
pub(super) struct Stats(Mutex<Counts>);

impl Stats {
    pub(super) fn start(&self) -> Call<'_> {
        self.0.lock().unwrap().active += 1;
        Call { stats: self, started: Instant::now(), outcome: Outcome::Cancelled }
    }

    pub(super) fn snapshot(&self) -> Counts {
        self.0.lock().unwrap().clone()
    }
}

pub(super) struct Call<'a> {
    stats: &'a Stats,
    started: Instant,
    outcome: Outcome,
}

impl Call<'_> {
    pub(super) fn finish(mut self, outcome: Outcome) {
        self.outcome = outcome;
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut counts = self.stats.0.lock().unwrap();
        counts.active -= 1;
        counts.last_ms = Some(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        let (code, status) = match self.outcome {
            Outcome::Ok { modified } => {
                counts.ok += 1;
                counts.modified += u64::from(modified);
                return;
            }
            Outcome::Rejected => {
                counts.rejected += 1;
                ("rejected", None)
            }
            Outcome::Error(error) => {
                match error {
                    Failure::Timeout => counts.timed_out += 1,
                    Failure::Busy => counts.busy += 1,
                    _ => counts.failed += 1,
                }
                (error.code(), if let Failure::Http(code) = error { Some(code) } else { None })
            }
            Outcome::Cancelled => {
                counts.cancelled += 1;
                ("cancelled", None)
            }
        };
        counts.last_problem = Some(code);
        counts.last_http_status = status;
        counts.last_problem_unix = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    }
}
