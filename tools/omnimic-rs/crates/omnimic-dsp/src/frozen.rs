//! Detects an audio driver replaying a stale buffer.
//!
//! A rolling hash covers the last [`REQUIRED_MATCH`] samples, and a direct-mapped table
//! remembers where each hash was last seen. The latest place the whole window occurred
//! gives the true period, however often shorter patterns recur inside the loop. The table
//! may forget old positions, but one surviving entry is enough: the detector compares the
//! window sample by sample, a few per push, and then follows the loop as it continues.

pub const MIN_PERIOD: u32 = 16;
pub const MAX_PERIOD: u32 = 245_760;
pub const REQUIRED_MATCH: u32 = 9_600;
pub const REQUIRED_TRANSITIONS: u32 = 1_024;
pub const DEAD_SAMPLES: u32 = 96_000;
const HISTORY: usize = 1 << 18;
const TABLE_BITS: u32 = 17;
const WINDOW: u64 = REQUIRED_MATCH as u64;
/// Older samples compared per push, so a proposal is settled within 150 samples.
const CHECKS: u64 = 64;
const BASE: u64 = 0x9e37_79b9_7f4a_7c15;
const BASE_POW_WINDOW: u64 = BASE.wrapping_pow(REQUIRED_MATCH);

// The oldest sample a check can read must still be in the history.
const _: () = assert!(WINDOW + WINDOW / CHECKS + MAX_PERIOD as u64 + 1 < HISTORY as u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frozen {
    pub period: u32,
}
/// Where a window hash was last seen. The tag rejects most slot collisions.
#[derive(Debug, Clone, Copy, Default)]
struct Seen {
    count: u64,
    tag: u64,
}
#[derive(Debug, Clone, Copy)]
struct Candidate {
    period: u32,
    /// `count` when proposed. The window ends here.
    end: u64,
    /// Samples of the window compared so far, newest first.
    checked: u64,
    /// Bit changes among all matching samples.
    transitions: u32,
}

#[derive(Debug)]
pub struct FrozenDetector {
    history: Box<[u32]>,
    table: Box<[Seen]>,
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
/// Spread sample bits over the whole word. Floats made from integer PCM have constant
/// low bits, which would otherwise weaken the hash. Zero maps to zero, so the blank
/// initial history has hash zero.
fn mix(bits: u32) -> u64 {
    let x = u64::from(bits).wrapping_mul(BASE);
    (x ^ (x >> 32)).wrapping_mul(BASE)
}
impl FrozenDetector {
    pub fn new() -> Self {
        Self {
            history: vec![0; HISTORY].into_boxed_slice(),
            table: vec![Seen::default(); 1 << TABLE_BITS].into_boxed_slice(),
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
        let changed = !fresh && bits != self.at(self.count.wrapping_sub(1));
        self.identical = if fresh || changed {
            1
        } else {
            self.identical.saturating_add(1)
        };
        let expired = self.at(self.count.wrapping_sub(WINDOW));
        self.hash = self
            .hash
            .wrapping_mul(BASE)
            .wrapping_add(mix(bits))
            .wrapping_sub(mix(expired).wrapping_mul(BASE_POW_WINDOW));
        self.history[self.count as usize % HISTORY] = bits;
        self.count += 1;

        if let Some(candidate) = self.candidate {
            self.candidate = self.follow(candidate, bits, changed);
        }
        if self.count - self.origin >= WINDOW {
            // Multiplying again spreads low-order input bits into the index bits.
            let tag = (self.hash ^ (self.hash >> 32)).wrapping_mul(BASE);
            let slot = &mut self.table[(tag >> (64 - TABLE_BITS)) as usize];
            let count = self.count;
            let seen = std::mem::replace(slot, Seen { count, tag });
            if self.candidate.is_none() && seen.tag == tag {
                self.candidate = self.propose(seen.count);
            }
        }
        self.candidate
            .filter(|c| c.checked == WINDOW && c.transitions >= REQUIRED_TRANSITIONS)
            .map(|c| Frozen { period: c.period })
    }
    /// The bits of the sample pushed when `count` was `position`.
    fn at(&self, position: u64) -> u32 {
        self.history[position as usize % HISTORY]
    }
    fn propose(&self, seen: u64) -> Option<Candidate> {
        if seen < self.origin + WINDOW {
            return None;
        }
        let period = u32::try_from(self.count - seen).ok()?;
        (MIN_PERIOD..=MAX_PERIOD)
            .contains(&period)
            .then_some(Candidate {
                period,
                end: self.count,
                checked: 0,
                transitions: 0,
            })
    }
    /// Compare the newest sample and the next few of the window with one period earlier.
    fn follow(&self, mut candidate: Candidate, bits: u32, changed: bool) -> Option<Candidate> {
        let period = u64::from(candidate.period);
        if self.at(self.count - 1 - period) != bits {
            return None;
        }
        candidate.transitions = candidate.transitions.saturating_add(u32::from(changed));
        for _ in 0..CHECKS.min(WINDOW - candidate.checked) {
            candidate.checked += 1;
            let position = candidate.end - candidate.checked;
            let sample = self.at(position);
            if sample != self.at(position - period) {
                return None;
            }
            let changed = sample != self.at(position - 1);
            candidate.transitions = candidate.transitions.saturating_add(u32::from(changed));
        }
        Some(candidate)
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
            assert!(fired.is_some_and(|n| n >= 9_599), "{period}: {fired:?}");
        }
    }
    /// Tiles in random order, so that every short pattern recurs inside one loop.
    fn tiled(seed: u32, tiles: usize, tile_len: usize, order_len: usize) -> Vec<f32> {
        let tiles: Vec<_> = (0..tiles as u32)
            .map(|n| noise(seed + n, tile_len))
            .collect();
        noise(seed + 99, order_len)
            .iter()
            .flat_map(|x| tiles[((x + 1.) * 0.5 * tiles.len() as f32) as usize].clone())
            .collect()
    }
    /// Smallest shift that repeats the last `REQUIRED_MATCH` samples.
    fn shortest_period(samples: &[f32]) -> usize {
        let start = samples.len() - REQUIRED_MATCH as usize;
        (MIN_PERIOD as usize..=start)
            .find(|p| samples[start..] == samples[start - p..samples.len() - p])
            .expect("looped")
    }
    fn assert_detected(block: &[f32]) {
        let len = block.len() + REQUIRED_MATCH as usize + 1_000;
        let input: Vec<f32> = block.iter().copied().cycle().take(len).collect();
        let mut detector = FrozenDetector::new();
        let mut fired = None;
        for (n, x) in input.iter().enumerate() {
            let found = detector.push(*x);
            if let Some(found) = found.filter(|_| fired.is_none()) {
                assert_eq!(found.period as usize, shortest_period(&input[..=n]));
                fired = Some(n);
            }
            assert_eq!(found.is_some(), fired.is_some(), "dropped out at {n}");
        }
        assert!(fired.is_some(), "missed a loop of {}", block.len());
    }
    #[test]
    fn finds_loops_whose_short_patterns_all_recur() {
        for (tiles, tile_len, order_len) in [
            (2, 48, 9),
            (4, 80, 60),
            (8, 48, 300),
            (3, 96, 1_000),
            (6, 480, 500),
        ] {
            for seed in 1..4 {
                assert_detected(&tiled(seed, tiles, tile_len, order_len));
            }
        }
    }
    #[test]
    fn finds_quantized_and_held_loops() {
        // Two levels held for four samples each, in random order.
        let held: Vec<f32> = noise(4, 1_500)
            .iter()
            .flat_map(|x| [if *x > 0. { 0.25 } else { -0.25 }; 4])
            .collect();
        assert_detected(&held);
        // A tone whose cycle divides the loop, except for changed samples
        // that never leave 9,600 regular ones in a row.
        let mut tone: Vec<f32> = (0..24_000)
            .map(|n| (n % 100) as f32 / 128. - 0.375)
            .collect();
        for (n, x) in [(3_000, 0.9), (10_000, 0.8), (19_000, 0.7)] {
            tone[n] = x;
        }
        assert_detected(&tone);
        // The longest period, built only from repeated tiles.
        let mut long = tiled(7, 16, 480, 512);
        long.truncate(MAX_PERIOD as usize);
        assert_detected(&long);
    }
    #[test]
    fn hash_collisions_are_compared_exactly() {
        // A Thue-Morse word and its complement collide in every rolling hash modulo 2^64.
        let word = |flip: u32| {
            (0..8_192_u32).map(move |n| [0.3, -0.7][((n.count_ones() + flip) % 2) as usize])
        };
        let common = noise(8, 1_408 + 1_000);
        let mut detector = FrozenDetector::new();
        let mut proposed = false;
        for flip in [0, 1] {
            for x in word(flip).chain(common.iter().copied()) {
                assert_eq!(detector.push(x), None);
                proposed |= detector.candidate.is_some();
            }
        }
        assert!(proposed, "the words no longer collide");
        assert!(detector.candidate.is_none());
    }
    #[test]
    fn repeated_phrases_shorter_than_a_loop_are_live() {
        // Each 9,000-sample phrase plays twice, but no run reaches 9,600 samples.
        let mut detector = FrozenDetector::new();
        for seed in 1..12 {
            let phrase = tiled(seed * 1_000, 8, 90, 100);
            for x in phrase.iter().chain(&phrase).chain(&noise(seed + 500, 100)) {
                assert_eq!(detector.push(*x), None);
            }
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
        for x in stream.by_ref().take(480 + 9_600) {
            assert_eq!(detector.push(*x), None);
        }
        let found = stream.take(2_000).find_map(|x| detector.push(*x));
        assert_eq!(found, Some(Frozen { period: 480 }));
    }
}
