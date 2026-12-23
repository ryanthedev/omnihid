//! Time that notices when the system slept.

/// Rounding error when comparing readings of the two clocks.
pub const ROUNDING_NS: u64 = 1000;

pub trait Clock {
    /// Monotonic time that stops during system sleep.
    fn now_ns(&self) -> u64;
    /// Monotonic time that includes system sleep.
    fn continuous_ns(&self) -> u64;
}

/// A time on the continuous clock that also tells whether the system slept since an
/// earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    ns: u64,
    /// Bounds on the total time slept until now. The clocks cannot be read together, so
    /// plainly subtracting them would take every pause in between for a sleep.
    slept_ns: (u64, u64),
}
impl Moment {
    pub fn now(clock: &impl Clock) -> Self {
        let before = clock.now_ns();
        let continuous = clock.continuous_ns();
        Self::from_readings(before, continuous, clock.now_ns())
    }
    /// From a continuous reading taken between two monotonic ones.
    pub fn from_readings(before_ns: u64, continuous_ns: u64, after_ns: u64) -> Self {
        Self {
            ns: continuous_ns,
            slept_ns: (
                continuous_ns.saturating_sub(after_ns),
                continuous_ns.saturating_sub(before_ns),
            ),
        }
    }
    pub fn continuous_ns(&self) -> u64 {
        self.ns
    }
    pub fn us(&self) -> u64 {
        self.ns / 1000
    }
    pub fn slept_since(&self, earlier: &Self) -> bool {
        self.slept_beyond(earlier.slept_ns.1)
    }
    /// Whether more was slept than an earlier upper bound allows.
    pub(crate) fn slept_beyond(&self, bound_ns: u64) -> bool {
        self.slept_ns.0 > bound_ns.saturating_add(ROUNDING_NS)
    }
    pub(crate) fn slept_at_most(&self) -> u64 {
        self.slept_ns.1
    }
    /// Without a sleep since `earlier`, the upper bound from then still holds. Keeping the
    /// lower one means that a sleep hidden by an inexact reading is noticed later.
    #[must_use]
    pub fn following(mut self, earlier: &Self) -> Self {
        if !self.slept_since(earlier) {
            self.slept_ns.1 = self.slept_ns.1.min(earlier.slept_ns.1);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_between_readings_is_not_a_sleep() {
        let start = Moment::from_readings(100, 100, 100);
        // Preempted for a second between the first two readings.
        let paused = Moment::from_readings(200, 1_000_000_200, 1_000_000_200);
        assert!(!paused.slept_since(&start));
        assert_eq!(paused.continuous_ns(), 1_000_000_200);
        assert_eq!(paused.us(), 1_000_000);
    }
    #[test]
    fn sleep_counts_only_beyond_the_rounding_error() {
        let start = Moment::from_readings(0, 0, 0);
        let slept = |ns| Moment::from_readings(5000, 5000 + ns, 5000);
        assert!(!slept(ROUNDING_NS).slept_since(&start));
        assert!(slept(ROUNDING_NS + 1).slept_since(&start));
    }
    #[test]
    fn a_sleep_hidden_by_an_inexact_reading_is_noticed_later() {
        let start = Moment::from_readings(0, 0, 0);
        // Slept 5 ms, but the readings are 10 ms apart and cannot tell.
        let vague = Moment::from_readings(0, 15_000_000, 10_000_000);
        let vague = Moment {
            slept_ns: (0, vague.slept_ns.1),
            ..vague
        }
        .following(&start);
        let exact = Moment::from_readings(20_000_000, 25_000_000, 20_000_000);
        assert!(exact.slept_since(&vague));
    }
}
