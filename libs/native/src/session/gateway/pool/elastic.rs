//! Per-session target controller. Only the gateway's control loop mutates it.
use super::{Duration, Instant};

const STEPS: [usize; 4] = [1, 4, 10, 16];
const WINDOW: Duration = Duration::from_secs(60);
const BURST: Duration = Duration::from_secs(1);

pub(super) struct Elastic {
    pub target: usize,
    pub epoch: u64,
    miss: Option<Instant>,
    next_growth: Instant,
    last_busy: [Instant; 3],
    previous_gap: usize,
}

impl Elastic {
    pub fn new(now: Instant) -> Self {
        Self { target: 0, epoch: 0, miss: None, next_growth: now, last_busy: [now;3], previous_gap: 0 }
    }

    pub fn reset(&mut self, target: usize, now: Instant) {
        self.target = target;
        self.miss = None;
        self.last_busy = [now;3];
        self.previous_gap = target;
    }

    // Reset a threshold when either side of a transition exceeds it. Even a
    // short checkout between sweep ticks must be reflected in the next window.
    pub fn observe(&mut self, idle: usize, now: Instant) {
        let gap = self.target.saturating_sub(idle);
        let peak = gap.max(self.previous_gap);
        for (i, step) in STEPS[..3].iter().enumerate() {
            if peak > step.saturating_sub(2) { self.last_busy[i] = now; }
        }
        self.previous_gap = gap;
    }

    pub fn miss(&mut self, limit: usize, now: Instant) -> Option<usize> {
        self.last_busy = [now;3];
        if self.target == 0 || self.target >= limit || now < self.next_growth { return None; }
        let prior = self.miss.replace(now)?;
        if now.duration_since(prior) > BURST { return None; }
        self.miss = None;
        self.next_growth = now + BURST;
        STEPS.into_iter().find(|&n| n > self.target).map(|n| n.min(limit))
    }

    pub fn shrink(&self, now: Instant) -> Option<usize> {
        STEPS.into_iter().zip(self.last_busy).find_map(|(step, last)| {
            (step < self.target && self.previous_gap <= step.saturating_sub(2)
                && now.duration_since(last) >= WINDOW).then_some(step)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_limits_bursts_and_cooldown() {
        for cap in 0..=16 {
            let mut now = Instant::now();
            let mut pool = Elastic::new(now);
            pool.reset(cap.min(1),now);
            for step in [4,10,16] {
                assert!(pool.miss(cap, now).is_none());
                let target = pool.miss(cap, now);
                if pool.target == cap { assert!(target.is_none()); break; }
                assert_eq!(target, Some(step.min(cap)));
                pool.reset(target.unwrap(),now);
                assert!(pool.miss(cap,now).is_none());
                now += BURST;
            }
            assert_eq!(pool.target,cap);
        }
    }

    #[test]
    fn cross_step_shrink_uses_minimum_idle_not_final_sample() {
        let t = Instant::now();
        for target in 1..=16 {
            for idle in 0..=target {
                let mut p = Elastic::new(t);
                p.reset(target,t);
                p.observe(target,t);
                p.observe(idle,t+Duration::from_secs(30));
                p.observe(target,t+Duration::from_secs(31));
                assert_eq!(p.shrink(t+WINDOW-Duration::from_millis(1)),None);
                let expected = match target-idle { 0=>1,1..=2=>4,3..=8=>10,_=>16 };
                assert_eq!(p.shrink(t+WINDOW), (expected<target).then_some(expected));
            }
        }
        let mut p = Elastic::new(t);
        p.reset(16,t);
        p.observe(16,t);
        p.observe(14,t+Duration::from_secs(59));
        p.observe(16,t+Duration::from_secs(59));
        assert_eq!(p.shrink(t+WINDOW),Some(4));
        p.miss(16,t+Duration::from_secs(59));
        assert_eq!(p.shrink(t+WINDOW),None);
    }
}
