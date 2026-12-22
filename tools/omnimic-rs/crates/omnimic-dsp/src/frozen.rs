//! Detects an audio driver replaying a stale buffer.
//!
//! A loop is a run of at least [`REQUIRED_MATCH`] samples, with [`REQUIRED_TRANSITIONS`]
//! changes among them, that all equal the sample one period earlier. Two indexes over the
//! same history find it:
//!
//! * A direct-mapped table of rolling 16-sample hashes proposes the latest place the last
//!   16 samples occurred, and each new sample is compared one period back. The run may be
//!   any length, so this also finds loops that almost never change. But the latest place
//!   can be the wrong one whenever a short pattern recurs inside the loop.
//! * The evidence window is the shortest stretch ending now that is long enough and has
//!   enough changes. Wherever it occurred before, the whole run is there too, so no choice
//!   between places can be wrong and the loop is reported on its first qualifying sample.
//!   Places whose hashes share a table slot are linked, so none is forgotten.

pub const MIN_PERIOD: u32 = 16;
pub const MAX_PERIOD: u32 = 245_760;
pub const REQUIRED_MATCH: u32 = 9_600;
pub const REQUIRED_TRANSITIONS: u32 = 1_024;
pub const DEAD_SAMPLES: u32 = 96_000;
const HISTORY: usize = 1 << 18;
const TABLE_BITS: u32 = 17;
const GRAM: u64 = 16;
/// Links followed per push. Slots hold about two windows each, and a window can recur
/// only a few times before it is a loop. Longer chains are left by loops that have ended.
/// Giving up on one delays detection until a later window falls in another slot.
const MAX_LINKS: usize = 64;
const BASE: u64 = 0x9e37_79b9_7f4a_7c15;

// Even at the longest period, every required sample can be compared exactly.
const _: () = assert!(REQUIRED_MATCH + MAX_PERIOD < HISTORY as u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frozen {
    pub period: u32,
}
/// A period that the newest samples repeat.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    period: u32,
    matched: u32,
    /// Changes between neighbouring matched samples.
    transitions: u32,
}
impl Candidate {
    fn is_loop(&self) -> bool {
        self.matched >= REQUIRED_MATCH && self.transitions >= REQUIRED_TRANSITIONS
    }
}
/// The evidence window that ended at one position.
#[derive(Debug, Clone, Copy, Default)]
struct Link {
    /// Rejects most windows that only share the slot.
    tag: u32,
    /// Distance back to the previous window in the same slot.
    gap: u32,
}

