use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

pub const TICK: Duration = Duration::from_secs(1);
const FLOOR_KBPS: u32 = 500;
const MAX_LOSS: f32 = 0.10;
const CLEAN_LOSS: f32 = 0.02;
const MAX_WAIT: Duration = Duration::from_millis(150);
const CUT_EVERY: Duration = Duration::from_secs(2);
const RAISE_EVERY: Duration = Duration::from_secs(5);
const RAISE_AFTER: Duration = Duration::from_secs(10);
const RAISE_AFTER_FAILING: Duration = Duration::from_secs(120);

#[derive(Default)]
pub struct Shared {
    pub max_kbps: AtomicU32,
    pub target_kbps: AtomicU32,
}

#[derive(Clone, Copy, Default)]
pub struct Sample {
    pub sent_kbps: u32,
    pub loss: f32,
    pub queued: Duration,
}

pub struct Controller {
    max: u32,
    target: u32,
    trouble_at: Instant,
    cut_at: Option<Instant>,
    raised_at: Option<Instant>,
    raise_after: Duration,
}

impl Controller {
    pub fn new(max: u32, target: u32, now: Instant) -> Self {
        Self { max, target, trouble_at: now, cut_at: None, raised_at: None, raise_after: RAISE_AFTER }
    }

    pub fn update(&mut self, now: Instant, sample: Sample) -> Option<u32> {
        let within = |at: Option<Instant>, time| at.is_some_and(|at| now - at < time);
        let before = self.target;
        if sample.loss > MAX_LOSS || sample.queued > MAX_WAIT {
            self.trouble_at = now;
            if within(self.cut_at, CUT_EVERY) {
                return None;
            }
            if self.cut_at < self.raised_at {
                self.raise_after = if within(self.raised_at, RAISE_AFTER) {
                    (self.raise_after * 2).min(RAISE_AFTER_FAILING)
                } else {
                    RAISE_AFTER
                };
            }
            self.cut_at = Some(now);
            let delivered = sample.sent_kbps as f32 * (1.0 - sample.loss);
            let goal = (delivered * 0.85) as u32;
            self.target = goal.clamp(self.target / 2, self.target * 85 / 100).max(FLOOR_KBPS.min(self.max));
        } else if sample.loss > CLEAN_LOSS {
            self.trouble_at = now;
        } else if now - self.trouble_at >= self.raise_after
            && !within(self.raised_at, RAISE_EVERY)
            && sample.sent_kbps >= self.target / 2
        {
            self.target = (self.target + self.target * 15 / 100).min(self.max);
            if self.target != before {
                self.raised_at = Some(now);
            }
        }
        (self.target != before).then_some(self.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Link {
        controller: Controller,
        target: u32,
        now: Instant,
    }

    impl Link {
        fn new() -> Self {
            let now = Instant::now();
            Self { controller: Controller::new(8000, 8000, now), target: 8000, now }
        }

        fn run(&mut self, seconds: u32, capacity: u32) -> Vec<u32> {
            (0..seconds).filter_map(|_| {
                let sent = self.target.min(capacity);
                let queued = Duration::from_millis(if self.target > capacity { 400 } else { 5 });
                self.step(Sample { sent_kbps: sent, loss: 0.0, queued })
            }).collect()
        }

        fn step(&mut self, sample: Sample) -> Option<u32> {
            self.now += TICK;
            let change = self.controller.update(self.now, sample);
            self.target = change.unwrap_or(self.target);
            change
        }
    }

    #[test]
    fn stays_put_on_a_good_connection() {
        assert!(Link::new().run(600, 20_000).is_empty());
    }

    #[test]
    fn drops_fast_and_recovers() {
        let mut link = Link::new();
        link.run(5, 1500);
        assert!((1000..=1500).contains(&link.target), "{}", link.target);
        assert!(link.run(9, 20_000).is_empty());
        link.run(90, 20_000);
        assert_eq!(link.target, 8000);
    }

    #[test]
    fn changes_rarely_on_a_steady_slow_connection() {
        let mut link = Link::new();
        link.run(120, 3000);
        let changes = link.run(600, 3000);
        assert!(changes.len() <= 20, "{} changes: {changes:?}", changes.len());
        assert!(changes.iter().all(|&kbps| (2000..=3450).contains(&kbps)), "{changes:?}");
    }

    #[test]
    fn a_little_loss_neither_cuts_nor_raises() {
        let mut link = Link::new();
        link.run(5, 3000);
        let sample = Sample { sent_kbps: link.target, loss: 0.05, queued: Duration::ZERO };
        assert!((0..60).all(|_| link.step(sample).is_none()));
    }

    #[test]
    fn heavy_loss_cuts_to_what_arrives() {
        let sample = Sample { sent_kbps: 8000, loss: 0.25, queued: Duration::ZERO };
        assert_eq!(Link::new().step(sample), Some(5100));
    }

    #[test]
    fn a_quiet_picture_does_not_raise() {
        let mut link = Link::new();
        link.run(5, 3000);
        let sample = Sample { sent_kbps: 100, ..Default::default() };
        assert!((0..60).all(|_| link.step(sample).is_none()));
    }

    #[test]
    fn never_goes_below_the_floor() {
        let mut link = Link::new();
        link.run(60, 100);
        assert_eq!(link.target, FLOOR_KBPS);
    }
}
