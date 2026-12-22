//! Instance-local filters, bounded asynchronous output and daily frp log archives.
mod daily;

use anyhow::{Context, Result};
use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};
use portable_atomic::{AtomicI64, AtomicU64};
use std::{
    collections::HashMap,
    fmt::{self, Write as _},
    fs, io::{self, Write}, path::{Path, PathBuf},
    sync::{Arc, Condvar, LazyLock, Mutex, Weak, atomic::{AtomicUsize, Ordering},
           mpsc::{self, Receiver, RecvTimeoutError, SyncSender}},
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Level { Trace, Debug, #[default] #[serde(alias = "")] Info, Warn, Error }

impl Level {
    fn label(self) -> char { match self { Self::Trace => 'T', Self::Debug => 'D', Self::Info => 'I', Self::Warn => 'W', Self::Error => 'E' } }
    fn color(self) -> &'static str { match self {
        Self::Trace => "\x1b[36m", Self::Debug => "\x1b[32m", Self::Info => "\x1b[34m",
        Self::Warn => "\x1b[33m", Self::Error => "\x1b[31m",
    } }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Log {
    to: String,
    level: Level,
    max_days: i64,
    disable_print_color: bool,
    #[serde(skip)]
    queue: Option<Arc<Queue>>,
}

const CAPACITY: usize = 1024;
const MAX_TEXT: usize = 8192;
static SINKS: LazyLock<Mutex<HashMap<Option<PathBuf>, Weak<Queue>>>> = LazyLock::new(Mutex::default);
static WORKERS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct Queue {
    sender: SyncSender<Record>,
    state: Arc<Stats>,
}
#[derive(Default)]
struct Stats {
    queued: AtomicUsize,
    dropped: AtomicU64,
    errors: AtomicU64,
    lost: AtomicU64,
    keep: AtomicI64,
}
struct Record { time: SystemTime, level: Level, text: String, color: bool, rendered: bool }

struct Line(String);
impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for ch in text.chars() {
            if self.0.len() + 10 > MAX_TEXT { return Err(fmt::Error); }
            if ch.is_control() { self.0.extend(ch.escape_default()); } else { self.0.push(ch); }
        }
        Ok(())
    }
}

impl Log {
    pub fn configured(to: String, level: Level, max_days: i64) -> Self {
        Self { to, level, max_days, disable_print_color: true, queue: None }
    }