#[derive(Debug)]
pub struct FrozenDetector {
    history: Box<[u32]>,
    /// Hash of everything before each position. Two of them give the hash between.
    sums: Box<[u64]>,
    /// Where each 16-sample hash was last seen.
    grams: Box<[u64]>,
    /// Where each evidence window hash was last seen. `links` lead to older places.
    windows: Box<[u64]>,
    links: Box<[Link]>,
    /// Positions of the latest changes, as a ring starting at `oldest_change`.
    changes: Box<[u64]>,
    oldest_change: usize,
    count: u64,
    /// `count` at the last reset. Older samples are never compared.
    origin: u64,
    candidate: Option<Candidate>,
    identical: u32,
}
impl Default for FrozenDetector {
    fn default() -> Self {
        Self::new()
    }
}
/// Spread sample bits over the whole word. Floats made from integer PCM have constant
/// low bits, which would otherwise weaken the hash.
fn mix(bits: u32) -> u64 {
    let x = u64::from(bits).wrapping_mul(BASE);
    (x ^ (x >> 32)).wrapping_mul(BASE)
}
/// Table slot and tag for a hash.
fn locate(hash: u64) -> (usize, u32) {
    // Multiplying again spreads low-order input bits into the index bits.
    let hash = (hash ^ (hash >> 32)).wrapping_mul(BASE);
    ((hash >> (64 - TABLE_BITS)) as usize, hash as u32)
}
impl FrozenDetector {
    pub fn new() -> Self {
        Self {
            history: vec![0; HISTORY].into_boxed_slice(),
            sums: vec![0; HISTORY].into_boxed_slice(),
            grams: vec![0; 1 << TABLE_BITS].into_boxed_slice(),
            windows: vec![0; 1 << TABLE_BITS].into_boxed_slice(),
            links: vec![Link::default(); HISTORY].into_boxed_slice(),
            changes: vec![0; REQUIRED_TRANSITIONS as usize].into_boxed_slice(),
            oldest_change: 0,
            count: 0,
            origin: 0,
            candidate: None,
            identical: 0,
        }
    }
    /// Takes one raw input sample. Returns the period for as long as the loop continues.
    pub fn push(&mut self, sample: f32) -> Option<Frozen> {
        // Signed zeros are both silence.
        let bits = if sample == 0. { 0 } else { sample.to_bits() };
        let position = self.count;
        let fresh = position == self.origin;
        let changed = !fresh && bits != self.at(position - 1);
        self.identical = if fresh || changed {
            1
        } else {
            self.identical.saturating_add(1)
        };
        if changed {
            self.changes[self.oldest_change] = position;
            self.oldest_change = (self.oldest_change + 1) % self.changes.len();
        }
        let sum = self.sums[position as usize % HISTORY];
        self.history[position as usize % HISTORY] = bits;
        self.count += 1;
        self.sums[self.count as usize % HISTORY] = sum.wrapping_mul(BASE).wrapping_add(mix(bits));

        self.candidate = self
            .candidate
            .filter(|c| bits == self.at(position - u64::from(c.period)))
            .map(|c| Candidate {
                matched: c.matched.saturating_add(1),
                transitions: c.transitions.saturating_add(u32::from(changed)),
                ..c
            });
        if self.count - self.origin >= GRAM {
            let (slot, _) = locate(self.hash(GRAM));
            let seen = std::mem::replace(&mut self.grams[slot], self.count);
            if self.candidate.is_none() {
                self.candidate = self.propose(seen);
            }
        }
        if let Some(len) = self.evidence() {
            let (slot, tag) = locate(self.hash(len));
            let seen = std::mem::replace(&mut self.windows[slot], self.count);
            let gap = u32::try_from(self.count - seen).unwrap_or(u32::MAX);
            self.links[self.count as usize % HISTORY] = Link { tag, gap };
            if !self.candidate.is_some_and(|c| c.is_loop())
                && let Some(period) = self.recurrence(len, tag)
            {
                self.candidate = Some(Candidate {
                    period,
                    matched: len as u32,
                    transitions: REQUIRED_TRANSITIONS,
                });
            }
        }
        self.candidate
            .filter(Candidate::is_loop)
            .map(|c| Frozen { period: c.period })
    }
    fn at(&self, position: u64) -> u32 {
        self.history[position as usize % HISTORY]
    }
    /// Hash of the newest `len` samples, for `len` below [`HISTORY`].
    fn hash(&self, len: u64) -> u64 {
        let before = self.sums[(self.count - len) as usize % HISTORY];
        self.sums[self.count as usize % HISTORY]
            .wrapping_sub(before.wrapping_mul(BASE.wrapping_pow(len as u32)))
    }
    /// Whether the newest `len` samples also occurred `period` earlier.
    fn repeats(&self, period: u32, len: u64) -> bool {
        let newest = self.count - 1;
        (0..len).all(|n| self.at(newest - n) == self.at(newest - n - u64::from(period)))
    }
    fn propose(&self, seen: u64) -> Option<Candidate> {
        if seen < self.origin + GRAM {
            return None;
        }
        let period = u32::try_from(self.count - seen).ok()?;
        ((MIN_PERIOD..=MAX_PERIOD).contains(&period) && self.repeats(period, GRAM)).then_some(
            Candidate {
                period,
                matched: GRAM as u32,
                transitions: 0,
            },
        )
    }
    /// Length of the evidence window. It depends on nothing but the samples inside it.
    fn evidence(&self) -> Option<u64> {
        let change = self.changes[self.oldest_change];
        // A change needs the sample before it. Changes before a reset are stale.
        if change <= self.origin {
            return None;
        }
        let len = (self.count - (change - 1)).max(u64::from(REQUIRED_MATCH));
        (len <= self.count - self.origin && len < HISTORY as u64).then_some(len)
    }
    /// The nearest allowed distance at which the evidence window just linked occurred.
    fn recurrence(&self, len: u64, tag: u32) -> Option<u32> {
        let mut link = self.links[self.count as usize % HISTORY];
        let mut period = 0_u32;
        for _ in 0..MAX_LINKS {
            period = period.saturating_add(link.gap);
            let end = self.count - u64::from(period);
            if period > MAX_PERIOD || end < self.origin + len {
                return None;
            }
            link = self.links[end as usize % HISTORY];
            // Of a longer window, the oldest samples may be gone and rest on the hash.
            let kept = len.min(HISTORY as u64 - u64::from(period));
            if period >= MIN_PERIOD && link.tag == tag && self.repeats(period, kept) {
                return Some(period);
            }
        }
        None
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
            assert_eq!(fired, Some(9_599), "{period}");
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
    /// Exhaustive reference: the shortest looping period at every sample, if any.
    fn loops(input: &[f32]) -> Vec<Option<usize>> {
        let changes: Vec<usize> = (0..input.len())
            .scan(0, |sum, n| {
                *sum += usize::from(n > 0 && input[n] != input[n - 1]);
                Some(*sum)
            })
            .collect();
        let required = REQUIRED_MATCH as usize;
        let mut found = vec![None; input.len()];
        for period in MIN_PERIOD as usize..input.len().min(MAX_PERIOD as usize + 1) {
            let same = |n: &usize| *n >= period && input[*n] == input[*n - period];
            // Every long enough run covers one of these samples.
            for inside in (0..input.len()).step_by(required).filter(same) {
                let first = (period..=inside).rev().take_while(same).last().unwrap();
                for end in (inside..input.len()).take_while(same) {
                    if end + 1 >= first + required
                        && changes[end] - changes[first] >= REQUIRED_TRANSITIONS as usize
                    {
                        found[end].get_or_insert(period);
                    }
                }
            }
        }
        found
    }
    /// Detection must start, continue and stop exactly where the reference says.
    /// Returns the first detection.
    fn assert_exact(input: &[f32]) -> Option<(usize, usize)> {
        let mut detector = FrozenDetector::new();
        let mut first = None;
        for (n, (x, expected)) in input.iter().zip(loops(input)).enumerate() {
            let found = detector.push(*x).map(|f| f.period as usize);
            assert_eq!(found.is_some(), expected.is_some(), "at {n}: {expected:?}");
            if let Some(found) = found.filter(|_| first.is_none()) {
                assert_eq!(Some(found), expected);
                first = Some((n, found));
            }
        }
        first
    }
    fn assert_detected(block: &[f32]) {
        let len = block.len() + REQUIRED_MATCH as usize + 1_000;
        let input: Vec<f32> = block.iter().copied().cycle().take(len).collect();
        let first = assert_exact(&input);
        assert!(first.is_some(), "missed a loop of {}", block.len());
    }
    #[test]
    fn fires_on_exactly_the_required_match() {
        for (seed, period) in [(1, 16), (2, 480), (3, 21_600), (4, 245_760)] {
            let block = noise(seed, period);
            for matched in [9_599, 9_600] {
                let mut detector = FrozenDetector::new();
                let mut stream = block.iter().cycle();
                for x in stream.by_ref().take(period + 9_599) {
                    assert_eq!(detector.push(*x), None, "{period}");
                }
                // The next sample either completes the match or breaks it.
                let next = if matched == 9_600 {
                    *stream.next().unwrap()
                } else {
                    2.
                };
                let found = detector.push(next).map(|f| f.period as usize);
                assert_eq!(found, (matched == 9_600).then_some(period));
            }
        }
    }
    #[test]
    fn fires_on_exactly_the_required_transitions() {
        for (transitions, len) in [(1_023, 9_600), (1_024, 9_600), (1_024, 12_000)] {
            // A live stretch that changes this often, then the same samples again.
            let values = noise(6, transitions + 1);
            let phrase: Vec<f32> = (0..len)
                .map(|n| values[n * transitions / (len - 1)])
                .collect();
            let gap = noise(7, 500);
            let input = [&phrase[..], &gap, &phrase, &[2.]].concat();
            let expected = (transitions == 1_024).then_some((2 * len + 499, len + 500));
            assert_eq!(assert_exact(&input), expected);
        }
    }
    /// Two marked tiles split a loop of 45 into runs that recur after 10,560 and 11,040
    /// samples. Neither recurrence has enough transitions. Only the whole loop does.
    #[test]
    fn finds_a_loop_hidden_by_two_shorter_recurrences() {
        let tile: Vec<f32> = (noise(11, 20).iter()).flat_map(|x| [*x; 24]).collect();
        let mut block = tile.repeat(45);
        block[100] = 0.9;
        block[23 * 480 + 100] = 0.9;
        assert_eq!(block.len(), 21_600);
        for shift in [0, 480, 5_000, 11_040] {
            block.rotate_left(shift);
            let input = block.repeat(3);
            for period in [10_560, 11_040] {
                let (mut run, mut changes) = (0, 0);
                let mut longest = (0, 0);
                for n in period..input.len() {
                    if input[n] == input[n - period] {
                        run += 1;
                        changes += u32::from(input[n] != input[n - 1]);
                    } else {
                        (run, changes) = (0, 0);
                    }
                    longest = longest.max((run, changes));
                }
                assert!(longest.0 >= REQUIRED_MATCH, "{period}: {longest:?}");
                assert!(longest.1 < REQUIRED_TRANSITIONS, "{period}: {longest:?}");
            }
            let (first, period) = assert_exact(&input).expect("missed the loop");
            assert_eq!(period, 21_600);
            // It must also be reported for as long as it plays.
            let mut detector = FrozenDetector::new();
            let reported = (0..20).flat_map(|_| &block).map(|x| detector.push(*x));
            assert!(reported.skip(first).all(|f| f.is_some()));
        }
    }
    #[test]
    fn follows_changing_streams_exactly() {
        // Loops that end, change period and return to live audio, without any reset.
        let live = noise(21, 3_000);
        let (a, b) = (noise(22, 700), tiled(23, 3, 200, 30));
        let fast = [0.5, -0.5].repeat(6_000);
        let input = [
            &live[..],
            &a.repeat(20),
            &live,
            &b.repeat(4),
            &fast,
            &a.repeat(16),
            &b.repeat(3),
            &fast,
        ]
        .concat();
        assert!(assert_exact(&input).is_some());
    }
    /// Loops that change too rarely for the evidence window to fit in the history.
    #[test]
    fn finds_loops_that_almost_never_change() {
        let mut detector = FrozenDetector::new();
        let pulse = |n: u32| if n % 600 == 0 { 0.5 } else { 0. };
        let fired = (0..320_000).find(|n| detector.push(pulse(*n)).is_some());
        // Two changes per 600 samples.
        assert!(
            fired.is_some_and(|n| (600 * 512..600 * 514).contains(&n)),
            "{fired:?}"
        );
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
        let mut hashes = Vec::new();
        for flip in [0, 1] {
            for x in word(flip).chain(common.iter().copied()) {
                assert_eq!(detector.push(x), None);
            }
            hashes.push(detector.hash(8_192 + common.len() as u64));
        }
        assert_eq!(hashes[0], hashes[1], "the words no longer collide");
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
        for x in stream.by_ref().take(480 + 9_599) {
            assert_eq!(detector.push(*x), None);
        }
        let found = stream.next().and_then(|x| detector.push(*x));
        assert_eq!(found, Some(Frozen { period: 480 }));
    }
}
