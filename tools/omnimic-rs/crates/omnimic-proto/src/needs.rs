//! What a link has needed lately: how late its packets are, and how far they overtake each
//! other. Everything here is in frames of 10 ms and microseconds, and nothing uses the heap
//! after its creation.
use crate::jitter::MAX_TARGET;

const FRAME_US: f64 = 10_000.;
/// Frames beyond the longest delay: a callback takes one at once, and may be late itself.
pub const MARGIN: usize = 2;
/// The longest delay, in frames, that is bridged when it returns within 16 to 20 s.
const SHORT: f64 = 15.;
/// Packets that are looked back at to find a delay that is constant: 40 s.
const PACKETS: usize = 4000;
/// No more packets than this count at once. What piled up in a stall arrives together, and
/// must not count as if the link were late for as long as it stalled.
const BURST: f64 = 10.;
/// Of `PACKETS`, as many may be later than the target: 4 %.
const EXCEPTIONS: usize = PACKETS / 25;
/// The most frames that a delay is counted with.
const LATEST: usize = 255;

/// Finds out how late each packet is, compared to the fastest one of the last 10 to 20 s.
/// Sender and receiver need no common clock, and their drift does not matter for that long.
#[derive(Default)]
struct Transit {
    /// The least transit time in the current and the previous period, in microseconds.
    least: [Option<f64>; 2],
    since: u64,
}
impl Transit {
    const PERIOD_US: u64 = 10_000_000;
    fn lateness(&mut self, t: u64, us: u64) -> f64 {
        let transit = us as f64 - t as f64 / 0.048;
        if us.saturating_sub(self.since) >= Self::PERIOD_US {
            self.least = [None, self.least[0]];
            self.since = us;
        }
        let least = self.least[0].map_or(transit, |x| x.min(transit));
        self.least[0] = Some(least);
        transit - self.least[1].map_or(least, |x| x.min(least))
    }
}

/// A maximum over the last 16 to 20 s.
#[derive(Default)]
struct Longest {
    periods: [usize; 5],
    since: u64,
}
impl Longest {
    const PERIOD_US: u64 = 4_000_000;
    fn record(&mut self, frames: usize, us: u64) {
        let passed = us.saturating_sub(self.since) / Self::PERIOD_US;
        if passed > 0 {
            let passed = usize::try_from(passed).map_or(self.periods.len(), |n| n.min(5));
            self.periods.rotate_right(passed);
            self.periods[..passed].fill(0);
            self.since = us - us % Self::PERIOD_US;
        }
        self.periods[0] = self.periods[0].max(frames);
    }
    fn get(&self) -> usize {
        self.periods.iter().copied().fold(0, usize::max)
    }
}

