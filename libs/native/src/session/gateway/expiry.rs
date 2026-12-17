//! Optional native session cutoff based on the authenticated device leaf.
use crate::tls::Certificate;
use anyhow::{ensure, Context, Result};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
pub(super) struct Expiry(Option<SystemTime>);

impl Expiry {
    pub(super) fn new(enabled: bool, cert: Option<Certificate>) -> Result<Self> {
        if !enabled { return Ok(Self(None)); }
        let (_, end) = cert.and_then(|c| c.validity_period())
            .context("device certificate validity unavailable")?;
        Self::from_end(end)
    }

    fn from_end(end: i64) -> Result<Self> {
        // The full notAfter second is valid, matching the certificate view.
        let seconds = u64::try_from(end).context("device certificate already expired")?;
        let cutoff = UNIX_EPOCH.checked_add(Duration::from_secs(seconds + 1))
            .context("device certificate cutoff outside system clock range")?;
        Ok(Self(Some(cutoff)))
    }

    pub(super) fn check(self) -> Result<()> {
        if let Some(cutoff) = self.0 {
            ensure!(SystemTime::now() < cutoff, "device certificate expired");
        }
        Ok(())
    }

    pub(super) async fn elapsed(self) {
        let Some(cutoff) = self.0 else { return std::future::pending().await };
        // Re-evaluate the wall clock after each bounded sleep, including
        // when a machine resumes or its clock was adjusted.
        while let Ok(left) = cutoff.duration_since(SystemTime::now()) {
            if left.is_zero() { break; }
            tokio::time::sleep(left.min(Duration::from_secs(1))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expiry_cutoff_is_inclusive_and_fails_closed_without_a_date() {
        assert!(Expiry::new(true, None).is_err());
        assert!(Expiry::from_end(-1).is_err());
        let disabled = Expiry::new(false, None).unwrap();
        disabled.check().unwrap();
        assert!(futures::poll!(Box::pin(disabled.elapsed())).is_pending());
        let old = Expiry::from_end(23).unwrap();
        assert_eq!(old.0, Some(UNIX_EPOCH + Duration::from_secs(24)));
        assert!(old.check().is_err());
        old.elapsed().await;
    }
}
