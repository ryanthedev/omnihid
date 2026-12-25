//! When blocks leave the DSP thread with a microphone that delivers 512 samples at a time,
//! like the Studio's RØDE PodMic USB. For simulations of what comes after that thread.
use std::collections::VecDeque;

/// Samples per microphone callback.
pub const CALLBACK: usize = 512;
const BLOCK: u64 = 480;

/// xorshift64
pub struct Random(u64);
impl Random {
    pub fn new(seed: u64) -> Self {
        Self(0x9e37_79b9_7f4a_7c15 ^ seed)
    }
    /// From 0 to `max`.
    pub fn up_to(&mut self, max: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % (max + 1)
    }
}

/// All times are in microseconds.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// The first look of the DSP thread for a finished block. It looks every millisecond.
    pub poll: u64,
    /// How late a callback may run.
    pub jitter: u64,
    /// How long the denoiser holds back a second block from the same callback.
    pub inference: u64,
    /// By how much the microphone's clock is slower than the system's, in ppm.
    pub slow_ppm: u64,
}

/// Yields when each block leaves the DSP thread.
pub struct Blocks {
    timing: Timing,
    random: Random,
    callbacks: u64,
    /// Samples that wait for the rest of their block.
    pending: u64,
    /// Samples from before this are not for the current route.
    since: u64,
    ready: VecDeque<u64>,
    /// Until then, the denoiser is busy with the previous block.
    busy: u64,
    /// When the last blocks left, some of which may still be to come.
    left: [Option<u64>; 4],
}
impl Blocks {
    pub fn new(timing: Timing) -> Self {
        Self {
            timing,
            random: Random::new(timing.poll),
            callbacks: 0,
            pending: 0,
            since: 0,
            ready: VecDeque::new(),
            busy: 0,
            left: [None; 4],
        }
    }
    /// When the microphone has recorded `samples`.
    fn recorded(&self, samples: u64) -> u64 {
        samples * (1_000_000 + self.timing.slow_ppm) / 48_000
    }
    /// The DSP thread's first look at or after `at`.
    fn look(&self, at: u64) -> u64 {
        at + (self.timing.poll + 1000 - at % 1000) % 1000
    }
    /// The route changes at `now`, so blocks that have not left yet are given up.
    pub fn reroute(&mut self, now: u64) {
        while self.left[0].is_none_or(|at| at <= now) {
            self.callback();
        }
        // While it waits for the denoiser, the DSP thread does not notice.
        let left = self.left.iter().flatten().filter(|at| **at <= now).max();
        self.busy = left.map_or(0, |at| at + self.timing.inference);
        self.since = self.look(now.max(self.busy));
        self.pending = 0;
        self.ready.clear();
        // Go on with the callback that has the first samples for the new route.
        while self.recorded(self.callbacks * CALLBACK as u64) > self.since {
            self.callbacks -= 1;
        }
        while self.recorded((self.callbacks + 1) * CALLBACK as u64) <= self.since {
            self.callbacks += 1;
        }
    }
    fn callback(&mut self) {
        let first = self.callbacks * CALLBACK as u64;
        self.callbacks += 1;
        let end = first + CALLBACK as u64;
        let current = |n: &u64| self.recorded(*n) >= self.since;
        self.pending += end - (first..end).find(current).unwrap_or(end);
        let runs = self.recorded(end) + self.random.up_to(self.timing.jitter);
        while self.pending >= BLOCK {
            self.pending -= BLOCK;
            let leaves = self.look(runs.max(self.busy));
            self.busy = leaves + self.timing.inference;
            self.left.rotate_right(1);
            self.left[0] = Some(leaves);
            self.ready.push_back(leaves);
        }
    }
}
impl Iterator for Blocks {
    type Item = u64;
    fn next(&mut self) -> Option<u64> {
        while self.ready.is_empty() {
            self.callback();
        }
        self.ready.pop_front()
    }
}
