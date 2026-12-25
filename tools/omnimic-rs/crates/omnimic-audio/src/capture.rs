//! Microphone callback body and its lock-free path to the DSP thread.
use omnimic_dsp::{BLOCK, Frame, FrameFlags, RATE, frozen::FrozenDetector, meter::Meter};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence},
};

const RING_FRAMES: usize = 32;
const FRAME_NS: u64 = 10_000_000;
/// How long a running stream may be late before silence replaces it.
const LATE_NS: u64 = 5 * FRAME_NS;

/// One `AudioBuffer` viewed as interleaved samples.
#[derive(Clone, Copy)]
pub struct BufferRef<'a> {
    pub data: &'a [f32],
    pub channels: usize,
}

#[derive(Clone, Copy)]
struct Captured {
    epoch: u32,
    frame: Frame,
}

/// Counters shared by the callback, DSP thread and supervisor.
#[derive(Default)]
pub struct CaptureShared {
    route_gen: AtomicU32,
    /// When `route_gen` began. Only audio captured from then on belongs to it.
    route_since_ns: AtomicU64,
    epoch: AtomicU32,
    running: AtomicBool,
    callbacks: AtomicU64,
    overruns: AtomicU64,
    stamp_version: AtomicU32,
    stamp_frames: AtomicU64,
    stamp_host_ns: AtomicU64,
    frozen: AtomicU64,
    dead_input: AtomicBool,
    meter: Meter,
}
impl CaptureShared {
    /// Fence off all audio captured for an earlier route: everything queued, and every
    /// sample older than `now_ns` that a late callback has yet to deliver. Read `now_ns`
    /// after learning of the generation. Repeating the current generation does nothing.
    /// Only the DSP thread may call this.
    pub fn set_route_gen(&self, generation: u32, now_ns: u64) {
        if self.route_gen.load(Ordering::Relaxed) != generation {
            // A callback that sees the new generation then also sees its cutoff. One that
            // sees the new cutoff too early only trims audio of the old generation.
            self.route_since_ns.store(now_ns, Ordering::Relaxed);
            self.route_gen.store(generation, Ordering::Release);
        }
    }
    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Acquire)
    }
    /// Frames lost because the DSP thread fell behind.
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }
    pub fn dead_input(&self) -> bool {
        self.dead_input.load(Ordering::Relaxed)
    }
    /// Level of the audio handed to the DSP thread.
    pub fn meter(&self) -> &Meter {
        &self.meter
    }
    /// Period of the loop detected in the current stream.
    pub fn frozen_period(&self) -> Option<u32> {
        let word = self.frozen.load(Ordering::Acquire);
        let [a, b, c, d, e, f, g, h] = word.to_be_bytes();
        let period = u32::from_be_bytes([e, f, g, h]);
        (period != 0 && u32::from_be_bytes([a, b, c, d]) == self.epoch.load(Ordering::Acquire))
            .then_some(period)
    }
    /// Whether a stream is open. While one is, a late callback is no gap yet.
    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::Release);
    }
    /// Samples delivered before the latest callback, and that callback's start time.
    pub(crate) fn stamp(&self) -> Option<(u64, u64)> {
        for _ in 0..8 {
            let before = self.stamp_version.load(Ordering::Acquire);
            let frames = self.stamp_frames.load(Ordering::Relaxed);
            let host = self.stamp_host_ns.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if before & 1 == 0 && before == self.stamp_version.load(Ordering::Relaxed) {
                return (host != 0).then_some((frames, host));
            }
        }
        None
    }
    fn write_stamp(&self, frames: u64, host_ns: u64) {
        let version = self.stamp_version.load(Ordering::Relaxed);
        self.stamp_version
            .store(version.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.stamp_frames.store(frames, Ordering::Relaxed);
        self.stamp_host_ns.store(host_ns, Ordering::Relaxed);
        self.stamp_version
            .store(version.wrapping_add(2), Ordering::Release);
    }
}

