use super::{reply, Reply};
use hyper::{StatusCode, Uri};

pub(super) const MAX_SECONDS: u64 = 120;
pub(super) const SUPPORTED: bool = cfg!(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")));

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod supported {
    use super::*;
    use anyhow::{ensure, Result};
    use flate2::{write::GzEncoder, Compression};
    use hyper::header;
    use rpprof::{protos::Message, ProfilerGuardBuilder};
    use std::{io::Write, sync::mpsc, time::Duration};
    use tokio::sync::Semaphore;

    // The sampling timer and its SIGPROF handler belong to the entire process,
    // including all independently configured clients in directory mode.
    static SLOT: Semaphore = Semaphore::const_new(1);

    fn duration(uri: &Uri) -> std::result::Result<Duration, &'static str> {
        let seconds = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .find(|(key, _)| key == "seconds")
            .and_then(|(_, value)| value.parse::<i64>().ok())
            .filter(|seconds| *seconds > 0)
            .unwrap_or(30) as u64;
        if seconds > MAX_SECONDS { return Err("CPU profile duration exceeds 120 seconds\n"); }
        Ok(Duration::from_secs(seconds))
    }

    fn collect(duration: Duration, cancel: mpsc::Receiver<()>) -> Result<Vec<u8>> {
        ensure!(matches!(cancel.try_recv(), Err(mpsc::TryRecvError::Empty)), "sampling cancelled");
        let guard = ProfilerGuardBuilder::default()
            .frequency(100)
            .blocklist(&["libc", "libgcc", "libpthread", "ld-linux", "linux-vdso"])
            .build()?;
        // Dropping the HTTP request's sender wakes this worker immediately.
        ensure!(matches!(cancel.recv_timeout(duration), Err(mpsc::RecvTimeoutError::Timeout)), "sampling cancelled");
        let report = guard.report().build()?;
        drop(guard);
        ensure!(matches!(cancel.try_recv(), Err(mpsc::TryRecvError::Empty)), "sampling cancelled");
        let profile = report.pprof()?;
        ensure!(profile.encoded_len() <= 16 * 1024 * 1024, "CPU profile exceeds output limit");
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&profile.encode_to_vec())?;
        Ok(gzip.finish()?)
    }

    use super::super::profile_error as error;

    pub(super) async fn profile(uri: &Uri) -> Reply {
        let duration = match duration(uri) {
            Ok(d) => d,
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        };
        let Ok(permit) = SLOT.try_acquire() else {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Could not enable CPU profiling: cpu profiling already in use\n");
        };
        let (cancel, receiver) = mpsc::channel();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            collect(duration, receiver)
        });
        let result = task.await;
        drop(cancel);
        let Ok(Ok(bytes)) = result else { return error(StatusCode::INTERNAL_SERVER_ERROR,"CPU profile unavailable\n"); };
        let mut res = reply(StatusCode::OK, bytes);
        res.headers_mut().insert(header::CONTENT_TYPE,header::HeaderValue::from_static("application/octet-stream"));
        res.headers_mut().insert(header::CONTENT_DISPOSITION,header::HeaderValue::from_static("attachment; filename=\"profile\""));
        res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS,header::HeaderValue::from_static("nosniff"));
        res
    }
}

pub(super) async fn profile(uri: &Uri) -> Reply {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    { supported::profile(uri).await }
    #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    { let _ = uri; reply(StatusCode::NOT_IMPLEMENTED,"CPU sampling unavailable on this target\n") }
}
