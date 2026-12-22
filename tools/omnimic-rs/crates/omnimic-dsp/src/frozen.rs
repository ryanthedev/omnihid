//! Detects an audio driver replaying a stale buffer.
//!
//! A hash of the last 16 samples proposes a period through a direct-mapped table. The
//! table may forget old positions, but one surviving entry is enough: the detector then
//! compares every new sample with the one a full period earlier.

pub const MIN_PERIOD: u32 = 16;
pub const MAX_PERIOD: u32 = 245_760;
pub const REQUIRED_MATCH: u32 = 9_600;
pub const REQUIRED_TRANSITIONS: u32 = 1_024;
pub const DEAD_SAMPLES: u32 = 96_000;
const HISTORY: usize = 1 << 18;
const TABLE_BITS: u32 = 17;
const GRAM: usize = 16;
const BASE: u64 = 0x9e37_79b9_7f4a_7c15;
const BASE_POW_GRAM: u64 = BASE.wrapping_pow(GRAM as u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frozen {
    pub period: u32,
}
#[derive(Debug, Clone, Copy)]
struct Candidate {
    period: u32,
    matched: u32,
    transitions: u32,
}

#[derive(Debug)]
pub struct FrozenDetector {
    history: Box<[u32]>,
    /// Sample counts at which each hash was last seen.
    table: Box<[u64]>,
    count: u64,
    /// `count` at the last reset. Older samples are never compared.
    origin: u64,
    hash: u64,
    candidate: Option<Candidate>,
    identical: u32,
}
impl Default for FrozenDetector {
    fn default() -> Self {
        Self::new()
    }
}
impl FrozenDetector {
    pub fn new() -> Self {
        Self {
            history: vec![0; HISTORY].into_boxed_slice(),
            table: vec![0; 1 << TABLE_BITS].into_boxed_slice(),
            count: 0,
            origin: 0,
            hash: 0,
            candidate: None,
            identical: 0,
        }
    }
    /// Takes one raw input sample. Returns the period for as long as the loop continues.
    pub fn push(&mut self, sample: f32) -> Option<Frozen> {
        // Signed zeros are both silence.
        let bits = if sample == 0. { 0 } else { sample.to_bits() };
        let fresh = self.count == self.origin;
        let changed = !fresh && bits != self.back(1);
        self.identical = if fresh || changed {
            1
        } else {
            self.identical.saturating_add(1)
        };
        let expired = self.back(GRAM as u64);
        self.hash = self
            .hash
            .wrapping_mul(BASE)
            .wrapping_add(u64::from(bits))
            .wrapping_sub(u64::from(expired).wrapping_mul(BASE_POW_GRAM));
        self.history[self.count as usize % HISTORY] = bits;
        self.count += 1;

        if let Some(mut candidate) = self.candidate {
            self.candidate = (self.back(1 + u64::from(candidate.period)) == bits).then(|| {
                candidate.matched = candidate.matched.saturating_add(1);
                candidate.transitions = candidate.transitions.saturating_add(u32::from(changed));
                candidate
            });
        }
        if self.count - self.origin >= GRAM as u64 {
            // Multiplying again spreads low-order input bits into the index bits.
            let slot = (self.hash ^ (self.hash >> 32)).wrapping_mul(BASE) >> (64 - TABLE_BITS);
            let seen = std::mem::replace(&mut self.table[slot as usize], self.count);
            if self.candidate.is_none() {
                self.candidate = self.propose(seen);
            }
        }
        self.candidate
            .filter(|c| c.matched >= REQUIRED_MATCH && c.transitions >= REQUIRED_TRANSITIONS)
            .map(|c| Frozen { period: c.period })
    }
    /// The bits `distance` samples back, where 1 is the newest.
    fn back(&self, distance: u64) -> u32 {
        self.history[self.count.wrapping_sub(distance) as usize % HISTORY]
    }
    fn propose(&self, seen: u64) -> Option<Candidate> {
        if seen < self.origin + GRAM as u64 {
            return None;
        }
        let period = u32::try_from(self.count - seen).ok()?;
        if !(MIN_PERIOD..=MAX_PERIOD).contains(&period) {
            return None;
        }
        (1..=GRAM as u64)
            .all(|d| self.back(d) == self.back(d + u64::from(period)))
            .then_some(Candidate {
                period,
                matched: GRAM as u32,
                transitions: 0,
            })
    }
    /// True after two seconds of one unchanging value, whether silence or DC.
    pub fn dead_input(&self) -> bool {
        self.identical >= DEAD_SAMPLES
    }
    /// Constant time. Earlier samples can no longer contribute to a match.
    pub fn reset(&mut self) {
        self.origin = self.count;
        self.candidate = None;
        self.identical = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn noise(seed: u32, len: usize) -> Vec<f32> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 8) as f32 / 8_388_608. - 1.
            })
            .collect()
    }
    #[test]
    fn finds_periods_across_the_range() {
        for period in [16, 17, 480, 512, 1_000, 48_000, 131_072, 150_001, 245_760] {
            let block = noise(9, period);
            let mut detector = FrozenDetector::new();
            for x in &block {
                assert_eq!(detector.push(*x), None);
            }
            let mut fired = None;
            for (n, x) in block.iter().cycle().take(12_000).enumerate() {
                if let Some(frozen) = detector.push(*x) {
                    assert_eq!(frozen.period as usize, period);
                    fired.get_or_insert(n);
                } else {
                    assert_eq!(fired, None);
                }
            }
            assert!(fired.is_some_and(|n| n >= 9_583), "{period}: {fired:?}");
        }
    }
    #[test]
    fn silence_dc_and_noise_never_freeze() {
        for level in [0., 0.25] {
            let mut detector = FrozenDetector::new();
            for n in 0..300_000 {
                assert_eq!(detector.push(level), None);
                assert_eq!(detector.dead_input(), n + 1 >= 96_000);
            }
            detector.push(0.5);
            assert!(!detector.dead_input());
        }
        let mut detector = FrozenDetector::new();
        for n in 0..200_000 {
            assert_eq!(detector.push(if n % 2 == 0 { 0. } else { -0. }), None);
        }
        assert!(detector.dead_input());
        let mut detector = FrozenDetector::new();
        for x in noise(3, 600_000) {
            assert_eq!(detector.push(x), None);
        }
    }
    #[test]
    fn sparse_loops_need_enough_transitions() {
        let mut detector = FrozenDetector::new();
        for n in 0..48_000 {
            assert_eq!(detector.push(if n % 480 == 0 { 0.5 } else { 0. }), None);
        }
    }
    #[test]
    fn recovers_and_forgets_on_reset() {
        let block = noise(5, 480);
        let mut detector = FrozenDetector::new();
        let mut latched = None;
        for x in block.iter().cycle().take(20_000) {
            latched = detector.push(*x);
        }
        assert_eq!(latched, Some(Frozen { period: 480 }));
        assert_eq!(detector.push(0.123), None);
        detector.reset();
        // Matching only what came before the reset must not count.
        let mut stream = block.iter().cycle();
        for x in stream.by_ref().take(480 + 9_000) {
            assert_eq!(detector.push(*x), None);
        }
        assert!(stream.take(2_000).any(|x| detector.push(*x).is_some()));
    }
}