/// Callback-owned state. It never allocates, locks or blocks.
pub struct CaptureIo {
    producer: Producer<Captured>,
    shared: Arc<CaptureShared>,
    pending: Frame,
    fill: usize,
    epoch: u32,
    delivered: u64,
    lost: bool,
}
impl CaptureIo {
    /// Start a new stream; frames queued by earlier streams become stale.
    pub fn begin_epoch(&mut self) {
        self.epoch = self.shared.epoch.load(Ordering::Relaxed).wrapping_add(1);
        self.shared.epoch.store(self.epoch, Ordering::Release);
        self.shared.write_stamp(0, 0);
        self.fill = 0;
        self.delivered = 0;
        self.lost = true;
    }
    /// Copy the first channel into 10 ms frames. `host_ns` is the first sample's time.
    pub fn capture(&mut self, buffers: &[BufferRef<'_>], host_ns: u64) {
        let input = buffers
            .iter()
            .find(|b| b.channels > 0 && !b.data.is_empty());
        if let Some(input) = input {
            self.append(input, host_ns);
        }
        self.shared.callbacks.fetch_add(1, Ordering::Release);
    }
    /// Note that a buffer went missing, so that the audio around it is not joined.
    pub(crate) fn skip(&mut self) {
        self.lost = true;
        self.fill = 0;
    }
    fn append(&mut self, input: &BufferRef<'_>, host_ns: u64) {
        let generation = self.shared.route_gen.load(Ordering::Acquire);
        if self.pending.route_gen != generation {
            self.pending.route_gen = generation;
            self.lost |= self.fill != 0;
            self.fill = 0;
        }
        self.shared.write_stamp(self.delivered, host_ns);
        // The callback may run long after its samples were captured, so their own time
        // decides which route they belong to.
        let since = self.shared.route_since_ns.load(Ordering::Relaxed);
        let early = since
            .saturating_sub(host_ns)
            .saturating_mul(u64::from(RATE))
            .div_ceil(1_000_000_000);
        if early > 0 {
            self.skip();
        }
        let mut offset = 0_u64;
        for sample in input.data.chunks_exact(input.channels) {
            offset += 1;
            if offset <= early {
                continue;
            }
            if self.fill == 0 {
                self.pending.host_ns = host_ns + (offset - 1) * 1_000_000_000 / u64::from(RATE);
            }
            self.pending.pcm[self.fill] = sample[0];
            self.fill += 1;
            if self.fill == BLOCK {
                self.publish();
            }
        }
        self.delivered += offset;
    }
    fn publish(&mut self) {
        self.fill = 0;
        self.pending.flags = if self.lost {
            FrameFlags::DISCONTINUITY
        } else {
            FrameFlags::NONE
        };
        let captured = Captured {
            epoch: self.epoch,
            frame: self.pending,
        };
        self.lost = self.producer.push(captured).is_err();
        if self.lost {
            self.shared.overruns.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// DSP-thread end: fences stale audio, detects loops and fills gaps with silence.
pub struct CaptureReader {
    consumer: Consumer<Captured>,
    shared: Arc<CaptureShared>,
    detector: FrozenDetector,
    epoch: u32,
    seq: u64,
    frozen: bool,
    /// The next frame does not continue the previous one.
    gap: bool,
    /// Silence stands in for the stream, or a new stream began.
    absent: bool,
    last_ns: Option<u64>,
}
impl CaptureReader {
    /// The next 10 ms frame, or `None` when none is due yet. Call until `None`.
    pub fn read(&mut self, now_ns: u64) -> Option<Frame> {
        let generation = self.shared.route_gen.load(Ordering::Acquire);
        let since = self.shared.route_since_ns.load(Ordering::Relaxed);
        let current = self.shared.epoch.load(Ordering::Acquire);
        while let Ok(Captured { epoch, mut frame }) = self.consumer.pop() {
            if epoch != current {
                self.gap = true;
                self.absent = true;
                continue;
            }
            if epoch != self.epoch {
                self.epoch = epoch;
                self.detector.reset();
                self.frozen = false;
                self.gap = true;
                self.absent = true;
            }
            // The microphone still runs, so this is no reason to expect less of it.
            if frame.route_gen != generation || frame.host_ns < since {
                self.gap = true;
                continue;
            }
            self.inspect(&mut frame);
            if self.gap {
                frame.flags |= FrameFlags::DISCONTINUITY;
                self.gap = false;
            }
            self.absent = false;
            self.last_ns = Some(now_ns);
            return Some(self.emit(frame));
        }
        let last = *self.last_ns.get_or_insert(now_ns);
        let running = self.shared.running.load(Ordering::Acquire);
        let wait = if running && !self.absent {
            LATE_NS
        } else {
            FRAME_NS
        };
        let elapsed = now_ns.saturating_sub(last);
        if elapsed < wait {
            return None;
        }
        // Follow the frame clock, but never burst after a long scheduling delay.
        self.last_ns = Some(if elapsed < 2 * LATE_NS {
            last + wait
        } else {
            now_ns
        });
        self.gap = true;
        self.absent = true;
        Some(self.emit(Frame {
            host_ns: now_ns,
            route_gen: generation,
            flags: FrameFlags::SUBSTITUTED_SILENCE,
            ..Frame::default()
        }))
    }
    fn inspect(&mut self, frame: &mut Frame) {
        if !self.frozen {
            for &sample in &frame.pcm {
                if let Some(found) = self.detector.push(sample) {
                    let word = (u64::from(self.epoch) << 32) | u64::from(found.period);
                    self.shared.frozen.store(word, Ordering::Release);
                    self.frozen = true;
                    break;
                }
            }
            self.shared
                .dead_input
                .store(self.detector.dead_input(), Ordering::Relaxed);
        }
        if self.frozen {
            frame.pcm.fill(0.);
            frame.flags |= FrameFlags::SUBSTITUTED_SILENCE;
        }
    }
    fn emit(&mut self, mut frame: Frame) -> Frame {
        frame.seq = self.seq;
        self.seq += 1;
        self.shared.meter.update(&frame.pcm, false);
        frame
    }
}

/// Allocate everything the capture path needs.
pub fn capture_channel() -> (Box<CaptureIo>, CaptureReader, Arc<CaptureShared>) {
    let (producer, consumer) = RingBuffer::new(RING_FRAMES);
    let shared = Arc::new(CaptureShared::default());
    let io = CaptureIo {
        producer,
        shared: Arc::clone(&shared),
        pending: Frame::default(),
        fill: 0,
        epoch: 0,
        delivered: 0,
        lost: false,
    };
    let reader = CaptureReader {
        consumer,
        shared: Arc::clone(&shared),
        detector: FrozenDetector::new(),
        epoch: 0,
        seq: 0,
        frozen: false,
        gap: false,
        absent: false,
        last_ns: None,
    };
    (Box::new(io), reader, shared)
}
