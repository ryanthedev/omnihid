//! Where audio got lost or late on its way to one receiver. Real-time threads write these
//! counters, so nothing here allocates or locks.
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Totals that only grow, also when a remote reconnects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    /// Frames for which the microphone delivered nothing.
    MicGaps,
    /// Frames that a connected receiver was too slow to take from the DSP thread.
    RingDrops,
    /// The same while the receiver was away, which is no fault.
    OfflineDrops,
    /// Frames sent later than the processing explains.
    LateSends,
    /// Failed attempts to send audio on one path. The other path may have carried it.
    SendErrors,
    /// Frames that went out on no path at all.
    Unsent,
    /// Frames that were too old to send.
    StaleDrops,
    /// Frames that the route kept back although it had not changed for a while.
    RouteDrops,
    /// Counted by the sink, like the rest of the remote ones.
    Underruns,
    ConcealedSamples,
    Overflows,
    Late,
    Lost,
    /// Frames cut from the Studio's own queue because it grew too long.
    LocalTrims,
    /// Times that the Studio's own queue ran dry.
    LocalUnderruns,
}
const COUNTS: usize = Count::LocalUnderruns as usize + 1;

/// The longest delays, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peak {
    /// How much too late a frame was sent.
    Lateness,
    /// Between two frames that were sent.
    SendGap,
    /// Between two audio packets that the sink read.
    ArrivalGap,
    /// During which the sink neither read its socket nor played.
    SinkPause,
}
const PEAKS: usize = Peak::SinkPause as usize + 1;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    counts: [u64; COUNTS],
    peaks: [u64; PEAKS],
}
impl Totals {
    pub fn count(&self, count: Count) -> u64 {
        self.counts[count as usize]
    }
    pub fn peak_us(&self, peak: Peak) -> u64 {
        self.peaks[peak as usize]
    }
    /// What was counted since `earlier`. Peaks belong to a period already.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            counts: std::array::from_fn(|i| self.counts[i].saturating_sub(earlier.counts[i])),
            peaks: self.peaks,
        }
    }
    fn ms(&self, peak: Peak) -> f64 {
        self.peak_us(peak) as f64 / 1000.
    }
    pub fn concealed_ms(&self) -> u64 {
        self.count(Count::ConcealedSamples) / 48
    }
    pub fn remote_json(&self) -> Value {
        let n = |count| self.count(count);
        json!({
            "mic_gaps": n(Count::MicGaps),
            "ring_drops": n(Count::RingDrops),
            "offline_drops": n(Count::OfflineDrops),
            "late_sends": n(Count::LateSends),
            "late_max_ms": self.ms(Peak::Lateness),
            "send_gap_max_ms": self.ms(Peak::SendGap),
            "send_errors": n(Count::SendErrors),
            "unsent": n(Count::Unsent),
            "stale_drops": n(Count::StaleDrops),
            "route_drops": n(Count::RouteDrops),
            "underruns": n(Count::Underruns),
            "concealed_ms": self.concealed_ms(),
            "overflows": n(Count::Overflows),
            "late": n(Count::Late),
            "lost": n(Count::Lost),
            "arrival_gap_max_ms": self.ms(Peak::ArrivalGap),
            "sink_pause_max_ms": self.ms(Peak::SinkPause),
        })
    }
    pub fn local_json(&self) -> Value {
        let n = |count| self.count(count);
        json!({
            "mic_gaps": n(Count::MicGaps),
            "ring_drops": n(Count::RingDrops),
            "offline_drops": n(Count::OfflineDrops),
            "trims": n(Count::LocalTrims),
            "underruns": n(Count::LocalUnderruns),
        })
    }
}

#[derive(Default)]
pub struct Losses {
    /// Whether the receiver should be taking frames.
    open: AtomicBool,
    counts: [AtomicU64; COUNTS],
    /// Since the start, and since the last [`Losses::interval`].
    peaks: [[AtomicU64; 2]; PEAKS],
}
impl Losses {
    pub fn add(&self, count: Count, n: u64) {
        self.counts[count as usize].fetch_add(n, Relaxed);
    }
    pub fn peak(&self, peak: Peak, us: u64) {
        for cell in &self.peaks[peak as usize] {
            cell.fetch_max(us, Relaxed);
        }
    }
    /// The receiver says whether it plays the current route.
    pub fn set_open(&self, open: bool) {
        self.open.store(open, Relaxed);
    }
    /// A frame found the receiver's queue full.
    pub fn ring_full(&self) {
        let away = !self.open.load(Relaxed);
        self.add(
            if away {
                Count::OfflineDrops
            } else {
                Count::RingDrops
            },
            1,
        );
    }
    fn read(&self, peaks: [u64; PEAKS]) -> Totals {
        Totals {
            counts: std::array::from_fn(|i| self.counts[i].load(Relaxed)),
            peaks,
        }
    }
    pub fn totals(&self) -> Totals {
        self.read(std::array::from_fn(|i| self.peaks[i][0].load(Relaxed)))
    }
    /// The totals, but with the peaks since the previous call. For a single caller.
    pub fn interval(&self) -> Totals {
        self.read(std::array::from_fn(|i| self.peaks[i][1].swap(0, Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_grow_and_peaks_belong_to_their_interval() {
        let losses = Losses::default();
        losses.add(Count::LateSends, 2);
        losses.peak(Peak::Lateness, 9000);
        losses.peak(Peak::Lateness, 4000);
        let first = losses.interval();
        assert_eq!(first.count(Count::LateSends), 2);
        assert_eq!(first.peak_us(Peak::Lateness), 9000);

        losses.add(Count::LateSends, 1);
        losses.peak(Peak::Lateness, 1000);
        let second = losses.interval().since(&first);
        assert_eq!(second.count(Count::LateSends), 1);
        assert_eq!(second.peak_us(Peak::Lateness), 1000);
        assert_eq!(losses.totals().peak_us(Peak::Lateness), 9000);
        assert_eq!(losses.totals().remote_json()["late_max_ms"], 9.);
    }
    #[test]
    fn a_full_ring_is_a_loss_only_while_the_receiver_is_there() {
        let losses = Losses::default();
        losses.ring_full();
        losses.set_open(true);
        losses.ring_full();
        losses.ring_full();
        let totals = losses.totals();
        assert_eq!(totals.count(Count::OfflineDrops), 1);
        assert_eq!(totals.count(Count::RingDrops), 2);
    }
}
