//! Detects an audio driver replaying a stale buffer.
//!
//! A loop is a run of at least [`REQUIRED_MATCH`] samples, with [`REQUIRED_TRANSITIONS`]
//! changes among them, that all equal the sample one period earlier. Finding one takes two
//! steps, and both do a small fixed amount of work per sample:
//!
//! * Rolling hashes *propose* periods. Three indexes remember where the last 16 samples,
//!   the last 64 samples and the last phrase occurred, and lead to several places each,
//!   because the latest one is the wrong one whenever a pattern recurs inside the loop.
//!   Phrases are long enough to tell apart loops whose shorter patterns all recur.
//! * Comparisons *prove* them. Each proposed period keeps the exact run of samples that
//!   repeat at that distance. The run grows by one with each new sample, and backwards by a
//!   few samples per push, to recover what had matched before the period was proposed.
//!   Hashes never count as evidence. They can only delay a detection, not cause one.

pub const MIN_PERIOD: u32 = 16;
pub const MAX_PERIOD: u32 = 245_760;
pub const REQUIRED_MATCH: u32 = 9_600;
pub const REQUIRED_TRANSITIONS: u32 = 1_024;
pub const DEAD_SAMPLES: u32 = 96_000;
const HISTORY: usize = 1 << 18;
const TABLE_BITS: u32 = 17;
const GRAM: u64 = 16;
const ANCHOR: u64 = 64;
/// A phrase is the shortest stretch ending now with this many samples and changes. It is
/// shorter than [`REQUIRED_MATCH`] so that a run can be complete by the time it is long
/// enough, and has several changes so that sparse loops are told apart by their spacing.
const PHRASE: u64 = 8_192;
const PHRASE_CHANGES: usize = 16;
/// Places tried per push. Eight reach the shortest period of a signal that alternates.
const GRAM_LINKS: usize = 8;
const ANCHOR_LINKS: usize = 4;
const PHRASE_LINKS: usize = 4;
const MAX_CANDIDATES: usize = 16;
/// Samples per push by which each run grows backwards.
const BACKFILL: u64 = 14;
/// Most sample comparisons that one push can make.
const MAX_COMPARISONS: u64 = 1
    + MAX_CANDIDATES as u64 * (1 + BACKFILL)
    + (GRAM_LINKS + ANCHOR_LINKS + PHRASE_LINKS) as u64 * GRAM;
const BASE: u64 = 0x9e37_79b9_7f4a_7c15;

const _: () = assert!(MAX_COMPARISONS <= 512);
// Even at the longest period, every required sample can be compared exactly.
const _: () = assert!(REQUIRED_MATCH + MAX_PERIOD < HISTORY as u32);
// A run first proposed by a phrase reaches back to its start before it is long enough.
const _: () = assert!(PHRASE + PHRASE / BACKFILL < REQUIRED_MATCH as u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frozen {
    pub period: u32,
}
/// A period, and the run of samples up to now that were all compared and repeat it.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    period: u32,
    /// Position of the first sample in the run.
    start: u64,
    /// Changes up to and including `start`.
    changes: u64,
    /// The run cannot grow backwards any more.
    settled: bool,
}
/// Where each hash was seen: `heads` has the latest place, `links` lead to older ones.
#[derive(Debug)]
struct Index {
    heads: Box<[u64]>,
    /// Distance from each place back to the previous one in the same slot.
    links: Box<[u32]>,
}
impl Index {
    fn new() -> Self {
        Self {
            heads: vec![0; 1 << TABLE_BITS].into_boxed_slice(),
            links: vec![0; HISTORY].into_boxed_slice(),
        }
    }
    fn insert(&mut self, hash: u64, end: u64) {
        // Multiplying again spreads low-order input bits into the index bits.
        let slot = (hash ^ (hash >> 32)).wrapping_mul(BASE) >> (64 - TABLE_BITS);
        let seen = std::mem::replace(&mut self.heads[slot as usize], end);
        self.links[end as usize % HISTORY] = u32::try_from(end - seen).unwrap_or(u32::MAX);
    }
    fn previous(&self, end: u64) -> u64 {
        end.saturating_sub(u64::from(self.links[end as usize % HISTORY]))
    }
}