pub struct Needs {
    transit: Transit,
    /// The lateness of the last packets, and how often each occurs.
    history: Box<[u8; PACKETS]>,
    next: usize,
    /// How many packets may count now, and since when.
    credit: (f64, u64),
    counts: [u16; LATEST + 1],
    /// The latest packet.
    latest: Longest,
    /// The longest delay since the last punctual packet.
    delay: f64,
    /// The short stalls, each of which may be the only one.
    single: Longest,
    /// Targets that would have bridged the short stalls that returned.
    short: Longest,
    /// By how much a packet came after newer ones.
    overtaken: Longest,
    now: u64,
    /// How late the last packet was, in microseconds.
    lateness: f64,
    /// See `target`.
    target: usize,
}
impl Needs {
    pub fn new() -> Self {
        let mut counts = [0; LATEST + 1];
        counts[0] = PACKETS as u16;
        Self {
            transit: Transit::default(),
            history: Box::new([0; PACKETS]),
            next: 0,
            credit: (BURST, 0),
            counts,
            latest: Longest::default(),
            delay: 0.,
            single: Longest::default(),
            short: Longest::default(),
            overtaken: Longest::default(),
            now: 0,
            lateness: 0.,
            target: 0,
        }
    }
    /// Another route may take another way.
    pub fn forget(&mut self) {
        self.history.fill(0);
        self.counts.fill(0);
        self.counts[0] = PACKETS as u16;
        self.transit = Transit::default();
        self.latest = Longest::default();
        self.delay = 0.;
        self.single = Longest::default();
        self.short = Longest::default();
        self.overtaken = Longest::default();
        self.lateness = 0.;
        self.target = 0;
    }
    /// The packet for time `t` arrived at `us`, when the newest one was `overtaken` later.
    /// Returns whether it was so late that `target` has to deal with it.
    pub fn learn(&mut self, t: u64, us: u64, overtaken: usize) -> bool {
        self.now = self.now.max(us);
        self.lateness = self.transit.lateness(t, us);
        let late = self.lateness / FRAME_US;
        let frames = (late.ceil() as usize).min(LATEST);
        let passed = us.saturating_sub(self.credit.1) as f64 / FRAME_US;
        self.credit = ((self.credit.0 + passed).min(BURST), us);
        if self.credit.0 >= 1. {
            self.credit.0 -= 1.;
            let old = std::mem::replace(&mut self.history[self.next], frames as u8);
            self.next = (self.next + 1) % PACKETS;
            self.counts[usize::from(old)] -= 1;
            self.counts[frames] += 1;
        }
        self.latest.record(frames, us);
        self.overtaken.record(overtaken, us);
        // A stall shows its length only when it is over: its first packets are not the latest
        // if the link starts to crawl.
        self.single.record(0, us);
        self.short.record(0, us);
        if late >= MARGIN as f64 {
            self.delay = self.delay.max(late);
        } else {
            let delay = std::mem::take(&mut self.delay);
            if delay > 0. && delay <= SHORT {
                // One stall is no reason for more latency, but two are, by what both need.
                let delay = delay.ceil() as usize;
                let before = self.single.get();
                if before > 0 {
                    // How a stall falls on the packets makes a frame of difference.
                    let both = (delay.min(before) + 1).min(delay.max(before));
                    self.short.record(both + MARGIN, us);
                }
                self.single.record(delay, us);
            }
        }
        self.target = self.find_target();
        late >= MARGIN as f64
    }
    /// How much longer the last packet took than the fastest one lately, in microseconds.
    pub fn lateness_us(&self) -> u64 {
        self.lateness as u64
    }
    /// Losses return, so a frame more may help.
    pub fn suffer(&mut self, target: usize) {
        self.short.record(target, self.now);
        self.target = self.find_target();
    }
    /// The target that lets all but a few percent of the packets be in time, or 0.
    pub fn target(&self) -> usize {
        self.target
    }
    fn find_target(&self) -> usize {
        self.usual().max(self.short.get()).min(MAX_TARGET)
    }
    /// What constant lateness needs, or 0.
    fn usual(&self) -> usize {
        let punctual: usize = self.counts[..MARGIN].iter().map(|n| usize::from(*n)).sum();
        if PACKETS - punctual <= EXCEPTIONS {
            return 0;
        }
        let mut later = 0;
        let usual = (0..=LATEST).rev().find(|frames| {
            later += usize::from(self.counts[*frames]);
            later > EXCEPTIONS
        });
        // What the link did half a minute ago does not matter if it has recovered.
        let usual = usual.unwrap_or(0).min(self.latest.get());
        if usual >= MARGIN { usual + MARGIN } else { 0 }
    }
    /// How many newer frames may be there before a missing one is given up.
    pub fn patience(&self) -> usize {
        let overtaken = match self.overtaken.get() {
            0 => 0,
            frames => frames + frames / 2 + MARGIN,
        };
        overtaken.max(self.target().saturating_sub(MARGIN - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 10 ms packets with these delays in ms. Returns the target after each.
    fn targets(delays: impl IntoIterator<Item = u64>) -> Vec<usize> {
        let mut needs = Needs::new();
        let mut target = |(n, ms): (usize, u64)| {
            let n = n as u64;
            needs.learn(n * 480, n * 10_000 + ms * 1000, 0);
            needs.target()
        };
        delays.into_iter().enumerate().map(&mut target).collect()
    }
    /// Everything waits for `from + ms`.
    fn stall(n: u64, from: u64, ms: u64) -> u64 {
        (from * 10 + ms).saturating_sub(n * 10) * u64::from(n >= from)
    }
    #[test]
    fn one_long_stall_teaches_nothing() {
        for ms in [160, 500, 1500] {
            let targets = targets((0..5000).map(|n| stall(n, 1000, ms)));
            assert!(targets.iter().all(|t| *t == 0), "{ms}");
        }
        // Nor does one that begins slowly.
        let crawling = targets((0..3000).map(|n| match n {
            1000..1010 => (n - 999) * 60,
            1010..1070 => 600 - (n - 1010) * 10,
            _ => 0,
        }));
        assert!(crawling.iter().all(|t| *t == 0));
    }
    #[test]
    fn long_stalls_that_return_teach_nothing_either() {
        // The target could not bridge them, and would only go up and down.
        let targets = targets((0..12_000).map(|n| stall(n % 2000, 1000, 1000)));
        assert!(targets.iter().all(|t| *t == 0));
    }
    #[test]
    fn a_short_stall_is_bridged_only_when_it_returns() {
        for ms in [40, 100, 140] {
            let single = targets((0..5000).map(|n| stall(n, 1000, ms)));
            assert!(single.iter().all(|t| *t == 0), "{ms}");
        }
        // Once a minute is a single one each time.
        let rare = targets((0..24_000).map(|n| stall(n % 6000, 1000, 100)));
        assert!(rare.iter().all(|t| *t == 0));
        // The second of two stalls teaches what both need.
        let two = targets((0..6000).map(|n| match n {
            0..2000 => stall(n, 1000, 100),
            _ => stall(n, 2000, 60),
        }));
        assert_eq!((two[1999], two[2010], two[3000]), (0, 9, 9));
        assert_eq!(two[4011], 0);
    }
    #[test]
    fn constant_lateness_raises_the_target_to_what_nearly_all_need() {
        // 0 to 299 ms, evenly.
        let late = |n: u64| n * 7919 % 300;
        let targets = targets((0..8000).map(|n| if n < 5000 { late(n) } else { 0 }));
        assert!((29..=31).contains(&targets[4999]), "{}", targets[4999]);
        assert!(targets[1000] >= 20, "rises in seconds: {}", targets[1000]);
        assert_eq!(targets[7100], 0, "falls in seconds");
        let extreme = |n: u64| if n.is_multiple_of(10) { 0 } else { 900 };
        assert_eq!(self::targets((0..5000).map(extreme))[4999], MAX_TARGET);
    }
}
