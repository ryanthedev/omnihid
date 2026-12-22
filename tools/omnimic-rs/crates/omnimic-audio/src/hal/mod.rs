//! Direct CoreAudio HAL adapter.
mod device;
mod ioproc;
mod object;

pub use device::HalBackend;
pub use ioproc::HalStream;

use crate::backend::Clock;
use mach2::mach_time::{
    mach_absolute_time, mach_continuous_time, mach_timebase_info, mach_timebase_info_data_t,
};

/// Ratio of Mach ticks to nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timebase {
    numer: u32,
    denom: u32,
}
impl Timebase {
    pub(crate) fn new(numer: u32, denom: u32) -> Self {
        assert!(numer != 0 && denom != 0, "invalid Mach timebase");
        Self { numer, denom }
    }
    pub fn system() -> Self {
        let mut info = mach_timebase_info_data_t { numer: 0, denom: 0 };
        // SAFETY: `info` is a valid out-pointer. The call cannot fail for one, and
        // `new` rejects a zeroed result.
        unsafe { mach_timebase_info(&raw mut info) };
        Self::new(info.numer, info.denom)
    }
    fn scale(value: u64, by: u32, over: u32) -> u64 {
        u64::try_from(u128::from(value) * u128::from(by) / u128::from(over)).unwrap_or(u64::MAX)
    }
    /// Convert a host timestamp such as `AudioTimeStamp::mHostTime`.
    pub fn ticks_to_ns(self, ticks: u64) -> u64 {
        Self::scale(ticks, self.numer, self.denom)
    }
    pub fn ns_to_ticks(self, ns: u64) -> u64 {
        Self::scale(ns, self.denom, self.numer)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MachClock(Timebase);
impl MachClock {
    pub fn new() -> Self {
        Self(Timebase::system())
    }
}
impl Default for MachClock {
    fn default() -> Self {
        Self::new()
    }
}
impl Clock for MachClock {
    fn now_ns(&self) -> u64 {
        // SAFETY: reads a counter and has no preconditions.
        self.0.ticks_to_ns(unsafe { mach_absolute_time() })
    }
    fn continuous_ns(&self) -> u64 {
        // SAFETY: reads a counter and has no preconditions.
        self.0.ticks_to_ns(unsafe { mach_continuous_time() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timebase_scales_without_overflow() {
        let t = Timebase::new(125, 3);
        assert_eq!(t.ticks_to_ns(24_000_000), 1_000_000_000);
        assert_eq!(t.ns_to_ticks(1_000_000_000), 24_000_000);
        // Ten years of uptime overflows a 64-bit intermediate product.
        let ticks = 24_000_000 * 86_400 * 3_650;
        assert_eq!(t.ticks_to_ns(ticks), 1_000_000_000 * 86_400 * 3_650);
    }
    #[test]
    fn clock_is_monotonic_and_counts_sleep() {
        let clock = MachClock::new();
        let start = clock.now_ns();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(clock.now_ns() - start >= 5_000_000);
        assert!(clock.continuous_ns() >= start);
    }
}
