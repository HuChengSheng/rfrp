use jiff::{civil::{Date, DateTime}, tz::{AmbiguousOffset, TimeZone}, ZonedDateTime};
use std::{fs::{self, File, OpenOptions}, io::{self, Write}, path::{Path, PathBuf}};
use std::time::{Duration, Instant};

pub(super) struct FileSink {
    path: PathBuf,
    day: Date,
    file: Option<File>,
    lock: File,
}

fn open_regular(path: &Path, lock: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false);
    if lock {
        options.read(true).write(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        use rustix::fs::OFlags;
        options.mode(0o600).custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32);
    }
    #[cfg(windows)] {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let f = options.open(path)?;
    let metadata = f.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular log file"));
    }
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "unexpected log reparse point"));
        }
    }
    Ok(f)
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the live handle and info is writable through the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}

struct Lock<'a>(&'a File);

impl Drop for Lock<'_> {
    fn drop(&mut self) { let _ = self.0.unlock(); }
}

fn acquire(file: &File) -> io::Result<Lock<'_>> {
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Lock(file)),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_millis(500) => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(io::Error::new(
                io::ErrorKind::TimedOut, "timed out waiting for the log file lock")),
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
}

impl FileSink {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".rfrp.lock");
        let lock = open_regular(Path::new(&lock_path), true)?;
        let guard = acquire(&lock)?;
        let file = open_regular(path, false)?;
        let today = ZonedDateTime::now().date();
        // A new process may be the first writer after midnight. It must
        // not append today's records before an older process rotates.
        let meta = file.metadata()?;
        let day = meta.modified().ok().filter(|_| meta.len() != 0)
            .and_then(|t| ZonedDateTime::try_from(t).ok())
            .map(|t| t.date().min(today)).unwrap_or(today);
        drop(guard);
        Ok(Self { path: path.to_owned(), day, file: Some(file), lock })
    }

    pub(super) fn emit(&mut self, keep: i64, data: Option<&[u8]>) -> io::Result<()> {
        self.emit_at(keep, data, ZonedDateTime::now)
    }

    fn emit_at(&mut self, keep: i64, data: Option<&[u8]>, clock: impl FnOnce() -> ZonedDateTime) -> io::Result<()> {
        // Acquire only on the logging thread. The sibling survives rename,
        // and must never be unlinked while a participant could hold it.
        let _guard = acquire(&self.lock)?;
        let now = clock();
        let day = now.date();
        if data.is_none() && day <= self.day { return Ok(()); }
        let changed = Self::refresh(&self.path, &mut self.file, day > self.day)?;
        if changed {
            // Another process or an external rotator already published a
            // replacement. Never rename this new file a second time.
            self.day = day;
        }
        let rotation = if day > self.day {
            Self::rotate(&self.path, &mut self.file, &mut self.day, &now, keep)
        } else { Ok(()) };
        if let Some(data) = data {
            if self.file.is_none() { self.file = Some(open_regular(&self.path, false)?); }
            self.file.as_mut().expect("active log opened").write_all(data)?;
        }
        rotation
    }

    fn refresh(path: &Path, file: &mut Option<File>, rotating: bool) -> io::Result<bool> {
        #[cfg(unix)] {
            use std::os::unix::fs::MetadataExt;
            let _ = rotating;
            if let Some(old) = file {
                let before = old.metadata()?;
                match fs::symlink_metadata(path) {
                    Ok(meta) if meta.dev() == before.dev() && meta.ino() == before.ino() => return Ok(false),
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            *file = Some(open_regular(path, false)?);
            Ok(true)
        }
        #[cfg(windows)] {
            let current = open_regular(path, false)?;
            let changed = if let Some(old) = file {
                rotating && identity(old)? != identity(&current)?
            } else { true };
            *file = Some(current);
            Ok(changed)
        }
        #[cfg(not(any(unix, windows)))] {
            let _ = rotating;
            *file = Some(open_regular(path, false)?);
            Ok(false)
        }
    }

    fn rotate(path: &Path, file: &mut Option<File>, day: &mut Date, now: &ZonedDateTime, keep: i64) -> io::Result<()> {
        let filename = path.file_name().and_then(|s| s.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid log filename"))?;
        let (base, ext) = filename.rfind('.').map_or((filename, ""), |i| filename.split_at(i));
        let prefix = format!("{base}.");
        let archive = path.with_file_name(format!("{prefix}{}{ext}", now.strftime("%Y%m%d-%H%M%S")));
        // Reserve the name first. A clock adjustment or a previous process can
        // already have created this second's archive; retry on a later tick.
        let reserved = OpenOptions::new().write(true).create_new(true).open(&archive)?;
        drop(reserved);
        file.take();
        if let Err(err) = fs::rename(path, &archive) {
            fs::remove_file(archive)?;
            *file = Some(open_regular(path, false)?);
            return Err(err);
        }
        *day = now.date();
        *file = Some(open_regular(path, false)?);
        if keep > 0 { Self::prune(path, now, keep, &prefix, ext)?; }
        Ok(())
    }

    fn prune(path: &Path, now: &ZonedDateTime, keep: i64, prefix: &str, ext: &str) -> io::Result<()> {
        let cutoff = now.timestamp().as_second().saturating_sub(keep.saturating_mul(86_400));
        for entry in fs::read_dir(path.parent().unwrap_or(Path::new(".")))? {
            let entry = entry?;
            if !entry.file_type()?.is_file() { continue; }
            let name = entry.file_name();
            let Some(stamp) = name.to_str().and_then(|s| s.strip_prefix(prefix)).and_then(|s| s.strip_suffix(ext)) else { continue };
            if archive_time(stamp, now.time_zone()).is_some_and(|t| t <= cutoff) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

}

// Do not prune a non-existent local time. During a fall-back, keep the
// archive until both occurrences of the wall-clock time have expired.
fn archive_time(stamp: &str, zone: &TimeZone) -> Option<i64> {
    if stamp.len() != 15 { return None; }
    let date = DateTime::strptime("%Y%m%d-%H%M%S", stamp).ok()?;
    if date.strftime("%Y%m%d-%H%M%S").to_string() != stamp { return None; }
    let time = zone.to_ambiguous_timestamp(date);
    if matches!(time.offset(), AmbiguousOffset::Gap { .. }) { return None; }
    Some(time.later().ok()?.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;

    fn midnight() -> ZonedDateTime {
        jiff::civil::date(2026, 3, 15).at(0, 0, 1, 0).to_zoned_datetime(TimeZone::system()).unwrap()
    }

    #[test]
    fn archive_clock_respects_gaps_overlaps_and_invalid_names() {
        let zone = TimeZone::get("America/New_York").unwrap();
        assert_eq!(archive_time("20260308-023000", &zone), None);
        assert_eq!(archive_time("20260230-100000", &zone), None);
        let later = "2026-11-01T06:30:00Z".parse::<jiff::Timestamp>().unwrap();
        assert_eq!(archive_time("20261101-013000", &zone), Some(later.as_second()));
    }

    #[test]
    fn independent_processes_rotate_once_and_complete_both_writers() {
        const CHILD: &str = "RFRP_LOG_TEST_PROCESS";
        let now = midnight();
        if let Ok(id) = std::env::var(CHILD) {
            assert!(matches!(id.as_str(), "agent" | "gateway"));
            let path = std::env::current_dir().unwrap().join("daily.log");
            let mut sink = FileSink::open(&path).unwrap();
            sink.day = now.date().yesterday().unwrap();
            sink.emit_at(3, Some(format!("old-{id}\n").as_bytes()), || &now - SignedDuration::from_hours(1)).unwrap();
            fs::write(format!("{id}.ready"), b"ready").unwrap();
            let start = Instant::now();
            while !Path::new("agent.ready").exists() || !Path::new("gateway.ready").exists() {
                assert!(start.elapsed() < Duration::from_secs(10), "other writer failed to start");
                std::thread::sleep(Duration::from_millis(5));
            }
            for n in 0..32 {
                let record = format!("new-{id}-{n}\n");
                sink.emit_at(3, Some(record.as_bytes()), || now.clone()).unwrap();
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut children = Vec::new();
        for id in ["agent", "gateway"] {
            children.push(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "logging::daily::tests::independent_processes_rotate_once_and_complete_both_writers"])
                .current_dir(dir.path()).env(CHILD, id).stdout(std::process::Stdio::null())
                .spawn().unwrap());
        }
        let mut results = Vec::new();
        for mut child in children {
            results.push(child.wait().unwrap());
        }
        assert!(results.iter().all(|r| r.success()), "{results:?}");
        let lines = |name: &str| {
            let mut values: Vec<_> = fs::read_to_string(dir.path().join(name)).unwrap()
                .lines().map(str::to_owned).collect();
            values.sort();
            values
        };
        assert_eq!(lines("daily.20260315-000001.log"), ["old-agent", "old-gateway"]);
        let mut expected: Vec<_> = ["agent","gateway"].into_iter().flat_map(|id|
            (0..32).map(move |n| format!("new-{id}-{n}"))).collect();
        expected.sort();
        assert_eq!(lines("daily.log"), expected);
    }

    #[test]
    fn second_writer_follows_the_active_file_instead_of_rotating_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("shared.log");
        let mut first = FileSink::open(&active).unwrap();
        let mut second = FileSink::open(&active).unwrap();
        let now = midnight();
        first.day = now.date().yesterday().unwrap();
        second.day = first.day;
        first.emit_at(3, Some(b"yesterday\n"), || &now - SignedDuration::from_hours(24)).unwrap();
        first.emit_at(3, Some(b"gateway\n"), || now.clone()).unwrap();
        second.emit_at(3, Some(b"client\n"), || &now + SignedDuration::from_secs(1)).unwrap();
        first.emit_at(3, Some(b"connected\n"), || &now + SignedDuration::from_secs(2)).unwrap();
        assert_eq!(fs::read(&active).unwrap(), b"gateway\nclient\nconnected\n");
        assert_eq!(fs::read(dir.path().join("shared.20260315-000001.log")).unwrap(), b"yesterday\n");
        assert!(!dir.path().join("shared.20260315-000002.log").exists());
    }

    #[test]
    fn midnight_appends_archives_and_prunes_only_expired_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("edge.prod.log");
        fs::write(&active, b"existing\n").unwrap();
        let mut sink = FileSink::open(&active).unwrap();
        let now = midnight();
        sink.day = now.date().yesterday().unwrap();
        let archived = dir.path().join("edge.prod.20260315-000001.log");
        let old = dir.path().join("edge.prod.20260311-235959.log");
        fs::write(&old, b"old").unwrap();
        for name in ["edge.prod.20260314-000000.log", "edge.prod.bad.log", "other.20260301-000000.log"] {
            fs::write(dir.path().join(name), b"preserved").unwrap();
        }
        fs::write(&archived, b"collision").unwrap();
        assert_eq!(sink.emit_at(3, Some(b"before midnight\n"), || now.clone()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&archived).unwrap(), b"collision");
        let later = &now + SignedDuration::from_secs(1);
        sink.emit_at(3, None, || later.clone()).unwrap();
        sink.emit_at(3, Some(b"after midnight\n"), || later.clone()).unwrap();
        assert_eq!(fs::read(&active).unwrap(), b"after midnight\n");
        assert_eq!(fs::read(dir.path().join("edge.prod.20260315-000002.log")).unwrap(), b"existing\nbefore midnight\n");
        assert!(!old.exists());
        assert!(dir.path().join("edge.prod.log.rfrp.lock").is_file());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 7);
        fs::write(&old, b"keep").unwrap();
        sink.emit_at(-1, None, || &later + SignedDuration::from_hours(24)).unwrap();
        assert!(old.exists());
    }

    #[test]
    fn external_replacement_and_clock_rollback_keep_appending_to_current_path() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("shared.log");
        let moved = dir.path().join("external.log");
        let mut sink = FileSink::open(&active).unwrap();
        let now = ZonedDateTime::now();
        sink.emit_at(3, Some(b"first\n"), || now.clone()).unwrap();
        fs::rename(&active, &moved).unwrap();
        fs::write(&active, b"external\n").unwrap();
        sink.emit_at(3, Some(b"second\n"), || now.clone()).unwrap();
        sink.emit_at(3, Some(b"third\n"), || &now - SignedDuration::from_hours(24)).unwrap();
        sink.emit_at(3, None, || now.clone()).unwrap();
        assert_eq!(fs::read(&moved).unwrap(), b"first\n");
        assert_eq!(fs::read(&active).unwrap(), b"external\nsecond\nthird\n");
    }

    #[test]
    fn first_write_after_restart_archives_an_older_non_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("restart.log");
        let mut old = File::create(&active).unwrap();
        old.write_all(b"original\n").unwrap();
        old.set_modified(std::time::SystemTime::now() - Duration::from_secs(3 * 86_400)).unwrap();
        drop(old);
        let mut current = FileSink::open(&active).unwrap();
        let now = ZonedDateTime::now();
        current.emit_at(7, Some(b"new\n"), || now.clone()).unwrap();
        assert_eq!(fs::read(&active).unwrap(), b"new\n");
        let archive = dir.path().join(format!("restart.{}.log", now.strftime("%Y%m%d-%H%M%S")));
        assert_eq!(fs::read(archive).unwrap(), b"original\n");
    }

    #[test]
    fn lock_contention_times_out_and_recovers_without_splitting_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("busy.log");
        let mut sink = FileSink::open(&active).unwrap();
        let other = open_regular(&dir.path().join("busy.log.rfrp.lock"), true).unwrap();
        let guard = acquire(&other).unwrap();
        assert_eq!(sink.emit(3, Some(b"blocked\n")).unwrap_err().kind(), io::ErrorKind::TimedOut);
        drop(guard);
        sink.emit(3, Some(b"recovered\n")).unwrap();
        assert_eq!(fs::read(active).unwrap(), b"recovered\n");
    }

    #[cfg(unix)]
    #[test]
    fn lock_symlink_and_replaced_active_symlink_are_rejected() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("edge.log");
        let locked = dir.path().join("edge.log.rfrp.lock");
        let private = dir.path().join("keep");
        fs::write(&private, b"untouched").unwrap();
        symlink(&private, &locked).unwrap();
        assert!(FileSink::open(&active).is_err());
        fs::remove_file(&locked).unwrap();
        let mut sink = FileSink::open(&active).unwrap();
        fs::rename(&active, dir.path().join("old")).unwrap();
        symlink(&private, &active).unwrap();
        assert!(sink.emit(3, Some(b"message")).is_err());
        assert_eq!(fs::read(private).unwrap(), b"untouched");
    }
}