    // Reserve space before formatting. Native JSON must be delivered as a
    // whole record and uses counters rather than plain-text drop notices.
    fn enqueue(&self, level: Level, rendered: bool, render: impl FnOnce() -> String) {
        if level < self.level { return; }
        let Some(q) = &self.queue else { return };
        let depth = q.state.queued.fetch_add(1, Ordering::Relaxed);
        if depth < CAPACITY && (level >= Level::Warn || depth < CAPACITY - 64) {
            let text = render();
            if !rendered || (text.len() <= MAX_TEXT && !text.contains(['\n', '\r'])) {
                let record = Record { time: SystemTime::now(), level, text, color: !self.disable_print_color, rendered };
                if q.sender.try_send(record).is_ok() { return; }
            }
        }
        q.state.queued.fetch_sub(1, Ordering::Relaxed);
        if !rendered { q.state.lost.fetch_add(1, Ordering::Relaxed); }
        q.state.dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn structured(&self, level: Level, render: impl FnOnce() -> String) {
        self.enqueue(level, true, render)
    }

    pub fn counters(&self) -> (usize, u64, u64) {
        self.queue.as_ref().map_or((0,0,0), |q| (
            q.state.queued.load(Ordering::Relaxed),
            q.state.dropped.load(Ordering::Relaxed),
            q.state.errors.load(Ordering::Relaxed),
        ))
    }
    pub fn destination(&self) -> &str { if self.to.is_empty() { "console" } else { &self.to } }
    pub fn level(&self) -> Level { self.level }
    pub fn max_days(&self) -> i64 { if self.max_days == 0 { 3 } else { self.max_days } }
    pub fn disable_print_color(&self) -> bool { self.disable_print_color }
    pub fn info(&self, args: fmt::Arguments<'_>) { self.event(Level::Info, args); }
    pub fn warn(&self, args: fmt::Arguments<'_>) { self.event(Level::Warn, args); }
    pub fn error(&self, args: fmt::Arguments<'_>) { self.event(Level::Error, args); }
    pub fn debug(&self, args: fmt::Arguments<'_>) { self.event(Level::Debug, args); }
    pub fn trace(&self, args: fmt::Arguments<'_>) { self.event(Level::Trace, args); }

    pub fn start(&mut self) -> Result<()> {
        let path = if self.destination() == "console" { None } else {
            let path = Path::new(&self.to);
            let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            fs::create_dir_all(dir).context("creating log directory")?;
            let path = fs::canonicalize(dir)?.join(path.file_name().context("expected a log filename")?);
            let canonical = match fs::symlink_metadata(&path) {
                Ok(_) => fs::canonicalize(&path).context("resolving existing log destination")?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => path,
                Err(err) => return Err(err.into()),
            };
            Some(canonical)
        };
        let keep = self.max_days();
        let mut registry = SINKS.lock().unwrap();
        registry.retain(|_, q| q.strong_count() > 0);
        if let Some(queue) = registry.get(&path).and_then(Weak::upgrade) {
            // Configurations sharing a destination keep the longest requested retention.
            let _ = queue.state.keep.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old|
                Some(if old < 0 || keep < 0 { -1 } else { old.max(keep) }));
            self.queue = Some(queue);
            return Ok(());
        }
        let file = path.as_deref().map(daily::FileSink::open).transpose()
            .with_context(|| format!("opening log destination {}", self.destination()))?;
        let (sender, receiver) = mpsc::sync_channel(CAPACITY);
        let state = Arc::new(Stats { keep: keep.into(), ..Stats::default() });
        let queue = Arc::new(Queue { sender, state: state.clone() });
        let mut workers = WORKERS.0.lock().unwrap();
        std::thread::Builder::new().name("rfrp-log".into()).spawn(move || {
            worker(receiver, state, file);
            *WORKERS.0.lock().unwrap() -= 1;
            WORKERS.1.notify_all();
        }).context("starting log writer")?;
        *workers += 1;
        registry.insert(path, Arc::downgrade(&queue));
        self.queue = Some(queue);
        Ok(())
    }

    pub fn event(&self, level: Level, args: fmt::Arguments<'_>) {
        self.enqueue(level, false, || {
            let mut text = Line(String::new());
            if text.write_fmt(args).is_err() { text.0.push('…'); }
            text.0
        })
    }
}

pub fn drain() {
    // A full console pipe must not prevent the process from terminating.
    let _result = WORKERS.1.wait_timeout_while(WORKERS.0.lock().unwrap(), Duration::from_secs(1), |n| *n != 0);
}

fn emit(file: &mut Option<daily::FileSink>, record: Record, keep: i64) -> io::Result<()> {
    let plain = if record.rendered {
        let mut text = record.text;
        text.push('\n');
        text
    } else {
        let when = ZonedDateTime::try_from(record.time).map_err(io::Error::other)?;
        format!("{} [{}] {}\n", when.strftime("%Y-%m-%d %H:%M:%S%.3f"), record.level.label(), record.text)
    };
    if let Some(file) = file {
        file.emit(keep, Some(plain.as_bytes()))
    } else {
        let mut console = io::stdout().lock();
        if record.color {
            writeln!(console, "{}{}\x1b[0m", record.level.color(), plain.trim_end_matches('\n'))?;
        } else { console.write_all(plain.as_bytes())?; }
        console.flush()
    }
}

fn worker(receiver: Receiver<Record>, state: Arc<Stats>, mut file: Option<daily::FileSink>) {
    let mut last_error = None;
    loop {
        let keep = state.keep.load(Ordering::Relaxed);
        let result = match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(record) => {
                state.queued.fetch_sub(1, Ordering::Relaxed);
                let lost = if record.rendered { 0 } else { state.lost.swap(0, Ordering::Relaxed) };
                if lost > 0 {
                    let notice = Record { time: record.time, level: Level::Warn, color: record.color, rendered: false,
                        text: format!("log queue full: dropped {lost} records") };
                    let _ = emit(&mut file, notice, keep);
                }
                emit(&mut file, record, keep)
            }
            Err(RecvTimeoutError::Timeout) => file.as_mut().map_or(Ok(()), |f| f.emit(keep, None)),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Err(err) = result {
            state.errors.fetch_add(1, Ordering::Relaxed);
            if last_error.is_none_or(|t: std::time::Instant| t.elapsed() >= Duration::from_secs(30)) {
                let _ = writeln!(io::stderr(), "log writer failed: {err}");
                last_error = Some(std::time::Instant::now());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn structured_records_are_whole_and_never_insert_plain_text_notices() {
        let (sender, reader) = mpsc::sync_channel(CAPACITY);
        let state = Arc::new(Stats::default());
        let log = Log { queue: Some(Arc::new(Queue { sender, state: state.clone() })), ..Log::default() };
        log.structured(Level::Info, || "x".repeat(MAX_TEXT + 1));
        log.structured(Level::Info, || "two\nlines".into());
        for _ in 0..CAPACITY { log.structured(Level::Info, || "{}".into()); }
        log.structured(Level::Warn, || r#"{"event":"warning"}"#.into());
        assert_eq!(log.counters(), (CAPACITY - 63, 66, 0));
        assert_eq!(state.lost.load(Ordering::Relaxed), 0);
        for record in reader.try_iter() {
            assert!(record.rendered && serde_json::from_str::<serde_json::Value>(&record.text).is_ok());
        }
    }

    #[test]
    fn backpressure_reserves_diagnostics_and_bounds_record_size() {
        let (sender, reader) = mpsc::sync_channel(CAPACITY);
        let state = Arc::new(Stats { keep: 3.into(), ..Stats::default() });
        let log = Log { queue: Some(Arc::new(Queue { sender, state: state.clone() })), ..Log::default() };
        for _ in 0..CAPACITY { log.info(format_args!("ordinary event")); }
        log.warn(format_args!("line\n{}", "x".repeat(MAX_TEXT)));
        assert_eq!(state.lost.load(Ordering::Relaxed), 64);
        let records: Vec<_> = reader.try_iter().collect();
        assert_eq!(records.len(), CAPACITY - 64 + 1);
        let last = records.last().unwrap();
        assert_eq!(last.level, Level::Warn);
        assert!(last.text.starts_with(r"line\n") && last.text.ends_with('…') && last.text.len() <= MAX_TEXT);
    }
}
