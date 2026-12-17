//! Each control session owns its registration timers.
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use tokio::time::{sleep_until, Instant};

const WAIT_RESPONSE: Duration = Duration::from_secs(20);
const AFTER_REJECTION: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 64;

#[derive(Default)]
struct Entry {
    // Both wire versions acknowledge NewProxy in order, with a name but no
    // request ID. Retired attempts form a prefix of the outstanding requests.
    retired: usize,
    waiting: usize,
    deadline: Option<Instant>,
    // Preserve a gateway rejection's original backoff across a failed probe.
    paused: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Registrations {
    entries: HashMap<String, Entry>,
    deadlines: BTreeSet<(Instant, String)>,
}

impl Registrations {
    pub(super) fn deadline(&self, name: &str) -> Option<Instant> {
        self.entries.get(name)?.deadline
    }

    fn schedule(&mut self, name: &str, deadline: Option<Instant>) {
        let entry = self.entries.get_mut(name).expect("tracked registration");
        if let Some(previous) = entry.deadline.take() {
            self.deadlines.remove(&(previous, name.to_owned()));
        }
        if let Some(at) = deadline {
            self.deadlines.insert((at, name.to_owned()));
            entry.deadline = Some(at);
        } else if entry.retired + entry.waiting == 0 {
            self.entries.remove(name);
        }
    }

    pub(super) fn check_capacity(&self, name: &str) -> Result<()> {
        if let Some(entry) = self.entries.get(name) {
            ensure!(entry.waiting + entry.retired < MAX_PENDING,
                "gateway has not acknowledged proxy registrations");
        }
        Ok(())
    }

    pub(super) fn sent(&mut self, name: &str, now: Instant) {
        self.entries.entry(name.to_owned()).or_default().waiting += 1;
        self.schedule(name, Some(now + WAIT_RESPONSE));
    }

    pub(super) fn cancel(&mut self, name: &str) {
        if let Some(entry) = self.entries.get_mut(name) {
            entry.retired += std::mem::take(&mut entry.waiting);
            entry.paused = None;
            self.schedule(name, None);
        }
    }

    /// A rejected registration has no active mapping to withdraw. Keep the
    /// error and the retry time, but do not retry while the backend is down.
    pub(super) fn pause_rejected(&mut self, name: &str) -> bool {
        let Some(entry) = self.entries.get_mut(name) else { return false };
        if entry.waiting != 0 { return false; }
        let Some(at) = entry.deadline.take() else { return false };
        self.deadlines.remove(&(at, name.to_owned()));
        entry.paused = Some(at);
        true
    }

    pub(super) fn resume_rejected(&mut self, name: &str) -> Option<Instant> {
        let at = self.entries.get_mut(name)?.paused.take()?;
        self.schedule(name, Some(at));
        Some(at)
    }

    /// Only a response that resolves the current registration changes status.
    pub(super) fn response(&mut self, name: &str, success: bool, now: Instant) -> Result<bool> {
        let entry = self.entries.get_mut(name).context("unsolicited proxy response")?;
        if entry.retired != 0 {
            entry.retired -= 1;
            if entry.retired == 0 && entry.deadline.is_none() {
                self.entries.remove(name);
            }
            return Ok(false);
        }
        ensure!(entry.waiting > 0, "unexpected proxy response");
        entry.waiting -= 1;
        if success {
            // A retry may already be queued. Its duplicate-name error must
            // never demote an already running proxy.
            self.cancel(name);
        } else if entry.waiting > 0 {
            // Another attempt is still in flight and may have succeeded.
            return Ok(false);
        } else {
            self.schedule(name, Some(now + AFTER_REJECTION));
        }
        Ok(true)
    }

