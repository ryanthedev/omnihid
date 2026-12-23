//! Decides when the ring may be heard, and renders it.
use crate::{
    MAX_LAG, Moment, RELEASE, RingReader, TARGET_DELAY,
    shm::{Progress, is_fresh},
};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};

/// States in the low bits of the gate word. The rest is an epoch that changes with every
/// opening, so that a word never means two different openings.
const CLOSED: u64 = 0;
const OPENING: u64 = 1;
const OPEN: u64 = 2;
const STATE_BITS: u32 = 2;
const STATE: u64 = (1 << STATE_BITS) - 1;
/// Not the word of any opening.
const SILENT: u64 = 0;
const _: () = assert!(RELEASE == 96);
const RELEASE_F32: f32 = 96.;

/// The device times of one read, in samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cycle {
    /// Time of the first sample to deliver: `mInputTime` in Core Audio.
    pub input_sample_time: i64,
    /// The time now: `mCurrentTime` in Core Audio. It is the same for all clients whatever
    /// their buffer sizes, so playback is synchronized to it.
    pub current_sample_time: i64,
}

/// What one client of the device has heard, so that a cut fades from there. Each client
/// needs its own, and calls for one client must not overlap.
#[derive(Debug, Default)]
pub struct Client {
    /// The gate word of the audio delivered last, or [`SILENT`].
    heard: AtomicU64,
    /// Bits of the last sample delivered.
    emitted: AtomicU32,
    /// Bits of the level from which the current release falls.
    level: AtomicU32,
    /// Samples of that release still to come.
    remaining: AtomicU32,
}
impl Client {
    pub const fn new() -> Self {
        Self {
            heard: AtomicU64::new(SILENT),
            emitted: AtomicU32::new(0),
            level: AtomicU32::new(0),
            remaining: AtomicU32::new(0),
        }
    }
    /// Forget everything, before another client uses this.
    pub fn reset(&self) {
        self.heard.store(SILENT, Ordering::Relaxed);
        self.emitted.store(0, Ordering::Relaxed);
        self.remaining.store(0, Ordering::Relaxed);
    }
    /// Finish a buffer that contains audio of the opening `heard`, or silence. If the audio
    /// before it was cut off, fall from the last sample instead of clicking. This repeats
    /// one sample that was already heard and nothing newer.
    fn finish(&self, heard: u64, out: &mut [f32]) {
        let before = self.heard.swap(heard, Ordering::Relaxed);
        if before != SILENT && before != heard {
            let emitted = self.emitted.load(Ordering::Relaxed);
            self.level.store(emitted, Ordering::Relaxed);
            self.remaining.store(RELEASE as u32, Ordering::Relaxed);
        }
        let mut remaining = self.remaining.load(Ordering::Relaxed);
        if remaining > 0 {
            let level = f32::from_bits(self.level.load(Ordering::Relaxed));
            for y in out.iter_mut() {
                // The last one is silent already. Stop, so that it is not minus zero.
                remaining = remaining.saturating_sub(1);
                if remaining == 0 {
                    break;
                }
                *y += level * (remaining as f32 / RELEASE_F32);
            }
            self.remaining.store(remaining, Ordering::Relaxed);
        }
        if let Some(last) = out.last() {
            self.emitted.store(last.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Plays a ring to any number of clients at once. It never allocates, locks or waits.
///
/// All clients share one gate. It closes for all of them as soon as one finds that the
/// audio must not be played, and playback restarts at a new offset when it opens again.
/// Between two closings, every client hears the same sample at the same device time.
#[derive(Debug)]
pub struct GateEngine {
    gate: AtomicU64,
    /// Ring position minus device time. This, `floor` and `session` belong to one opening,
    /// and are only written by whoever moved the gate to [`OPENING`].
    offset: AtomicI64,
    /// Everything before this ring position was written before the gate opened.
    floor: AtomicU64,
    session: AtomicU64,
    /// Upper bound on the time that the system had slept at the last cycle.
    slept_ns: AtomicU64,
    closes: AtomicU64,
    reopens: AtomicU64,
}
impl Default for GateEngine {
    fn default() -> Self {
        Self::new()
    }
}
impl GateEngine {
    /// The gate is closed at first.
    pub const fn new() -> Self {
        Self {
            gate: AtomicU64::new(CLOSED),
            offset: AtomicI64::new(0),
            floor: AtomicU64::new(0),
            session: AtomicU64::new(0),
            slept_ns: AtomicU64::new(u64::MAX),
            closes: AtomicU64::new(0),
            reopens: AtomicU64::new(0),
        }
    }
    pub fn is_open(&self) -> bool {
        self.gate.load(Ordering::Acquire) & STATE == OPEN
    }
    /// How often the gate closed after being open.
    pub fn closes(&self) -> u64 {
        self.closes.load(Ordering::Relaxed)
    }
    /// How often the gate opened, including the first time.
    pub fn reopens(&self) -> u64 {
        self.reopens.load(Ordering::Relaxed)
    }
    /// Close the gate. The next cycle may open it again, but plays nothing written before.
    pub fn close(&self) {
        let mut seen = self.gate.load(Ordering::Acquire);
        while seen & STATE != CLOSED && !self.close_from(seen) {
            seen = self.gate.load(Ordering::Acquire);
        }
    }
    /// Close the gate only if it is still at `seen`, so that each closing counts once.
    fn close_from(&self, seen: u64) -> bool {
        let closed = self.gate.compare_exchange(
            seen,
            seen & !STATE | CLOSED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        if closed.is_ok() && seen & STATE == OPEN {
            self.closes.fetch_add(1, Ordering::Relaxed);
        }
        closed.is_ok()
    }
    /// Open the gate if it is still at `seen`, and play from [`TARGET_DELAY`] behind the
    /// producer. If another client is faster, its opening counts.
    fn open_from(&self, seen: u64, ring: &RingReader, write_pos: u64, now: i64) {
        let epoch = (seen >> STATE_BITS).wrapping_add(1) << STATE_BITS;
        let claim = epoch | OPENING;
        let claimed = self
            .gate
            .compare_exchange(seen, claim, Ordering::AcqRel, Ordering::Acquire);
        if claimed.is_err() {
            return;
        }
        let start = write_pos.wrapping_sub(TARGET_DELAY).cast_signed();
        self.offset
            .store(start.wrapping_sub(now), Ordering::Release);
        self.floor.store(write_pos, Ordering::Release);
        self.session.store(ring.session_id(), Ordering::Release);
        // Fails if somebody closed the gate meanwhile, and then it must stay closed.
        let opened =
            self.gate
                .compare_exchange(claim, epoch | OPEN, Ordering::AcqRel, Ordering::Acquire);
        if opened.is_ok() {
            self.reopens.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// Whether the system slept since the last cycle of any client. Then the gate closes
    /// before this is remembered, so no client can miss it.
    fn close_after_sleep(&self, now: &Moment) -> bool {
        let bound = self.slept_ns.load(Ordering::Acquire);
        let slept = now.slept_beyond(bound);
        if slept {
            self.close();
            // If this fails, another client noticed the same sleep.
            let _ = self.slept_ns.compare_exchange(
                bound,
                now.slept_at_most(),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        } else {
            self.slept_ns
                .fetch_min(now.slept_at_most(), Ordering::AcqRel);
        }
        slept
    }
    /// Fill all of `out` for one client. `ring` is `None` while none is attached, and must
    /// stay mapped during this call. Take `now` immediately before it.
    pub fn read_cycle(
        &self,
        client: &Client,
        ring: Option<&RingReader>,
        cycle: Cycle,
        now: &Moment,
        out: &mut [f32],
    ) {
        if out.is_empty() {
            return;
        }
        let heard = self.play(ring, cycle, now, out).unwrap_or_else(|| {
            out.fill(0.);
            SILENT
        });
        client.finish(heard, out);
    }
    /// The gate word of the opening that `out` was filled from. `None` means silence.
    fn play(
        &self,
        ring: Option<&RingReader>,
        cycle: Cycle,
        now: &Moment,
        out: &mut [f32],
    ) -> Option<u64> {
        let slept = self.close_after_sleep(now);
        let gate = self.gate.load(Ordering::Acquire);
        let ready = ring
            .map(|ring| (ring, ring.progress()))
            .filter(|(_, p)| !slept && p.active && is_fresh(p.heartbeat_ns, now.continuous_ns()));
        let Some((ring, progress)) = ready else {
            if gate & STATE == OPEN {
                self.close_from(gate);
            }
            return None;
        };
        match gate & STATE {
            OPEN => {}
            CLOSED => {
                // This cycle would only play what was written before the gate opened.
                self.open_from(gate, ring, progress.write_pos, cycle.current_sample_time);
                return None;
            }
            _ => return None,
        }
        let offset = self.offset.load(Ordering::Acquire);
        let floor = self.floor.load(Ordering::Acquire);
        let session = self.session.load(Ordering::Acquire);
        if self.gate.load(Ordering::Acquire) != gate {
            // These may belong to another opening.
            return None;
        }
        let position = cycle.input_sample_time.wrapping_add(offset);
        let audible = floor.max(progress.fence_pos);
        if session != ring.session_id()
            || !within_lag(&progress, position, out.len())
            || !copy(ring, position, audible, out)
        {
            self.close_from(gate);
            return None;
        }
        Some(gate)
    }
}

/// Whether the producer is past the end of this buffer, but not too far.
fn within_lag(progress: &Progress, position: i64, frames: usize) -> bool {
    let Ok(frames) = i64::try_from(frames) else {
        return false;
    };
    let end = position.wrapping_add(frames);
    let lag = progress.write_pos.cast_signed().wrapping_sub(end);
    u64::try_from(lag).is_ok_and(|lag| lag <= MAX_LAG)
}
/// Copy samples from `position`, with silence before `audible` and a fade after it. Returns
/// false if the producer may have overwritten some of them meanwhile.
fn copy(ring: &RingReader, position: i64, audible: u64, out: &mut [f32]) -> bool {
    let mut first = None;
    let mut at = position;
    for y in out.iter_mut() {
        // Negative before the producer's first sample.
        let sample = u64::try_from(at).ok();
        at = at.wrapping_add(1);
        let Some((sample, age)) = sample.and_then(|n| Some((n, n.checked_sub(audible)?))) else {
            *y = 0.;
            continue;
        };
        first.get_or_insert(sample);
        let x = ring.sample(sample);
        *y = if age == 0 || !x.is_finite() {
            0.
        } else if age < RELEASE as u64 {
            x * (age as f32 / RELEASE_F32)
        } else {
            x
        };
    }
    first.is_none_or(|first| ring.still_holds(first))
}
