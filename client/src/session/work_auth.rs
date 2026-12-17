//! OIDC credential acquisition for one control session. A short gap during
//! file replacement must not hold an unauthenticated work stream open.
use anyhow::{anyhow, Result};
use frp_auth::Client;
use rfrp_client_state::WorkCredentials;
use std::{future::Future, io, sync::Mutex, time::Duration};
use tokio::time::{sleep, timeout};

const RETRY_MS: [u64; 3] = [50, 150, 300];
const TOKEN_BUDGET: Duration = Duration::from_secs(8);

#[derive(Default)]
pub(crate) struct WorkAuth(Mutex<WorkCredentials>);

struct Pending<'a>(&'a WorkAuth);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().pending -= 1;
    }
}

impl WorkAuth {
    pub(crate) fn snapshot(&self) -> WorkCredentials {
        *self.0.lock().unwrap()
    }

    pub(super) async fn token(&self, source: &Client) -> Result<String> {
        self.acquire(matches!(source, Client::File(_)), || source.token()).await
    }

    async fn acquire<F: Future<Output = Result<String>>>(
        &self, file: bool, mut read: impl FnMut() -> F,
    ) -> Result<String> {
        self.0.lock().unwrap().pending += 1;
        let _pending = Pending(self);
        let mut retried = false;
        let result = timeout(TOKEN_BUDGET, async {
            let mut delays = RETRY_MS.into_iter();
            loop {
                let error = match read().await {
                    Ok(value) => return Ok(value),
                    Err(error) => error,
                };
                if !file || !error.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                {
                    return Err(error);
                }
                let Some(delay) = delays.next() else { return Err(error) };
                sleep(Duration::from_millis(delay)).await;
                let mut stats = self.0.lock().unwrap();
                stats.retries = stats.retries.saturating_add(1);
                retried = true;
            }
        }).await;
        // Keep logs and status independent of file names, issuer URLs,
        // helper output, and any details in an upstream error response.
        let mut stats = self.0.lock().unwrap();
        match result {
            Ok(Ok(value)) => {
                stats.acquired = stats.acquired.saturating_add(1);
                if retried { stats.recovered = stats.recovered.saturating_add(1); }
                Ok(value)
            }
            _ => {
                stats.failed = stats.failed.saturating_add(1);
                Err(anyhow!("OIDC work credential unavailable"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    fn missing() -> anyhow::Error {
        anyhow::Error::from(io::Error::from(io::ErrorKind::NotFound)).context("private path")
    }

    #[tokio::test(start_paused = true)]
    async fn missing_file_has_a_finite_retry_budget_and_no_error_details() {
        let auth = WorkAuth::default();
        let start = Instant::now();
        let err = auth.acquire(true, || async { Err(missing()) }).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        assert_eq!(format!("{err:#}"), "OIDC work credential unavailable");
        let s = auth.snapshot();
        assert_eq!((s.retries, s.pending, s.failed, s.recovered, s.acquired), (3,0,1,0,0));
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_counts_one_request_and_never_reuses_a_token() {
        let auth = WorkAuth::default();
        let mut reads = 0;
        let value = auth.acquire(true, || {
            reads += 1;
            std::future::ready(if reads == 3 { Ok("first".to_owned()) } else { Err(missing()) })
        }).await.unwrap();
        assert_eq!(value, "first");
        assert_eq!(auth.acquire(true, || async { Ok("next".to_owned()) }).await.unwrap(), "next");
        let s = auth.snapshot();
        assert_eq!((s.retries, s.pending, s.failed, s.recovered, s.acquired), (2,0,0,1,2));
    }

    #[tokio::test(start_paused = true)]
    async fn other_sources_and_permanent_errors_are_not_retried() {
        let auth = WorkAuth::default();
        assert!(auth.acquire(false, || async { Err(missing()) }).await.is_err());
        assert!(auth.acquire(true, || async { Err(io::Error::from(io::ErrorKind::PermissionDenied).into()) }).await.is_err());
        assert!(auth.acquire(true, || async { Err(anyhow!("empty")) }).await.is_err());
        let s = auth.snapshot();
        assert_eq!((s.failed, s.retries, s.pending), (3,0,0));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_and_deadline_release_pending_requests() {
        let auth = WorkAuth::default();
        let mut pending = Box::pin(auth.acquire(true, || async { Err(missing()) }));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(auth.snapshot().pending, 1);
        drop(pending);
        assert_eq!(auth.snapshot().pending, 0);
        let start = Instant::now();
        assert!(auth.acquire(true, std::future::pending).await.is_err());
        assert_eq!(start.elapsed(), TOKEN_BUDGET);
        let s = auth.snapshot();
        assert_eq!((s.failed, s.retries, s.pending), (1,0,0));
    }
}
