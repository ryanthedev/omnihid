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
/// An opening that was closed before it finished writing `offset`, `floor`, and `session`.
/// The opener still exclusively owns those fields and transitions `CANCELING -> CLOSED`.
const CANCELING: u64 = 3;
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
    /// Device sample time immediately after the last sample delivered.
    next_time: AtomicI64,
}
impl Client {
    pub const fn new() -> Self {
        Self {
            heard: AtomicU64::new(SILENT),
            emitted: AtomicU32::new(0),
            level: AtomicU32::new(0),
            remaining: AtomicU32::new(0),
            next_time: AtomicI64::new(0),
        }
    }
    /// Forget everything, before another client uses this.
    pub fn reset(&self) {
        self.heard.store(SILENT, Ordering::Relaxed);
        self.emitted.store(0, Ordering::Relaxed);
        self.level.store(0, Ordering::Relaxed);
        self.remaining.store(0, Ordering::Relaxed);
        self.next_time.store(0, Ordering::Relaxed);
    }
    /// Finish a buffer that contains audio of the opening `heard`, or silence. If the audio
    /// before it was cut off, fall from the last sample instead of clicking. This repeats
    /// one sample that was already heard and nothing newer.
    fn finish(&self, heard: u64, input_sample_time: i64, out: &mut [f32]) {
        let before = self.heard.swap(heard, Ordering::Relaxed);
        let end_time = input_sample_time.wrapping_add(out.len() as i64);
        let prev_end = self.next_time.swap(end_time, Ordering::Relaxed);
        let elapsed = input_sample_time.wrapping_sub(prev_end);
        let mut remaining = self.remaining.load(Ordering::Relaxed);
        if before != SILENT && before != heard {
            let emitted = self.emitted.load(Ordering::Relaxed);
            self.level.store(emitted, Ordering::Relaxed);
            remaining = if heard == SILENT {
                RELEASE as u32
            } else if elapsed < 0 {
                0
            } else {
                (RELEASE as u32).saturating_sub(u32::try_from(elapsed).unwrap_or(u32::MAX))
            };
        } else if remaining > 0 {
            remaining = if elapsed < 0 {
                0
            } else {
                remaining.saturating_sub(u32::try_from(elapsed).unwrap_or(u32::MAX))
            };
        }
        if remaining > 0 {
            let level = f32::from_bits(self.level.load(Ordering::Relaxed));
            for y in out.iter_mut() {
                // The last one is silent already. Stop, so that it is not minus zero.
                remaining = remaining.saturating_sub(1);
                if remaining == 0 {
                    break;
                }
                let sum = *y + level * (remaining as f32 / RELEASE_F32);
                *y = if sum.is_finite() {
                    sum
                } else if sum.is_nan() {
                    0.
                } else {
                    sum.clamp(f32::MIN, f32::MAX)
                };
            }
        }
        self.remaining.store(remaining, Ordering::Relaxed);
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
    /// When the gate is already [`CLOSED`], advancing its epoch invalidates any reader that
    /// collected an opening snapshot before this close.
    pub fn close(&self) {
        let mut seen = self.gate.load(Ordering::Acquire);
        while matches!(seen & STATE, OPEN | OPENING | CLOSED) && !self.close_from(seen) {
            seen = self.gate.load(Ordering::Acquire);
        }
    }
    /// Close the gate only if it is still at `seen`, so that each closing counts once.
    /// Closing an in-flight opening marks it [`CANCELING`] so its owner keeps exclusive
    /// access to `offset`, `floor`, and `session` until it finishes and releases to [`CLOSED`].
    /// Closing an already [`CLOSED`] gate advances its epoch to invalidate pending openers.
    fn close_from(&self, seen: u64) -> bool {
        let target = match seen & STATE {
            OPEN => (seen & !STATE) | CLOSED,
            OPENING => (seen & !STATE) | CANCELING,
            CLOSED => ((seen >> STATE_BITS).wrapping_add(1) << STATE_BITS) | CLOSED,
            _ => return true,
        };
        let closed =
            self.gate
                .compare_exchange(seen, target, Ordering::AcqRel, Ordering::Acquire);
        if closed.is_ok() && seen & STATE == OPEN {
            self.closes.fetch_add(1, Ordering::Relaxed);
        }
        closed.is_ok()
    }
    /// Open the gate if it is still at `seen`, and play from [`TARGET_DELAY`] behind the
    /// producer. If another client is faster, its opening counts.
    fn open_from(&self, seen: u64, ring: &RingReader, now: &Moment, current_sample_time: i64) {
        self.open_from_with(seen, ring, now, current_sample_time, || {});
    }
    fn open_from_with(
        &self,
        seen: u64,
        ring: &RingReader,
        now: &Moment,
        current_sample_time: i64,
        after_claim: impl FnOnce(),
    ) {
        let epoch = (seen >> STATE_BITS).wrapping_add(1) << STATE_BITS;
        let claim = epoch | OPENING;
        if self
            .gate
            .compare_exchange(seen, claim, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        after_claim();
        // Re-read ring progress after establishing ownership so a stale pre-claim snapshot
        // cannot open the gate if the producer became inactive or expired meanwhile.
        let progress = ring.progress();
        if progress.active && is_fresh(progress.heartbeat_ns, now.continuous_ns()) {
            let start = progress.write_pos.wrapping_sub(TARGET_DELAY).cast_signed();
            self.offset
                .store(start.wrapping_sub(current_sample_time), Ordering::Release);
            self.floor.store(progress.write_pos, Ordering::Release);
            self.session.store(ring.session_id(), Ordering::Release);
            // Publish if still OPENING; if canceled meanwhile, release ownership back to CLOSED.
            if self
                .gate
                .compare_exchange(claim, epoch | OPEN, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.reopens.fetch_add(1, Ordering::Relaxed);
                return;
            }
        } else if self
            .gate
            .compare_exchange(claim, epoch | CLOSED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
        let released = self.gate.compare_exchange(
            epoch | CANCELING,
            epoch | CLOSED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        debug_assert!(released.is_ok());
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
        client.finish(heard, cycle.input_sample_time, out);
    }
    /// The gate word of the opening that `out` was filled from. `None` means silence.
    fn play(
        &self,
        ring: Option<&RingReader>,
        cycle: Cycle,
        now: &Moment,
        out: &mut [f32],
    ) -> Option<u64> {
        self.play_with(ring, cycle, now, out, || {})
    }
    fn play_with(
        &self,
        ring: Option<&RingReader>,
        cycle: Cycle,
        now: &Moment,
        out: &mut [f32],
        before_claim: impl FnOnce(),
    ) -> Option<u64> {
        let slept = self.close_after_sleep(now);
        let gate = self.gate.load(Ordering::Acquire);
        let ready = ring
            .map(|ring| (ring, ring.progress()))
            .filter(|(_, p)| !slept && p.active && is_fresh(p.heartbeat_ns, now.continuous_ns()));
        let Some((ring, progress)) = ready else {
            if matches!(gate & STATE, OPEN | OPENING | CLOSED) {
                self.close_from(gate);
            }
            return None;
        };
        match gate & STATE {
            OPEN => {}
            CLOSED => {
                before_claim();
                // This cycle would only play what was written before the gate opened.
                self.open_from(gate, ring, now, cycle.current_sample_time);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_ring_for_test;
    use std::sync::Barrier;

    #[test]
    fn canceled_opener_cannot_overwrite_newer_opening() {
        let gate = GateEngine::new();
        let (mut writer_a, reader_a) = heap_ring_for_test(11);
        writer_a.set_fence(1, true);
        writer_a.write_samples(&[0.25; 480], 1_000);

        let (mut writer_b, reader_b) = heap_ring_for_test(22);
        writer_b.set_fence(1, true);
        writer_b.write_samples(&[0.75; 1_440], 1_000);

        let claimed = Barrier::new(2);
        let resume = Barrier::new(2);
        let now = Moment::from_readings(1_000, 1_000, 1_000);

        std::thread::scope(|scope| {
            let opener_a = scope.spawn(|| {
                gate.open_from_with(CLOSED, &reader_a, &now, 100, || {
                    claimed.wait();
                    resume.wait();
                });
            });

            // Opener A has claimed OPENING and is suspended before storing offset/floor/session.
            claimed.wait();
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, OPENING);

            // Closing transitions OPENING -> CANCELING without blocking, and is idempotent.
            gate.close();
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CANCELING);
            gate.close();
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CANCELING);
            assert!(!gate.is_open());
            assert_eq!((gate.closes(), gate.reopens()), (0, 0));

            // While opener A still owns the fields, another opener cannot start a new opening.
            let client = Client::new();
            let mut out = [1.0; 480];
            let cycle_b = Cycle {
                input_sample_time: 10_000,
                current_sample_time: 10_480,
            };
            gate.read_cycle(&client, Some(&reader_b), cycle_b, &now, &mut out);
            assert!(out.iter().all(|&x| x == 0.0));
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CANCELING);
            assert!(!gate.is_open());
            assert_eq!((gate.closes(), gate.reopens()), (0, 0));

            // Release opener A: it finishes its stores and releases ownership to CLOSED.
            resume.wait();
            opener_a.join().unwrap();
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CLOSED);
            assert!(!gate.is_open());
            assert_eq!((gate.closes(), gate.reopens()), (0, 0));

            // Now a newer opening succeeds with reader_b's state intact.
            gate.read_cycle(&client, Some(&reader_b), cycle_b, &now, &mut out);
            assert!(gate.is_open());
            assert_eq!((gate.closes(), gate.reopens()), (0, 1));
            let expected_offset = 1_440_u64
                .wrapping_sub(TARGET_DELAY)
                .cast_signed()
                .wrapping_sub(cycle_b.current_sample_time);
            assert_eq!(gate.offset.load(Ordering::Acquire), expected_offset);
            assert_eq!(gate.floor.load(Ordering::Acquire), 1_440);
            assert_eq!(gate.session.load(Ordering::Acquire), 22);

            // Advance reader_b past the fade-in and verify playback delivers reader_b's audio.
            let mut heard = Vec::new();
            let mut device = cycle_b.current_sample_time;
            for _ in 0..4 {
                writer_b.write_samples(&[0.75; 480], 1_000);
                let cycle = Cycle {
                    input_sample_time: device,
                    current_sample_time: device + 480,
                };
                device += 480;
                gate.read_cycle(&client, Some(&reader_b), cycle, &now, &mut out);
                heard.extend_from_slice(&out);
            }
            assert_eq!(heard.last(), Some(&0.75));
        });
    }

    #[test]
    fn close_on_closed_gate_invalidates_reader_suspended_before_claim() {
        let gate = GateEngine::new();
        let (mut writer, reader) = heap_ring_for_test(33);
        writer.set_fence(1, true);
        writer.write_samples(&[0.5; 480], 1_000);

        let before_claim = Barrier::new(2);
        let resume = Barrier::new(2);
        let now = Moment::from_readings(1_000, 1_000, 1_000);
        let cycle = Cycle {
            input_sample_time: 100,
            current_sample_time: 580,
        };

        std::thread::scope(|scope| {
            let reader_thread = scope.spawn(|| {
                let mut out = [0.0; 480];
                gate.play_with(Some(&reader), cycle, &now, &mut out, || {
                    before_claim.wait();
                    resume.wait();
                });
            });

            // Reader has observed CLOSED and a fresh active snapshot, but has not claimed OPENING.
            before_claim.wait();
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CLOSED);

            // Closing the already-CLOSED gate advances its epoch and invalidates the pending opener.
            gate.close();
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CLOSED);
            assert_eq!((gate.closes(), gate.reopens()), (0, 0));

            resume.wait();
            reader_thread.join().unwrap();

            assert!(!gate.is_open());
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CLOSED);
            assert_eq!((gate.closes(), gate.reopens()), (0, 0));
        });
    }

    #[test]
    fn inactive_producer_before_claim_cannot_open_from_stale_snapshot() {
        let gate = GateEngine::new();
        let (mut writer, reader) = heap_ring_for_test(44);
        writer.set_fence(1, true);
        writer.write_samples(&[0.5; 480], 1_000);

        let before_claim = Barrier::new(2);
        let resume = Barrier::new(2);
        let now = Moment::from_readings(1_000, 1_000, 1_000);
        let cycle = Cycle {
            input_sample_time: 100,
            current_sample_time: 580,
        };

        std::thread::scope(|scope| {
            let reader_thread = scope.spawn(|| {
                let mut out = [0.0; 480];
                gate.play_with(Some(&reader), cycle, &now, &mut out, || {
                    before_claim.wait();
                    resume.wait();
                });
            });

            // Reader observed active=true, then suspended before claiming OPENING.
            before_claim.wait();
            // Producer mutes without anyone calling gate.close().
            writer.set_fence(2, false);

            resume.wait();
            reader_thread.join().unwrap();

            assert!(!gate.is_open());
            assert_eq!(gate.gate.load(Ordering::Acquire) & STATE, CLOSED);
            assert_eq!((gate.closes(), gate.reopens()), (0, 0));
        });
    }

    #[test]
    fn release_clamps_non_finite_sum_to_finite() {
        let client = Client::new();
        let mut first = [f32::MAX; 480];
        client.finish(OPEN, 0, &mut first);
        assert!(first.iter().all(|x| x.is_finite()));

        // Contiguous epoch change onto already-large finite samples must remain finite.
        let mut second = [f32::MAX; 480];
        client.finish((1 << STATE_BITS) | OPEN, 480, &mut second);
        assert!(second.iter().all(|x| x.is_finite()));
        assert_eq!(second[0], f32::MAX);
    }
}