    // Cancellation-safe inside select!: only sent() advances the deadline.
    pub(super) async fn next_retry(&self) -> (String, bool) {
        let Some((at, name)) = self.deadlines.first() else {
            return std::future::pending().await;
        };
        sleep_until(*at).await;
        (name.clone(), self.entries[name].waiting > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_recovery_cannot_bypass_or_restart_a_rejection_deadline() {
        let mut regs = Registrations::default();
        let now = Instant::now();
        regs.sent("docs", now);
        assert!(!regs.pause_rejected("docs"));
        assert!(regs.response("docs", false, now).unwrap());
        let deadline = now + AFTER_REJECTION;
        for _ in 0..2 {
            assert!(regs.pause_rejected("docs"));
            assert!(regs.deadlines.is_empty());
            assert_eq!(regs.deadline("docs"), None);
            assert_eq!(regs.resume_rejected("docs"), Some(deadline));
            assert_eq!(regs.deadlines.len(), 1);
        }
        assert!(regs.pause_rejected("docs"));
        regs.cancel("docs");
        assert_eq!(regs.resume_rejected("docs"), None);
        assert!(regs.entries.is_empty() && regs.deadlines.is_empty());
    }

    #[test]
    fn each_rejection_has_its_own_deadline_and_cancellation() {
        let mut regs = Registrations::default();
        let t = Instant::now();
        for (name, offset) in [("first", 2), ("second", 12)] {
            regs.sent(name, t);
            let response = t + Duration::from_secs(offset);
            assert!(regs.response(name, false, response).unwrap());
            assert!(regs.deadlines.contains(&(response + AFTER_REJECTION, name.to_owned())));
            assert!(regs.response(name, true, response).is_err());
        }
        regs.cancel("first");
        assert_eq!(regs.deadlines.len(), 1);
        assert_eq!(regs.deadlines.first().unwrap().1, "second");
        regs.sent("second", t + Duration::from_secs(42));
        assert!(regs.response("second", true, t + Duration::from_secs(43)).unwrap());
        assert!(regs.deadlines.is_empty() && regs.entries.is_empty());
    }

    #[test]
    fn late_acknowledgements_cannot_cross_withdrawal_or_overwrite_success() {
        let mut regs = Registrations::default();
        let t = Instant::now();
        for _ in 0..2 {
            regs.sent("app", t);
            regs.sent("app", t + WAIT_RESPONSE);
            regs.cancel("app");
        }
        assert!(regs.deadlines.is_empty());
        regs.sent("app", t);
        regs.sent("app", t + WAIT_RESPONSE);
        for success in [true, false, false, true] {
            assert!(!regs.response("app", success, t).unwrap());
        }
        assert!(regs.response("app", true, t).unwrap());
        assert!(regs.deadlines.is_empty());
        assert!(!regs.response("app", false, t).unwrap());
        assert!(regs.entries.is_empty());
        assert!(regs.response("app", true, t).is_err());
    }

    #[test]
    fn rejection_before_retry_success_does_not_schedule_a_third_attempt() {
        let mut regs = Registrations::default();
        let t = Instant::now();
        regs.sent("app", t);
        regs.sent("app", t + WAIT_RESPONSE);
        let latest = t + WAIT_RESPONSE + WAIT_RESPONSE;
        assert!(!regs.response("app", false, latest).unwrap());
        assert_eq!(regs.deadlines.first().unwrap().0, latest);
        assert!(regs.response("app", true, latest).unwrap());
        assert!(regs.deadlines.is_empty() && regs.entries.is_empty());
    }

    #[test]
    fn unanswered_attempts_stay_bounded_across_withdrawals() {
        let mut regs = Registrations::default();
        let t = Instant::now();
        for _ in 0..MAX_PENDING {
            regs.check_capacity("app").unwrap();
            regs.sent("app", t);
            regs.cancel("app");
        }
        assert!(regs.check_capacity("app").is_err());
        assert!(regs.check_capacity("other").is_ok());
        for _ in 0..MAX_PENDING {
            assert!(!regs.response("app", false, t).unwrap());
        }
        assert!(regs.deadlines.is_empty() && regs.entries.is_empty());
    }
}