#[derive(Debug)]
pub struct FrozenDetector {
    history: Box<[u32]>,
    /// Hash of everything before each position. Two of them give the hash between.
    sums: Box<[u64]>,
    /// Number of changes up to and including each position.
    changes: Box<[u64]>,
    /// Positions of the latest changes, as a ring starting at `oldest_change`.
    latest_changes: [u64; PHRASE_CHANGES],
    oldest_change: usize,
    grams: Index,
    anchors: Index,
    phrases: Index,
    count: u64,
    /// `count` at the last reset. Older samples are never compared.
    origin: u64,
    candidates: [Option<Candidate>; MAX_CANDIDATES],
    identical: u32,
    #[cfg(test)]
    comparisons: std::cell::Cell<u64>,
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
impl FrozenDetector {
    pub fn new() -> Self {
        Self {
            history: vec![0; HISTORY].into_boxed_slice(),
            sums: vec![0; HISTORY].into_boxed_slice(),
            changes: vec![0; HISTORY].into_boxed_slice(),
            latest_changes: [0; PHRASE_CHANGES],
            oldest_change: 0,
            grams: Index::new(),
            anchors: Index::new(),
            phrases: Index::new(),
            count: 0,
            origin: 0,
            candidates: [None; MAX_CANDIDATES],
            identical: 0,
            #[cfg(test)]
            comparisons: std::cell::Cell::new(0),
        }
    }
    /// Takes one raw input sample. Returns the period for as long as the loop continues.
    /// Makes at most [`MAX_COMPARISONS`] comparisons, whatever the input.
    pub fn push(&mut self, sample: f32) -> Option<Frozen> {
        let position = self.count;
        let sum = self.sums[position as usize % HISTORY];
        // Signed zeros are both silence.
        let bits = if sample == 0. { 0 } else { sample.to_bits() };
        self.history[position as usize % HISTORY] = bits;
        self.count += 1;
        self.sums[self.count as usize % HISTORY] = sum.wrapping_mul(BASE).wrapping_add(mix(bits));

        let fresh = position == self.origin;
        let changed = !fresh && !self.repeats(position, 1);
        self.identical = if fresh || changed {
            1
        } else {
            self.identical.saturating_add(1)
        };
        let changes = if fresh {
            0
        } else {
            self.changes_at(position - 1)
        };
        self.changes[position as usize % HISTORY] = changes + u64::from(changed);
        if changed {
            self.latest_changes[self.oldest_change] = position;
            self.oldest_change = (self.oldest_change + 1) % PHRASE_CHANGES;
        }

        for slot in 0..MAX_CANDIDATES {
            self.candidates[slot] = self.candidates[slot]
                .filter(|c| self.repeats(position, c.period))
                .map(|c| self.backfill(c));
        }
        // Phrases tell most periods apart, so they get the first free place.
        if let Some(len) = self.phrase() {
            self.phrases.insert(self.hash(len), self.count);
            self.propose(|d| &d.phrases, len, PHRASE_LINKS);
        }
        // Constant grams recur everywhere and would bury the others.
        if u64::from(self.identical) < ANCHOR && self.count - self.origin >= ANCHOR {
            self.anchors.insert(self.hash(ANCHOR), self.count);
            self.propose(|d| &d.anchors, ANCHOR, ANCHOR_LINKS);
        }
        if u64::from(self.identical) < GRAM && self.count - self.origin >= GRAM {
            self.grams.insert(self.hash(GRAM), self.count);
            self.propose(|d| &d.grams, GRAM, GRAM_LINKS);
        }
        (self.candidates.iter().flatten())
            .filter(|c| self.is_loop(c))
            .map(|c| Frozen { period: c.period })
            .min_by_key(|f| f.period)
    }
    /// Whether the sample at `position` equals the one `period` earlier. All evidence comes
    /// from here.
    fn repeats(&self, position: u64, period: u32) -> bool {
        #[cfg(test)]
        self.comparisons.set(self.comparisons.get() + 1);
        let at = |position: u64| self.history[position as usize % HISTORY];
        at(position) == at(position - u64::from(period))
    }
    fn changes_at(&self, position: u64) -> u64 {
        self.changes[position as usize % HISTORY]
    }
    /// Hash of the newest `len` samples, for `len` below [`HISTORY`].
    fn hash(&self, len: u64) -> u64 {
        let before = self.sums[(self.count - len) as usize % HISTORY];
        self.sums[self.count as usize % HISTORY]
            .wrapping_sub(before.wrapping_mul(BASE.wrapping_pow(len as u32)))
    }
    fn is_loop(&self, candidate: &Candidate) -> bool {
        self.count - candidate.start >= u64::from(REQUIRED_MATCH)
            && self.changes_at(self.count - 1) - candidate.changes
                >= u64::from(REQUIRED_TRANSITIONS)
    }
    /// Grows the run backwards by up to [`BACKFILL`] samples.
    fn backfill(&self, mut candidate: Candidate) -> Candidate {
        if candidate.settled || self.is_loop(&candidate) {
            return candidate;
        }
        let oldest = self.origin.max(self.count.saturating_sub(HISTORY as u64));
        for _ in 0..BACKFILL {
            // The run ends at a difference, or where there is nothing left to compare.
            if candidate.start <= oldest + u64::from(candidate.period)
                || !self.repeats(candidate.start - 1, candidate.period)
            {
                candidate.settled = true;
                break;
            }
            candidate.start -= 1;
            candidate.changes = self.changes_at(candidate.start);
        }
        candidate
    }
    /// Length of the phrase. It depends on nothing but the samples inside it.
    fn phrase(&self) -> Option<u64> {
        let change = self.latest_changes[self.oldest_change];
        // A change needs the sample before it. Changes before a reset are stale.
        if change <= self.origin {
            return None;
        }
        let len = (self.count - (change - 1)).max(PHRASE);
        (len <= self.count - self.origin && len < HISTORY as u64).then_some(len)
    }
    /// Tracks the distances to places where the newest `len` samples seem to have occurred.
    fn propose(&mut self, index: impl Fn(&Self) -> &Index, len: u64, links: usize) {
        let mut end = self.count;
        for _ in 0..links {
            end = index(self).previous(end);
            let distance = self.count - end;
            if end < self.origin + len || distance > u64::from(MAX_PERIOD) {
                break;
            }
            let period = distance as u32;
            if period >= MIN_PERIOD {
                self.track(period);
            }
        }
    }
    /// Starts a run if the newest [`GRAM`] samples do repeat. Runs in progress keep their
    /// place, as all of them have matched for at least as long.
    fn track(&mut self, period: u32) {
        if self.candidates.iter().flatten().any(|c| c.period == period) {
            return;
        }
        let Some(free) = self.candidates.iter().position(Option::is_none) else {
            return;
        };
        let start = self.count - GRAM;
        if (start..self.count).all(|position| self.repeats(position, period)) {
            self.candidates[free] = Some(Candidate {
                period,
                start,
                changes: self.changes_at(start),
                settled: false,
            });
        }
    }
    /// True after two seconds of one unchanging value, whether silence or DC.
    pub fn dead_input(&self) -> bool {
        self.identical >= DEAD_SAMPLES
    }
    /// Constant time. Earlier samples can no longer contribute to a match.
    pub fn reset(&mut self) {
        self.origin = self.count;
        self.candidates = [None; MAX_CANDIDATES];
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
    /// Silence with pulses 8 samples apart. Their levels follow the Thue-Morse word, or its
    /// complement, so both phrases have the same rolling hash but differ at every pulse.
    fn colliding_phrase(len: usize, flip: u32) -> Vec<f32> {
        let mut phrase = vec![0.; len];
        for i in 0..512_u32 {
            phrase[1 + 8 * i as usize] = [0.3, -0.7][((i.count_ones() + flip) % 2) as usize];
        }
        phrase
    }
    /// The pulses are 480 and 720 samples apart, so the latest one is never a period back.
    #[test]
    fn finds_a_sparse_loop_with_two_equal_pulses() {
        let mut block = [0.; 1_200];
        block[0] = 0.5;
        block[480] = 0.5;
        let mut detector = FrozenDetector::new();
        let mut stream = block.iter().cycle().map(|x| detector.push(*x));
        let first = stream.by_ref().take(350_000).position(|f| f.is_some());
        // Four changes per period.
        let first = first.expect("missed the loop");
        assert!((1_200 * 256..1_200 * 258).contains(&first), "{first}");
        assert!(
            stream
                .take(5_000)
                .all(|f| f == Some(Frozen { period: 1_200 }))
        );
    }
    /// Hashes agree on these phrases even where the older one has left the history.
    #[test]
    fn colliding_phrases_at_the_longest_period_are_live() {
        const PHRASE: usize = 20_480;
        let gap = MAX_PERIOD as usize - PHRASE;
        let mut detector = FrozenDetector::new();
        let mut hashes = Vec::new();
        for flip in [0, 1] {
            for x in colliding_phrase(PHRASE, flip) {
                assert_eq!(detector.push(x), None);
            }
            hashes.push(detector.hash(PHRASE as u64));
            if flip == 0 {
                for n in 0..gap {
                    assert_eq!(detector.push(1. + n as f32 / gap as f32), None);
                }
            }
        }
        assert_eq!(hashes[0], hashes[1], "the phrases no longer collide");
    }
    /// Every phrase offset proposes a period, and none may cost a scan of the phrase.
    #[test]
    fn work_per_sample_is_bounded() {
        // Returns the most comparisons that any push made.
        let worst = |input: &[f32]| {
            let mut detector = FrozenDetector::new();
            let work = input.iter().map(|x| {
                let before = detector.comparisons.get();
                detector.push(*x);
                detector.comparisons.get() - before
            });
            work.max().unwrap()
        };
        let phrases = [colliding_phrase(94_080, 0), colliding_phrase(94_080, 1)].concat();
        let inputs = [
            phrases,
            noise(31, 480).repeat(100),
            tiled(32, 2, 48, 1_000),
            [0.5, -0.5].repeat(20_000),
            [[0.5; 24], [-0.5; 24]].concat().repeat(500),
        ];
        for (n, input) in inputs.iter().enumerate() {
            let worst = worst(input);
            assert!((1..=MAX_COMPARISONS).contains(&worst), "{n}: {worst}");
        }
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
