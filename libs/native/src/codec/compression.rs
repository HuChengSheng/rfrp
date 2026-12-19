//! One encoder per outbound stream or datagram association. A receiver only
//! needs the frame tag and the permission to accept compressed data.
use super::{Compression, MIN_COMPRESS};

pub(super) fn worth_sending(plain: usize, encoded: usize) -> bool {
    // Both lengths are bounded by a single work block and its zstd bound.
    encoded * 10 <= plain * 9
}

pub(super) enum Attempt {
    Regular,
    Early,
}

pub(crate) struct Encoder {
    mode: Compression,
    previous: usize,
    misses: u8,
    remaining: u8,
    probed: bool,
}

impl Encoder {
    pub(crate) fn new(mode: Compression) -> Self {
        Self {
            mode,
            previous: 0,
            misses: 0,
            remaining: 0,
            probed: false,
        }
    }

    pub(super) fn next_attempt(&mut self, len: usize) -> Option<Attempt> {
        if len < MIN_COMPRESS || self.mode == Compression::Off {
            return None;
        }
        if self.mode == Compression::On {
            return Some(Attempt::Regular);
        }
        let previous = std::mem::replace(&mut self.previous, len);
        if self.remaining == 0 {
            return Some(Attempt::Regular);
        }
        // An early attempt replaces one skip. If no worker is available,
        // leave the original schedule and the early probe opportunity intact.
        self.remaining -= 1;
        if !self.probed && len.max(previous) >= 2 * len.min(previous) {
            Some(Attempt::Early)
        } else {
            None
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new(self.mode);
    }

    // Only completed compression attempts can change the backoff level.
    pub(super) fn record(&mut self, attempt: Attempt, success: bool) {
        if self.mode != Compression::Auto {
            return;
        }
        if success {
            self.reset();
        } else if matches!(attempt, Attempt::Early) {
            self.probed = true;
        } else {
            self.misses = (self.misses + 1).min(4);
            self.remaining = match self.misses {
                1 => 0,
                2 => 2,
                3 => 4,
                _ => 8,
            };
            self.probed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compression_threshold_and_explicit_modes() {
        assert!(worth_sending(10240, 9216));
        assert!(!worth_sending(10240, 9217));
        assert!(worth_sending(1024, 921));
        assert!(!worth_sending(1024, 922));
        for mode in [Compression::On, Compression::Auto, Compression::Off] {
            let mut encoder = Encoder::new(mode);
            for len in [0, 1, 1023] {
                assert!(encoder.next_attempt(len).is_none());
            }
            assert_eq!(encoder.next_attempt(1024).is_some(), mode.enabled());
        }
        let mut on = Encoder::new(Compression::On);
        for _ in 0..32 {
            let attempt = on.next_attempt(1024).unwrap();
            on.record(attempt, false);
        }
    }

    #[test]
    fn auto_probes_after_two_four_then_eight_misses_per_direction() {
        let mut up = Encoder::new(Compression::Auto);
        let mut down = Encoder::new(Compression::Auto);
        let mut attempts = Vec::new();
        for i in 1..=28 {
            if let Some(attempt) = up.next_attempt(4096) {
                attempts.push(i);
                up.record(attempt, i == 28);
            }
            let attempt = down.next_attempt(4096).unwrap();
            down.record(attempt, true);
        }
        assert_eq!(attempts, [1, 2, 5, 10, 19, 28]);
        let attempt = up.next_attempt(4096).unwrap();
        up.record(attempt, false);
        assert!(up.next_attempt(4096).is_some());
    }

    fn skipping() -> Encoder {
        let mut encoder = Encoder::new(Compression::Auto);
        for _ in 0..2 {
            let attempt = encoder.next_attempt(4096).unwrap();
            encoder.record(attempt, false);
        }
        encoder
    }

    #[test]
    fn early_attempt_preserves_schedule_until_success() {
        let mut encoder = skipping();
        assert!(encoder.next_attempt(1023).is_none());
        let attempt = encoder.next_attempt(2048).unwrap();
        assert!(matches!(attempt, Attempt::Early));
        encoder.record(attempt, false);
        assert!(encoder.next_attempt(8192).is_none());
        let attempt = encoder.next_attempt(8192).unwrap();
        assert!(matches!(attempt, Attempt::Regular));
        encoder.record(attempt, false);
        assert_eq!(encoder.remaining, 4);
        assert!(encoder.next_attempt(8191).is_none());
        let attempt = encoder.next_attempt(16382).unwrap();
        assert!(matches!(attempt, Attempt::Early));
        encoder.record(attempt, true);
        assert_eq!(encoder.remaining, 0);
        assert!(encoder.next_attempt(16382).is_some());
    }

    #[test]
    fn busy_workers_do_not_spend_a_probe_or_escalate_backoff() {
        let mut encoder = skipping();
        // A failed try_acquire never calls record.
        assert!(matches!(encoder.next_attempt(8192), Some(Attempt::Early)));
        assert!(matches!(encoder.next_attempt(4096), Some(Attempt::Early)));
        assert!(matches!(encoder.next_attempt(4096), Some(Attempt::Regular)));
        assert!(matches!(encoder.next_attempt(4096), Some(Attempt::Regular)));
        assert_eq!(encoder.misses, 2);
    }
}
