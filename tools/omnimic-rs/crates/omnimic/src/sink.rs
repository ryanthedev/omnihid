//! Remote end: authenticated UDP audio in, OmniMic.driver or BlackHole out.
use crate::{
    audio::{
        backend::{
            AudioBackend, BackendError, Clock, DeviceId, DeviceInfo, Direction, MicAuthorization,
            PullSource, RingDriverStatus, event,
        },
        capture::capture_channel,
        hal::{HalBackend, MachClock},
        playback::{BufferMut, PlaybackIo, PlaybackShared, open_sink},
        supervisor::{
            CaptureConfig, DeviceSelector, ResolveError, State, Supervisor, resolve_input_by_uid,
            resolve_output,
        },
    },
    denoise::Realtime,
    dsp::{BLOCK, FrameFlags, resample::Resampler},
    net::{Discover, Endpoint, Waker, Wakeup, candidates, now_ms, refresh, wait, waker},
    proto::{
        crypto::{Session, Sessions},
        handshake::{CandidateAddr, Class, Message, VERSION, read_frame, write_frame},
        jitter::{self, JitterBuffer},
        packet::*,
        telemetry::PLAYING,
    },
    realtime::Schedule,
    transport::Log,
};
use omnimic_ring::{
    OMNIMIC_NAME, OMNIMIC_UID, PROP_RING_SELECTOR, PROP_STATUS_SELECTOR, RingWriter,
};
use rtrb::{Consumer, Producer, RingBuffer};
use serde_json::{Value, json};
use std::{
    any::Any,
    fs::{File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub mod cost;
pub mod replay;

pub const AUTO_DEVICE: &str = "auto";
pub const DEVICE: &str = "BlackHole 2ch";
pub const BLACKHOLE_2CH_UID: &str = "BlackHole2ch_UID";
const SHM_BLOCK: usize = 240;
const SHM_PERIOD_NS: u64 = 5_000_000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(2);
const ATTACH_RETRY_WINDOW: Duration = Duration::from_millis(500);

/// Custom HAL property bridge for `OmniMic.driver` (`'omrg'` and `'omst'`).
pub trait RingDriverBridge {
    fn attach_ring(&self, id: DeviceId, name: &str) -> Result<(), BackendError>;
    fn driver_status(&self, id: DeviceId) -> Result<RingDriverStatus, BackendError>;
}
impl RingDriverBridge for HalBackend {
    fn attach_ring(&self, id: DeviceId, name: &str) -> Result<(), BackendError> {
        self.set_string_property(id, PROP_RING_SELECTOR, name)
    }
    fn driver_status(&self, id: DeviceId) -> Result<RingDriverStatus, BackendError> {
        self.get_status_plist(id, PROP_STATUS_SELECTOR)
    }
}
pub(crate) fn hal_bridge<B: 'static>(backend: &B) -> Option<&dyn RingDriverBridge> {
    (backend as &dyn Any)
        .downcast_ref::<HalBackend>()
        .map(|h| h as &dyn RingDriverBridge)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkBackendKind {
    ShmDriver,
    HalPlayback,
}
impl SinkBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ShmDriver => "shm_driver",
            Self::HalPlayback => "hal_playback",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ResolvedTarget {
    ShmDriver(DeviceInfo),
    HalPlayback(DeviceInfo),
}
impl ResolvedTarget {
    pub(crate) fn device(&self) -> &DeviceInfo {
        match self {
            Self::ShmDriver(d) | Self::HalPlayback(d) => d,
        }
    }
    pub(crate) fn kind(&self) -> SinkBackendKind {
        match self {
            Self::ShmDriver(_) => SinkBackendKind::ShmDriver,
            Self::HalPlayback(_) => SinkBackendKind::HalPlayback,
        }
    }
}

/// Resolve `OmniMic_UID` when it is live and input-only (`output_channels == 0`).
pub(crate) fn find_omnimic_driver<B: AudioBackend>(backend: &B) -> Option<DeviceInfo> {
    resolve_input_by_uid(backend, OMNIMIC_UID)
        .ok()
        .filter(|d| d.output_channels == 0 && d.input_channels > 0)
}

/// Resolve `--device`: `"auto"` prefers live `OmniMic_UID` (`output_channels == 0`),
/// falling back to the virtual `BlackHole2ch_UID` device, and failing if neither exists
/// (never speakers or a physical device sharing the display name).
pub(crate) fn resolve_sink_target<B: AudioBackend>(
    backend: &B,
    name: &str,
) -> Result<ResolvedTarget, ResolveError> {
    if name == AUTO_DEVICE {
        if let Some(driver) = find_omnimic_driver(backend) {
            return Ok(ResolvedTarget::ShmDriver(driver));
        }
        let selector = DeviceSelector::Uid(BLACKHOLE_2CH_UID.into());
        let device = resolve_output(backend, &selector)?;
        if device.transport != crate::audio::backend::Transport::Virtual {
            return Err(ResolveError::Missing(selector));
        }
        return Ok(ResolvedTarget::HalPlayback(device));
    }
    if name == OMNIMIC_NAME || name == OMNIMIC_UID {
        return find_omnimic_driver(backend)
            .map(ResolvedTarget::ShmDriver)
            .ok_or_else(|| ResolveError::Missing(DeviceSelector::Uid(OMNIMIC_UID.into())));
    }
    resolve_output(backend, &DeviceSelector::Name(name.into())).map(ResolvedTarget::HalPlayback)
}

/// Create a `RingWriter`, attach it to `OmniMic.driver` via `'omrg'`, wait for `'omst'`
/// `session_id` confirmation, and `shm_unlink()` the name.
pub(crate) fn attach_ring_writer(
    bridge: &dyn RingDriverBridge,
    device_id: DeviceId,
    initial_route_gen: u32,
    clock: &impl Clock,
) -> io::Result<RingWriter> {
    let mut writer = RingWriter::create().map_err(io::Error::other)?;
    writer.set_fence(initial_route_gen, false);
    writer.write_samples(&[], clock.continuous_ns());

    let retry_until = Instant::now() + ATTACH_RETRY_WINDOW;
    loop {
        match bridge.attach_ring(device_id, writer.name()) {
            Ok(()) => break,
            Err(BackendError::Os(_)) if Instant::now() < retry_until => {
                // Previous producer's anti-hijack freshness window (250ms) may still be expiring.
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(io::Error::other(format!(
                    "failed to attach shm ring to OmniMic.driver: {e}"
                )));
            }
        }
    }

    let deadline = Instant::now() + ATTACH_TIMEOUT;
    loop {
        match bridge.driver_status(device_id) {
            Ok(status) if status.poisoned => {
                return Err(io::Error::other("OmniMic.driver is poisoned"));
            }
            Ok(status) if status.attached && status.session_id == writer.session_id() => {
                break;
            }
            Ok(_) if Instant::now() < deadline => {
                writer.write_samples(&[], clock.continuous_ns());
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(10));
            }
            Ok(status) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "OmniMic.driver did not confirm session {} (got session {}, attached {})",
                        writer.session_id(),
                        status.session_id,
                        status.attached
                    ),
                ));
            }
            Err(e) => {
                return Err(io::Error::other(format!(
                    "failed to read OmniMic.driver status: {e}"
                )));
            }
        }
    }

    writer.unlink().map_err(io::Error::other)?;
    Ok(writer)
}

/// Time-constrained pump thread that pulls 240/480-sample blocks from `PlaybackIo`
/// and writes them into `OmniMic.driver`'s shared-memory ring.
pub struct ShmFeeder {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<Box<PlaybackIo>>,
}
impl ShmFeeder {
    fn start(
        mut writer: RingWriter,
        mut io: Box<PlaybackIo>,
        shared: Arc<Shared>,
        initial_fence: u64,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("shm-feeder".into())
            .spawn(move || {
                // The Studio logs what a sink prints.
                let log: Log = Arc::new(|line| eprintln!("{line}"));
                Schedule::driver_feed(&log).enter();
                let clock = MachClock::new();
                let mut buf = [0.0_f32; BLOCK];
                let mut last_fence = initial_fence;
                let mut next_ns = clock.now_ns();
                while !stopped.load(Ordering::Relaxed) {
                    let now = clock.now_ns();
                    if now < next_ns {
                        thread::sleep(Duration::from_nanos(next_ns - now));
                    }
                    let now = clock.now_ns();
                    let behind_ns = now.saturating_sub(next_ns);
                    // Pull 240 samples (5 ms) normally, or 480 samples (10 ms) if one tick behind.
                    let frames = if behind_ns >= SHM_PERIOD_NS {
                        BLOCK
                    } else {
                        SHM_BLOCK
                    };
                    let step_ns = if frames == BLOCK {
                        SHM_PERIOD_NS * 2
                    } else {
                        SHM_PERIOD_NS
                    };
                    if behind_ns > SHM_PERIOD_NS * 4 {
                        next_ns = now + SHM_PERIOD_NS;
                    } else {
                        next_ns += step_ns;
                    }

                    // Update fence_pos + fence BEFORE render so old samples cannot leak.
                    let fence_word = shared.fence.load(Ordering::Acquire);
                    if fence_word != last_fence {
                        last_fence = fence_word;
                        let (route_gen, active) = unpack(fence_word);
                        writer.set_fence(route_gen, active != 0);
                    }

                    io.render(&mut [BufferMut {
                        data: &mut buf[..frames],
                        channels: 1,
                    }]);
                    writer.write_samples(&buf[..frames], clock.continuous_ns());
                }
                let (route_gen, _) = unpack(last_fence);
                writer.set_fence(route_gen.saturating_add(1), false);
                io
            })?;
        Ok(Self { stop, handle })
    }
    pub fn stop(self) -> Box<PlaybackIo> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().expect("shm-feeder thread panicked")
    }
}

/// Active output backend for a running sink.
pub enum SinkOutput<P> {
    ShmDriver {
        device_id: DeviceId,
        device_uid: String,
        session_id: u64,
        feeder: ShmFeeder,
    },
    HalPlayback {
        device_id: DeviceId,
        device_uid: String,
        stream: P,
    },
}
impl<P> SinkOutput<P> {
    fn device_id(&self) -> DeviceId {
        match self {
            Self::ShmDriver { device_id, .. } | Self::HalPlayback { device_id, .. } => *device_id,
        }
    }
    fn device_uid(&self) -> &str {
        match self {
            Self::ShmDriver { device_uid, .. } | Self::HalPlayback { device_uid, .. } => device_uid,
        }
    }
    fn session_id(&self) -> Option<u64> {
        match self {
            Self::ShmDriver { session_id, .. } => Some(*session_id),
            Self::HalPlayback { .. } => None,
        }
    }
    fn kind(&self) -> SinkBackendKind {
        match self {
            Self::ShmDriver { .. } => SinkBackendKind::ShmDriver,
            Self::HalPlayback { .. } => SinkBackendKind::HalPlayback,
        }
    }
    fn close<B: AudioBackend<Playback = P>>(self, backend: &mut B) -> Box<PlaybackIo> {
        match self {
            Self::ShmDriver { feeder, .. } => feeder.stop(),
            Self::HalPlayback { stream, .. } => backend.close_playback(stream),
        }
    }
}
/// Age at which received audio is no longer played, however late the link delivers the rest.
const EXPIRY_US: u64 = 2_000_000;
/// Without audio for this long, the sink is silent and keeps what it holds until it gets audio
/// of the same route that was sent as recently. The Studio relies on it: `SILENCE_LEASE_MS`
/// after the last packet, which is a little longer, it lets another Mac play. What it sent
/// before that may arrive much later. This is longer than the largest target.
const QUIET_US: u64 = 450_000;
/// Between two callbacks. Nobody can tell what happened to the route while the device stood
/// still, so older audio than `HUNG_AGE_US` is then as stale as after a sleep.
const HUNG_US: u64 = 300_000;
const HUNG_AGE_US: u64 = 250_000;
/// Samples over which output that is cut off falls to zero.
const RELEASE: usize = 96;
const ACK_MS: u64 = 20;
const REFRESH_MS: u64 = 2000;
/// The Studio sends at least four packets a second. Losing them all means that this
/// connection is dead even if SSH has not noticed, and must release the device.
const ORPHAN_MS: u64 = 15_000;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const CONFIG_WAIT: Duration = Duration::from_secs(30);
const RENDER_WAIT: Duration = Duration::from_secs(10);
const STALL: Duration = Duration::from_millis(1000);
/// Frames between the receiver and the callback. All that piles up in the longest stall must
/// fit, which may be more than is played in the end: if the newest frames were lost here, a
/// second gap would follow the first.
const RING: usize = 512;

pub struct Options {
    pub lock_path: PathBuf,
    pub device: String,
    pub discover: Discover,
    /// Overlay addresses from this machine's own configuration, if it has one. Besides
    /// these, only the address that the Studio's configuration names for it may be bound.
    pub overlay: Vec<Ipv4Addr>,
}

/// Microseconds on a clock that keeps running while the system sleeps. Audio ages during
/// sleep, too: the Studio may already have given the route to another sink. Every time in
/// microseconds here is on this clock, so that they can be compared.
fn age_clock_us(clock: &impl Clock) -> u64 {
    clock.continuous_ns() / 1000
}

/// Rounding error when comparing readings of the two clocks.
const ROUNDING_NS: u64 = 1000;
/// A time on [`age_clock_us`] that also tells whether the system slept since an earlier one.
#[derive(Clone, Copy)]
struct Moment {
    us: u64,
    /// Bounds on the total time slept until now. The clocks cannot be read together, so
    /// plainly subtracting them would take every pause in between for a sleep.
    slept_ns: (u64, u64),
}
impl Moment {
    fn now(clock: &impl Clock) -> Self {
        let before = clock.now_ns();
        let continuous = clock.continuous_ns();
        let after = clock.now_ns();
        Self {
            us: continuous / 1000,
            slept_ns: (
                continuous.saturating_sub(after),
                continuous.saturating_sub(before),
            ),
        }
    }
    fn slept_since(&self, earlier: &Self) -> bool {
        self.slept_ns.0 > earlier.slept_ns.1 + ROUNDING_NS
    }
    /// Without a sleep since `earlier`, the upper bound from then still holds. Keeping the
    /// lower one means that a sleep hidden by an inexact reading is noticed later.
    fn following(mut self, earlier: &Self) -> Self {
        if !self.slept_since(earlier) {
            self.slept_ns.1 = self.slept_ns.1.min(earlier.slept_ns.1);
        }
        self
    }
}

struct Packet {
    route_gen: u32,
    timestamp: u64,
    /// The earliest that it can have arrived, on [`age_clock_us`]. Its age counts from here.
    arrival_us: u64,
    /// When it was read from the socket. This is the better estimate for measuring jitter,
    /// but says nothing about how long it had been waiting.
    read_us: u64,
    samples: [i16; jitter::FRAME],
}

fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}
fn unpack(word: u64) -> (u32, u32) {
    let [a, b, c, d, e, f, g, h] = word.to_be_bytes();
    (
        u32::from_be_bytes([a, b, c, d]),
        u32::from_be_bytes([e, f, g, h]),
    )
}
/// A counter as sent on the wire, where it saturates.
fn wire32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Written by the render callback, except for `fence`.
#[derive(Default)]
struct Shared {
    /// Newest fence as (generation, active). It bypasses the ring, so it cannot be lost.
    fence: AtomicU64,
    /// Generation of the last block handed to the device in full, and its state flags.
    rendered: AtomicU64,
    rendered_samples: AtomicU64,
    callback_us: AtomicU64,
    /// Longest time between callbacks since the receiver last took it.
    pause_us: AtomicU64,
    depth: AtomicU64,
    target: AtomicU64,
    jitter_us: AtomicU64,
    underruns: AtomicU64,
    overflows: AtomicU64,
    late: AtomicU64,
    reordered: AtomicU64,
    concealed: AtomicU64,
    caught_up: AtomicU64,
    discarded: AtomicU64,
    latency: AtomicU64,
}
impl Shared {
    /// Called by the receiver thread only. Older fences lose, and silence is final.
    fn raise(&self, generation: u32, active: bool) {
        let (old, was_active) = unpack(self.fence.load(Ordering::Relaxed));
        if generation > old || (generation == old && was_active != 0 && !active) {
            let word = pack(generation, u32::from(active));
            self.fence.store(word, Ordering::Release);
        }
    }
}

/// Learns which input the device gets, and changes nothing. Live playback has none.
trait Observer {
    /// The jitter buffer rendered one sample of the timeline, or something in place of one.
    fn rendered(&mut self, _source: Option<jitter::Source>, _value: i16) {}
    /// The next `read` rendered samples became the next `written` ones of the output, while
    /// the target was `target` samples.
    fn played(&mut self, _read: usize, _written: usize, _target: usize) {}
    /// What was rendered but not played yet never will be.
    fn cut(&mut self) {}
}
impl Observer for () {}

/// The render callback's source. It never allocates, locks, logs or does I/O.
struct Playout<C, O = ()> {
    packets: Consumer<Packet>,
    shared: Arc<Shared>,
    clock: C,
    buffer: JitterBuffer,
    resampler: Resampler,
    fence: Option<u64>,
    block: [f32; BLOCK],
    used: usize,
    /// What `block` contains, reported once it has been played.
    rendering: (u32, u32),
    playing_samples: u64,
    /// Arrival of the newest accepted packet.
    heard_us: u64,
    /// When the newest packet would have arrived over the link at its fastest. That is hardly
    /// after the Studio sent it.
    sent_us: u64,
    /// The sink was cut off, and another Mac may play now. Late audio does not disprove it, and
    /// the fence may be right behind. By this time it would be here, so the audio only looks
    /// late because the Studio itself stood still.
    quiet_until: u64,
    /// Whether that was too long ago at the last callback.
    expired: bool,
    /// Audio that became too old here without being played.
    expired_samples: u64,
    /// The last callback.
    called: Moment,
    /// Audio that arrived before this may be from before the system slept.
    woke_us: u64,
    /// `buffer.discards` when `block` was rendered.
    discards: u64,
    /// The last sample given to the device.
    emitted: f32,
    /// Where the last cut left the output, and samples since then.
    release: (f32, usize),
    observer: O,
}
impl<C: Clock> Playout<C> {
    fn new(path: u8, packets: Consumer<Packet>, shared: Arc<Shared>, clock: C) -> Self {
        Self::observed(path, packets, shared, clock, ())
    }
}
impl<C: Clock, O: Observer> Playout<C, O> {
    fn observed(
        path: u8,
        packets: Consumer<Packet>,
        shared: Arc<Shared>,
        clock: C,
        observer: O,
    ) -> Self {
        let called = Moment::now(&clock);
        Self {
            packets,
            shared,
            clock,
            buffer: JitterBuffer::with_external_drift(path),
            resampler: Resampler::new(),
            fence: None,
            block: [0.; BLOCK],
            used: BLOCK,
            rendering: (0, 0),
            playing_samples: 0,
            heard_us: 0,
            sent_us: 0,
            quiet_until: 0,
            expired: true,
            expired_samples: 0,
            called,
            woke_us: 0,
            discards: 0,
            emitted: 0.,
            release: (0., RELEASE),
            observer,
        }
    }
    fn next_block(&mut self) {
        let mut pcm = [0; BLOCK];
        let observer = &mut self.observer;
        self.buffer
            .render_traced(&mut pcm, |source, value| observer.rendered(source, value));
        for (out, sample) in self.block.iter_mut().zip(pcm) {
            *out = f32::from(sample) / 32_768.;
        }
        self.used = 0;
        let playing = self.buffer.state() == jitter::State::Playing;
        let generation = self.buffer.generation().unwrap_or(0);
        if generation != self.rendering.0 {
            self.playing_samples = 0;
        }
        self.rendering = (generation, if playing { PLAYING } else { 0 });
        self.resampler.drift().set_ppm(self.buffer.ppm);
    }
    fn finish_block(&mut self) {
        let (generation, flags) = self.rendering;
        if flags & PLAYING != 0 {
            self.playing_samples += BLOCK as u64;
        }
        let (s, b) = (&self.shared, &self.buffer);
        let set = |cell: &AtomicU64, value| cell.store(value, Ordering::Relaxed);
        set(&s.rendered_samples, self.playing_samples);
        set(&s.depth, b.depth_samples());
        set(&s.target, (b.target_frames() * BLOCK) as u64);
        set(&s.jitter_us, b.jitter_us as u64);
        set(&s.underruns, b.underruns);
        set(&s.overflows, b.overflows);
        set(&s.late, b.late);
        set(&s.reordered, b.reordered);
        set(&s.concealed, b.concealed_samples);
        set(&s.caught_up, b.caught_up_samples);
        set(&s.discarded, b.discarded_samples + self.expired_samples);
        set(&s.latency, b.latency_samples());
        s.rendered.store(pack(generation, flags), Ordering::Release);
    }
    /// Drop audio that was taken out of the buffer but not played yet. It is not reported
    /// as rendered. `soft` lets the output fall from its last level instead of clicking,
    /// which repeats one sample that was already heard and nothing newer.
    fn cut(&mut self, soft: bool) {
        self.used = BLOCK;
        self.observer.cut();
        self.resampler.reset();
        self.buffer.forget_output();
        self.release = (if soft { self.emitted } else { 0. }, 0);
    }
    fn pull_now(&mut self, out: &mut [f32]) {
        let now = Moment::now(&self.clock).following(&self.called);
        let slept = now.slept_since(&self.called);
        self.called = now;
        self.pull_at(now.us, slept, out);
    }
    fn heed_fence(&mut self) {
        let fence = self.shared.fence.load(Ordering::Acquire);
        if self.fence.replace(fence) != Some(fence) {
            let (generation, active) = unpack(fence);
            self.buffer.fence(generation, active != 0);
        }
    }
    /// Take what the receiver has passed on, except for what is `oldest` or older.
    fn take(&mut self, now: u64, oldest: u64) {
        while let Ok(p) = self.packets.pop() {
            // A new generation fences the buffer here, even if its fence message was lost.
            if p.arrival_us < self.woke_us {
                continue;
            }
            if now.saturating_sub(p.arrival_us) >= oldest {
                if self.buffer.generation() == Some(p.route_gen) {
                    self.expired_samples += BLOCK as u64;
                }
                continue;
            }
            if self
                .buffer
                .push(p.route_gen, p.timestamp, &p.samples, p.read_us)
            {
                self.heard_us = self.heard_us.max(p.arrival_us);
                let sent_us = p.arrival_us.saturating_sub(self.buffer.lateness_us());
                self.sent_us = self.sent_us.max(sent_us);
            }
        }
        // These packets may have been read together with a fence that was not there before.
        self.heed_fence();
    }
    /// `slept` says whether the system slept since the last callback.
    fn pull_at(&mut self, now: u64, slept: bool, out: &mut [f32]) {
        let before = self.shared.callback_us.swap(now, Ordering::AcqRel);
        let pause = if before == 0 {
            0
        } else {
            now.saturating_sub(before)
        };
        self.shared.pause_us.fetch_max(pause, Ordering::Relaxed);
        // Time passes even when callbacks do not, or when the system sleeps. Judge what is
        // held before adding to it. However short a sleep was, the route may have moved.
        if slept {
            self.woke_us = now;
        }
        let hung = pause >= HUNG_US;
        let oldest = if hung { HUNG_AGE_US } else { EXPIRY_US };
        let expired = slept || hung || now.saturating_sub(self.heard_us) >= EXPIRY_US;
        let was_expired = std::mem::replace(&mut self.expired, expired);
        if expired {
            // What a sleep makes stale was not meant to be heard any more.
            if !slept {
                self.expired_samples += self.buffer.depth_samples();
            }
            self.buffer.expire();
        }
        self.heed_fence();
        self.take(now, oldest);
        if slept || expired && !was_expired || self.discards != self.buffer.discards {
            self.discards = self.buffer.discards;
            self.cut(!expired);
        }
        let recent = |us: u64| now.saturating_sub(us) < QUIET_US;
        if !recent(self.heard_us) {
            self.quiet_until = now + EXPIRY_US;
        } else if recent(self.sent_us) {
            self.quiet_until = 0;
        }
        self.buffer.hold(now < self.quiet_until);
        let mut written = 0;
        while written < out.len() {
            if self.used == BLOCK {
                self.next_block();
            }
            let progress = self
                .resampler
                .process(&self.block[self.used..], &mut out[written..]);
            self.used += progress.read;
            written += progress.written;
            let target = self.buffer.target_frames() * BLOCK;
            self.observer
                .played(progress.read, progress.written, target);
            if self.used == BLOCK {
                self.finish_block();
            }
        }
        let (level, since) = &mut self.release;
        for y in out.iter_mut().take(RELEASE - *since) {
            *y += *level * (1. - *since as f32 / RELEASE as f32);
            *since += 1;
        }
        self.emitted = out.last().copied().unwrap_or(self.emitted);
    }
}
impl<C: Clock + Send, O: Observer + Send> PullSource for Playout<C, O> {
    fn pull(&mut self, out: &mut [f32]) {
        self.pull_now(out);
    }
}

/// Counts unique frames and holes, and rejects the second copy of a duplicated frame.
#[derive(Default)]
struct Arrivals {
    generation: Option<u32>,
    first: u64,
    high: u64,
    /// Whether each of the last frames up to `high` was there, by its number.
    seen: [u64; WINDOW / 64],
    count: u64,
    /// Totals of earlier generations.
    received: u64,
    lost: u64,
}
/// Frames that `Arrivals` remembers. Playback has a place for as many.
const WINDOW: usize = 256;
impl Arrivals {
    /// Remember frame `n`, and tell whether it is new.
    fn mark(&mut self, n: u64) -> bool {
        let n = n as usize % WINDOW;
        let (word, bit) = (&mut self.seen[n / 64], 1 << (n % 64));
        let new = *word & bit == 0;
        *word |= bit;
        new
    }
    fn holes(&self) -> u64 {
        if self.count == 0 {
            return 0;
        }
        (self.high - self.first + 1).saturating_sub(self.count)
    }
    fn accept(&mut self, generation: u32, timestamp: u64) -> bool {
        let n = timestamp / jitter::FRAME as u64;
        if self.generation.is_some_and(|g| generation < g) {
            return false;
        }
        if self.generation != Some(generation) {
            *self = Self {
                generation: Some(generation),
                first: n,
                high: n,
                seen: [0; WINDOW / 64],
                count: 1,
                received: self.received + self.count,
                lost: self.lost + self.holes(),
            };
            self.mark(n);
            return true;
        }
        if n > self.high {
            // Frames in between are missing so far.
            for missing in (self.high + 1..=n).take(WINDOW) {
                let missing = missing as usize % WINDOW;
                self.seen[missing / 64] &= !(1 << (missing % 64));
            }
            self.mark(n);
            self.high = n;
        } else {
            if self.high - n >= WINDOW as u64 || !self.mark(n) {
                return false;
            }
            self.first = self.first.min(n);
        }
        self.count += 1;
        true
    }
    fn totals(&self) -> (u32, u32) {
        (
            wire32(self.received + self.count),
            wire32(self.lost + self.holes()),
        )
    }
}

/// A maximum over the last one to two seconds.
#[derive(Default)]
struct Longest {
    current: u64,
    previous: u64,
    since_us: u64,
}
impl Longest {
    const PERIOD_US: u64 = 1_000_000;
    fn get(&mut self, now_us: u64) -> u64 {
        let age = now_us.saturating_sub(self.since_us);
        if age >= Self::PERIOD_US {
            self.previous = if age < 2 * Self::PERIOD_US {
                self.current
            } else {
                0
            };
            self.current = 0;
            self.since_us = now_us;
        }
        self.current.max(self.previous)
    }
    fn record(&mut self, us: u64, now_us: u64) {
        self.get(now_us);
        self.current = self.current.max(us);
    }
}

/// Never a sequence number, so it echoes nothing.
const NO_ECHO: u32 = u32::MAX;
#[derive(Clone, Copy)]
struct Peer {
    endpoint: usize,
    address: SocketAddr,
    heard: u64,
    echo_seq: u32,
    echo_challenge: u64,
    acked: u64,
}

/// What the Studio sent over SSH.
enum Order {
    Message(Message),
    /// A `Rekey`, with the session already derived from its secret.
    Key(Session),
}
impl From<Message> for Order {
    fn from(message: Message) -> Self {
        match message {
            Message::Rekey {
                session_id,
                secret_b64,
            } => Self::Key(Session::new(&secret_b64, session_id, false, now_ms())),
            other => Self::Message(other),
        }
    }
}

/// Hands received audio to the render callback, unless it may be too old to play.
struct Intake<C> {
    clock: C,
    packets: Producer<Packet>,
    /// Audio that waits until the sockets are empty. A fence may be behind it.
    unread: Vec<Packet>,
    arrivals: Arrivals,
    /// Generation and time of the last audio packet, and the longest time between two.
    last_audio: Option<(u32, u64)>,
    gap: Longest,
    dropped: u64,
    /// Whatever is unread in the sockets arrived after this.
    drained: Moment,
}
/// What reading the sockets empty has shown so far.
#[derive(Default)]
struct Reading {
    stalled: bool,
    drained: Option<Moment>,
}
impl<C: Clock> Intake<C> {
    /// `drained` is a time before any audio can have arrived.
    fn new(clock: C, packets: Producer<Packet>, drained: Moment) -> Self {
        Self {
            clock,
            unread: Vec::with_capacity(packets.buffer().capacity()),
            packets,
            arrivals: Arrivals::default(),
            last_audio: None,
            gap: Longest::default(),
            dropped: 0,
            drained,
        }
    }
    /// The next datagram of a socket and when it was read, or `None` if `next` has no more.
    fn read<T>(&self, reading: &mut Reading, next: impl FnOnce() -> Option<T>) -> Option<(T, u64)> {
        let asked = Moment::now(&self.clock);
        let Some(datagram) = next() else {
            // The first endpoint has been filling up for the longest.
            reading.drained.get_or_insert(asked);
            return None;
        };
        // Datagrams carry no arrival time. After any sleep or a long pause, even one
        // in the middle of reading, audio may have waited in the socket for all of
        // it, so it is too old to play.
        let read = Moment::now(&self.clock);
        reading.stalled |=
            read.slept_since(&self.drained) || read.us.saturating_sub(self.drained.us) >= EXPIRY_US;
        Some((datagram, read.us))
    }
    /// Every socket was read empty, so a fence that arrived with this audio is raised.
    fn finish(&mut self, reading: Reading) {
        self.pass_on();
        self.drained = reading
            .drained
            .unwrap_or_else(|| Moment::now(&self.clock))
            .following(&self.drained);
    }
    fn audio(
        &mut self,
        reading: &Reading,
        route_gen: u32,
        timestamp: u64,
        samples: impl FnOnce() -> [i16; jitter::FRAME],
        read_us: u64,
    ) {
        if reading.stalled {
            self.dropped += 1;
            return;
        }
        if !self.arrivals.accept(route_gen, timestamp) {
            return;
        }
        let last = self.last_audio.replace((route_gen, read_us));
        if let Some((generation, at)) = last
            && generation == route_gen
        {
            self.gap.record(read_us.saturating_sub(at), read_us);
        }
        let packet = Packet {
            route_gen,
            timestamp,
            arrival_us: self.drained.us,
            read_us,
            samples: samples(),
        };
        // No socket holds as much, so this only happens if more arrives all the time.
        if self.unread.len() == self.unread.capacity() {
            self.pass_on();
        }
        self.unread.push(packet);
    }
    /// Everything at once, so that no callback sees only a part.
    fn pass_on(&mut self) {
        let free = self.packets.slots().min(self.unread.len());
        self.dropped += (self.unread.len() - free) as u64;
        if let Ok(chunk) = self.packets.write_chunk_uninit(free) {
            chunk.fill_from_iter(self.unread.drain(..));
        }
        self.unread.clear();
    }
}

/// The dedicated UDP thread. It is the only producer for the render callback. It is
/// real-time, so discovery and everything to do with SSH happen on other threads.
struct Receiving<C> {
    intake: Intake<C>,
    endpoints: Vec<Arc<Endpoint>>,
    /// Replacements for `endpoints`.
    moved: Receiver<Vec<Arc<Endpoint>>>,
    sessions: Sessions,
    shared: Arc<Shared>,
    playback: Arc<PlaybackShared>,
    /// When this thread last ran, and the longest that it or the playback did not.
    ran_us: u64,
    pause: Longest,
    peers: [Option<Peer>; 2],
    heard: u64,
    control: Sender<Message>,
}
impl<C: Clock> Receiving<C> {
    fn run(
        mut self,
        inbox: &Receiver<Order>,
        wakeup: &Wakeup,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        // The Studio logs what a sink prints.
        let log: Log = Arc::new(|line| eprintln!("{line}"));
        Schedule::media(&log).enter();
        while !stop.load(Ordering::Relaxed) {
            wait(&self.endpoints, wakeup, Duration::from_millis(ACK_MS / 2))?;
            let now = age_clock_us(&self.intake.clock);
            let ran = std::mem::replace(&mut self.ran_us, now);
            if ran != 0 {
                self.pause.record(now.saturating_sub(ran), now);
            }
            loop {
                match inbox.try_recv() {
                    Ok(order) => self.command(order)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    // SSH closed: the Studio is gone.
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            self.receive()?;
            let now = now_ms();
            self.sessions.expire(now);
            for path in [LAN, OVERLAY] {
                if self.peers[slot(path)].is_some_and(|p| now - p.acked >= ACK_MS) {
                    self.acknowledge(path, now)?;
                }
            }
            if now - self.heard >= ORPHAN_MS {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no authenticated UDP packets from the Studio",
                ));
            }
            while let Ok(endpoints) = self.moved.try_recv() {
                self.endpoints = endpoints;
                // Socket positions may have moved. The next packet restores its path.
                self.peers = [None; 2];
            }
        }
        Ok(())
    }
    fn command(&mut self, order: Order) -> io::Result<()> {
        let message = match order {
            Order::Message(message) => message,
            Order::Key(session) => {
                self.sessions
                    .rotate(session, now_ms())
                    .map_err(|_| invalid("Rekey reused a session"))?;
                // Echoes name sequence numbers of the old session.
                for peer in self.peers.iter_mut().flatten() {
                    peer.echo_seq = NO_ECHO;
                    peer.echo_challenge = 0;
                }
                return Ok(());
            }
        };
        match message {
            Message::RouteFence { route_gen, active } => self.shared.raise(route_gen, active),
            // Replies go to the authenticated source address. Where the Studio can be
            // reached says nothing about which of our own tunnels may be used.
            Message::CandidatesUpdate { .. } => {}
            Message::MeterRequest { id } => {
                let (power, samples) = self.playback.energy();
                self.control
                    .send(Message::Meter { id, power, samples })
                    .map_err(|_| invalid("SSH stopped accepting control messages"))?;
            }
            _ => return Err(invalid("unexpected control message")),
        }
        Ok(())
    }
    fn receive(&mut self) -> io::Result<()> {
        self.drain(|endpoint, buffer| endpoint.socket.recv_from(buffer))
    }
    /// Handle every datagram that `next` yields for each endpoint.
    fn drain(
        &mut self,
        mut next: impl FnMut(&Endpoint, &mut [u8]) -> io::Result<(usize, SocketAddr)>,
    ) -> io::Result<()> {
        let mut buffer = [0; 2048];
        let mut reading = Reading::default();
        for endpoint in 0..self.endpoints.len() {
            loop {
                let socket = &self.endpoints[endpoint];
                // Any receive error, including an ICMP report, only means nothing to read.
                let receive = || next(socket, &mut buffer).ok();
                let Some(((size, address), read_us)) = self.intake.read(&mut reading, receive)
                else {
                    break;
                };
                let now = now_ms();
                let packet = &mut buffer[..size];
                let Ok(header) = self.sessions.open(packet, now) else {
                    continue;
                };
                let class = self.endpoints[endpoint].interface.class;
                let path = if class == Class::Lan { LAN } else { OVERLAY };
                if header.path_id != path || header.flags == ACK {
                    continue;
                }
                self.heard = now;
                let acked = self.peers[slot(path)].map_or(0, |p| p.acked);
                self.peers[slot(path)] = Some(Peer {
                    endpoint,
                    address,
                    heard: now,
                    echo_seq: header.seq,
                    echo_challenge: 0,
                    acked,
                });
                let body = &packet[HEADER..size - TAG];
                match header.flags {
                    AUDIO => {
                        let samples = || {
                            let mut samples = [0; jitter::FRAME];
                            for (sample, bytes) in samples.iter_mut().zip(body.as_chunks::<2>().0) {
                                *sample = i16::from_le_bytes(*bytes);
                            }
                            samples
                        };
                        self.intake.audio(
                            &reading,
                            header.route_gen,
                            header.timestamp_samples,
                            samples,
                            read_us,
                        );
                        // Replying to a packet at once keeps the wait out of its RTT.
                        if now - acked >= ACK_MS - 5 {
                            self.acknowledge(path, now)?;
                        }
                    }
                    SILENCE => self.shared.raise(header.route_gen, false),
                    _ => {
                        if let (Some(peer), Ok(challenge)) =
                            (&mut self.peers[slot(path)], body.try_into())
                        {
                            peer.echo_challenge = u64::from_be_bytes(challenge);
                        }
                        self.acknowledge(path, now)?;
                    }
                }
            }
        }
        self.intake.finish(reading);
        Ok(())
    }
    fn acknowledge(&mut self, path: u8, now: u64) -> io::Result<()> {
        let Some(peer) = &mut self.peers[slot(path)] else {
            return Ok(());
        };
        if now - peer.heard >= 1000 {
            // The Studio stopped using this path.
            self.peers[slot(path)] = None;
            return Ok(());
        }
        peer.acked = now;
        let s = &self.shared;
        let (rendered_gen, state_flags) = unpack(s.rendered.load(Ordering::Acquire));
        let get = |cell: &AtomicU64| wire32(cell.load(Ordering::Relaxed));
        let (received, lost) = self.intake.arrivals.totals();
        let callback = s.callback_us.load(Ordering::Acquire);
        let now_us = age_clock_us(&self.intake.clock);
        self.pause
            .record(s.pause_us.swap(0, Ordering::Relaxed), now_us);
        let payload = AckPayload {
            echo_seq: peer.echo_seq,
            echo_challenge: peer.echo_challenge,
            rendered_gen,
            state_flags,
            jitter_us: get(&s.jitter_us),
            rendered_samples: s.rendered_samples.load(Ordering::Relaxed),
            depth_samples: get(&s.depth),
            target_samples: get(&s.target),
            received,
            lost,
            late: get(&s.late),
            reordered: get(&s.reordered),
            underruns: get(&s.underruns),
            overflows: wire32(s.overflows.load(Ordering::Relaxed) + self.intake.dropped),
            concealed_samples: get(&s.concealed),
            caught_up_samples: get(&s.caught_up),
            discarded_samples: wire32(
                s.discarded.load(Ordering::Relaxed) + self.intake.dropped * BLOCK as u64,
            ),
            latency_samples: get(&s.latency),
            callback_age_us: wire32(now_us.saturating_sub(callback)),
            arrival_gap_us: wire32(self.intake.gap.get(now_us)),
            sink_pause_us: wire32(self.pause.get(now_us)),
        };
        let mut packet = [0; HEADER + ACK_SIZE + TAG];
        packet[HEADER..HEADER + ACK_SIZE].copy_from_slice(&payload.encode());
        let header = Header {
            flags: ACK,
            codec: CONTROL,
            path_id: path,
            session_id: 0,
            route_gen: rendered_gen,
            seq: 0,
            timestamp_samples: 0,
        };
        self.sessions
            .current()
            .seal(header, &mut packet, now)
            .map_err(|e| io::Error::other(format!("cannot seal acknowledgement: {e:?}")))?;
        let socket = &self.endpoints[peer.endpoint].socket;
        // A failed path shows up as silence at the Studio, which then switches.
        let _ = socket.send_to(&packet, peer.address);
        Ok(())
    }
}
fn slot(path: u8) -> usize {
    usize::from(path == OVERLAY)
}
fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Hold the per-user sink lock. A predecessor whose SSH just closed gets a moment to exit.
fn acquire(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    let until = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another omnimic sink is running",
                ));
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Send `ready`, and return a time before any audio can have arrived. The Studio sends none
/// until it has read this message, but may do so before writing it even returns, so a time
/// taken afterwards would make audio that waited through a pause here look fresh.
fn announce(clock: &impl Clock, output: &mut impl Write, ready: &Message) -> io::Result<Moment> {
    let before = Moment::now(clock);
    write_frame(output, ready)?;
    Ok(before)
}

/// Serve one Studio connection over `input` and `output`. Returns `Ok` when it closes.
pub fn serve<B: AudioBackend + 'static>(
    backend: B,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    options: Options,
) -> io::Result<()> {
    serve_with_driver(backend, None, input, output, options)
}

/// Serve one Studio connection with an optional explicit [`RingDriverBridge`] (for tests).
pub fn serve_with_driver<B: AudioBackend + 'static>(
    mut backend: B,
    explicit_bridge: Option<&dyn RingDriverBridge>,
    mut input: impl Read + Send + 'static,
    mut output: impl Write + Send + 'static,
    options: Options,
) -> io::Result<()> {
    let _lock = acquire(&options.lock_path)?;
    let Options {
        device,
        discover,
        mut overlay,
        ..
    } = options;
    // Fail before the handshake when the device is missing. The default output, which
    // would play the microphone aloud, is never a substitute.
    let target = resolve_sink_target(&backend, &device).map_err(io::Error::other)?;
    let mut endpoints = Vec::new();
    refresh(&mut endpoints, &discover, &overlay)?;
    write_frame(
        &mut output,
        &Message::Hello {
            version: VERSION,
            codecs: vec![PCM],
            candidates: candidates(&endpoints),
        },
    )?;
    let (incoming, inbox) = mpsc::channel();
    let (waker, wakeup): (Waker, Wakeup) = waker()?;
    // Not joined: it ends with the input, and may still be reading when we fail.
    thread::spawn(move || {
        while let Ok(message) = read_frame(&mut input) {
            if incoming.send(Order::from(message)).is_err() {
                break;
            }
            waker.wake();
        }
        drop(incoming);
        waker.wake();
    });
    let (session_id, secret, route_gen, studio, authorized) = match inbox.recv_timeout(CONFIG_WAIT)
    {
        Ok(Order::Message(Message::Config {
            session_id,
            secret_b64,
            codec: PCM,
            route_gen,
            // Audio may only start with a fence, after this sink reports ready.
            active: false,
            candidates,
            sink_overlay,
        })) => (session_id, secret_b64, route_gen, candidates, sink_overlay),
        Ok(_) => return Err(invalid("expected an inactive PCM Config")),
        Err(RecvTimeoutError::Disconnected) => return Ok(()),
        Err(RecvTimeoutError::Timeout) => {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no Config"));
        }
    };
    let session = Session::new(&secret, session_id, false, now_ms());
    drop(secret);
    overlay.extend(authorized);
    if authorized.is_some() && refresh(&mut endpoints, &discover, &overlay)? {
        write_frame(
            &mut output,
            &Message::CandidatesUpdate {
                candidates: candidates(&endpoints),
            },
        )?;
    }
    let near = |c: &CandidateAddr| match c.ip {
        IpAddr::V4(ip) if c.class == Class::Lan => endpoints
            .iter()
            .any(|e| e.interface.class == Class::Lan && e.interface.contains(ip)),
        _ => false,
    };
    let path = if studio.iter().any(near) {
        LAN
    } else {
        OVERLAY
    };

    let (packets, consumer) = RingBuffer::new(RING);
    let shared = Arc::new(Shared::default());
    shared.raise(route_gen, false);
    let initial_fence = shared.fence.load(Ordering::Acquire);
    let clock = MachClock::new();
    let source = Playout::new(path, consumer, Arc::clone(&shared), clock);
    let (io, playback) = PlaybackIo::new(Box::new(source));

    let sink_output: SinkOutput<B::Playback> = match target {
        ResolvedTarget::ShmDriver(device) => {
            backend
                .check_format(device.id, Direction::Input)
                .map_err(io::Error::other)?;
            let bridge = explicit_bridge
                .or_else(|| hal_bridge(&backend))
                .ok_or_else(|| {
                    io::Error::other("HAL driver bridge is unavailable for OmniMic_UID")
                })?;
            let writer = attach_ring_writer(bridge, device.id, route_gen, &clock)?;
            let session_id = writer.session_id();
            let feeder = ShmFeeder::start(writer, io, Arc::clone(&shared), initial_fence)?;
            SinkOutput::ShmDriver {
                device_id: device.id,
                device_uid: device.uid,
                session_id,
                feeder,
            }
        }
        ResolvedTarget::HalPlayback(device) => {
            let stream =
                open_sink(&mut backend, &device.uid, io).map_err(|(e, _)| io::Error::other(e))?;
            SinkOutput::HalPlayback {
                device_id: device.id,
                device_uid: device.uid,
                stream,
            }
        }
    };
    let device_id = sink_output.device_id();
    let device_uid = sink_output.device_uid().to_owned();
    let session_id = sink_output.session_id();
    let backend_kind = sink_output.kind();

    let result = (|| {
        let until = Instant::now() + RENDER_WAIT;
        while playback.callbacks() < 2 {
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "output device never asked for audio",
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
        let ready = Message::Ready {
            device_uid: device_uid.clone(),
            render_callbacks: playback.callbacks(),
        };
        let drained = announce(&clock, &mut output, &ready)?;
        // SSH can stall. Not joined, because it may still be writing when we stop.
        let (control, outgoing) = mpsc::channel::<Message>();
        thread::spawn(move || {
            for message in outgoing {
                if write_frame(&mut output, &message).is_err() {
                    break;
                }
            }
        });
        let now = now_ms();
        let (relocate, moved) = mpsc::channel();
        let receiving = Receiving {
            intake: Intake::new(clock, packets, drained),
            endpoints: endpoints.clone(),
            moved,
            sessions: Sessions::new(session),
            shared,
            playback: Arc::clone(&playback),
            ran_us: 0,
            pause: Longest::default(),
            peers: [None; 2],
            heard: now,
            control: control.clone(),
        };
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let stop = &stop;
            let receiver = scope.spawn(move || receiving.run(&inbox, &wakeup, stop));
            let mut health = Ok(());
            let mut watch = (playback.callbacks(), Instant::now());
            let bridge = explicit_bridge.or_else(|| hal_bridge(&backend));
            let mut refreshed = now;
            while !receiver.is_finished() {
                health = healthy(
                    &backend,
                    bridge,
                    backend_kind,
                    device_id,
                    &device_uid,
                    session_id,
                    &playback,
                    &mut watch,
                );
                if health.is_err() {
                    break;
                }
                if now_ms() - refreshed >= REFRESH_MS {
                    refreshed = now_ms();
                    match refresh(&mut endpoints, &discover, &overlay) {
                        Ok(true) => {
                            let candidates = candidates(&endpoints);
                            // Without its reader, the receiver has ended and says why.
                            let _ = relocate.send(endpoints.clone());
                            let _ = control.send(Message::CandidatesUpdate { candidates });
                        }
                        Ok(false) => {}
                        Err(e) => {
                            health = Err(e);
                            break;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            stop.store(true, Ordering::Relaxed);
            health.and(receiver.join().expect("receiver thread panicked"))
        })
    })();
    sink_output.close(&mut backend);
    result
}
/// Exit on any device trouble. The Studio reconnects, which starts over cleanly.
#[allow(clippy::too_many_arguments)]
fn healthy<B: AudioBackend>(
    backend: &B,
    bridge: Option<&dyn RingDriverBridge>,
    kind: SinkBackendKind,
    id: u32,
    uid: &str,
    session_id: Option<u64>,
    playback: &PlaybackShared,
    watch: &mut (u64, Instant),
) -> io::Result<()> {
    let callbacks = playback.callbacks();
    if callbacks != watch.0 {
        *watch = (callbacks, Instant::now());
    } else if watch.1.elapsed() >= STALL {
        return Err(io::Error::other("output callbacks stopped"));
    }
    let events = backend.take_events();
    if events & event::SERVICE_RESTARTED != 0 {
        return Err(io::Error::other("audio service restarted"));
    }
    if events & (event::DEVICES | event::DEVICE_ALIVE) != 0
        && backend.device_by_uid(uid).map_err(io::Error::other)? != Some(id)
    {
        return Err(io::Error::other("output device disappeared"));
    }
    if events & (event::NOMINAL_RATE | event::STREAM_CONFIG) != 0 {
        let direction = match kind {
            SinkBackendKind::ShmDriver => Direction::Input,
            SinkBackendKind::HalPlayback => Direction::Output,
        };
        backend
            .check_format(id, direction)
            .map_err(io::Error::other)?;
    }
    if kind == SinkBackendKind::ShmDriver {
        let bridge = bridge
            .ok_or_else(|| io::Error::other("HAL driver bridge is unavailable for OmniMic_UID"))?;
        let status = bridge
            .driver_status(id)
            .map_err(|e| io::Error::other(format!("OmniMic.driver status unreadable: {e}")))?;
        if status.poisoned {
            return Err(io::Error::other("OmniMic.driver is poisoned"));
        }
        if !status.attached {
            return Err(io::Error::other("OmniMic.driver detached"));
        }
        let expected = session_id
            .ok_or_else(|| io::Error::other("missing attached OmniMic.driver session ID"))?;
        if status.session_id != expected {
            return Err(io::Error::other(format!(
                "OmniMic.driver session mismatch (expected {expected}, got {})",
                status.session_id
            )));
        }
    }
    Ok(())
}

/// Describe the output that `omnimic sink` would use. It is `ok` if the sink could open it.
pub fn check_device<B: AudioBackend + 'static>(backend: &B, name: &str) -> Value {
    check_device_with(backend, hal_bridge(backend), name)
}

/// Like [`check_device`], with an optional explicit [`RingDriverBridge`] for tests.
pub fn check_device_with<B: AudioBackend>(
    backend: &B,
    bridge: Option<&dyn RingDriverBridge>,
    name: &str,
) -> Value {
    let target = match resolve_sink_target(backend, name) {
        Ok(target) => target,
        Err(e) => {
            return json!({
                "ok": false,
                "name": name,
                "backend": Value::Null,
                "output_channels": 0,
                "driver_clients": Value::Null,
                "error": e.to_string(),
            });
        }
    };
    let kind = target.kind();
    let device = target.device();
    let direction = match kind {
        SinkBackendKind::ShmDriver => Direction::Input,
        SinkBackendKind::HalPlayback => Direction::Output,
    };
    let mut error = backend
        .check_format(device.id, direction)
        .err()
        .map(|e| e.to_string());
    // Opening a HalPlayback sink corrects a wrong rate, but nothing else.
    let recoverable = kind == SinkBackendKind::HalPlayback
        && matches!(
            backend.check_format(device.id, direction),
            Err(BackendError::Rate(_))
        );
    let mut driver_clients = None;
    if kind == SinkBackendKind::ShmDriver
        && let Some(bridge) = bridge
    {
        match bridge.driver_status(device.id) {
            Ok(status) => {
                driver_clients = Some(status.client_count);
                if status.poisoned && error.is_none() {
                    error = Some("OmniMic.driver is poisoned".into());
                }
            }
            Err(e) => {
                if error.is_none() {
                    error = Some(format!("driver status unreadable: {e}"));
                }
            }
        }
    }
    json!({
        "ok": error.is_none() || recoverable,
        "backend": kind.as_str(),
        "name": device.name,
        "uid": device.uid,
        "output_channels": device.output_channels,
        "driver_clients": driver_clients,
        "sample_rate": device.sample_rate,
        "format_error": error,
        "recoverable": recoverable,
    })
}
/// The meaning of a [`check_device`] report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceHealth {
    Ready,
    /// The sink corrects this when it opens the device.
    WrongRate(String),
    Unusable(String),
}
impl DeviceHealth {
    pub fn of(report: &Value) -> Self {
        let text = |key: &str| report[key].as_str().map(String::from);
        match (report["ok"] == true, text("format_error")) {
            (true, None) => Self::Ready,
            (true, Some(error)) if report["recoverable"] == true => Self::WrongRate(error),
            (_, error) => Self::Unusable(
                error
                    .or(text("error"))
                    .unwrap_or_else(|| report.to_string()),
            ),
        }
    }
}

pub fn authorization_name(status: MicAuthorization) -> &'static str {
    match status {
        MicAuthorization::NotDetermined => "not_determined",
        MicAuthorization::Restricted => "restricted",
        MicAuthorization::Denied => "denied",
        MicAuthorization::Authorized => "authorized",
    }
}
/// Record the loopback device's input, as a meeting app would, and measure it.
/// When `name` is `"auto"`, records `OmniMic` if live (`OmniMic_UID`), else `BlackHole 2ch`.
pub fn probe_input<B: AudioBackend>(backend: B, name: &str, duration: Duration) -> Value {
    let authorization = authorization_name(backend.mic_authorization());
    let (selector, label) = if name == AUTO_DEVICE {
        if find_omnimic_driver(&backend).is_some() {
            (DeviceSelector::Uid(OMNIMIC_UID.into()), OMNIMIC_NAME)
        } else {
            (DeviceSelector::Uid(BLACKHOLE_2CH_UID.into()), DEVICE)
        }
    } else if name == OMNIMIC_UID {
        (DeviceSelector::Uid(OMNIMIC_UID.into()), OMNIMIC_NAME)
    } else {
        (DeviceSelector::Name(name.into()), name)
    };
    let (io, mut reader, shared) = capture_channel();
    let config = CaptureConfig {
        input: Some(selector),
        allow_virtual_input: true,
    };
    let clock = MachClock::new();
    let mut supervisor = Supervisor::new(backend, clock, config, io, shared);
    let (mut power, mut peak, mut samples) = (0_f64, 0_f32, 0_u64);
    let mut deadline = Instant::now() + duration + Duration::from_secs(5);
    let mut started = false;
    while Instant::now() < deadline && !matches!(supervisor.state(), State::Fault(_)) {
        if supervisor.tick() == State::Running && !started {
            started = true;
            deadline = Instant::now() + duration;
        }
        while let Some(frame) = reader.read(clock.now_ns()) {
            if frame.flags.contains(FrameFlags::SUBSTITUTED_SILENCE) {
                continue;
            }
            for x in frame.pcm.into_iter().filter(|x| x.is_finite()) {
                power += f64::from(x).powi(2);
                peak = peak.max(x.abs());
                samples += 1;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    supervisor.stop();
    let rms = if samples == 0 {
        0.
    } else {
        (power / samples as f64).sqrt()
    };
    json!({
        "ok": started && samples > 0 && supervisor.stats().faults == 0,
        "device": label,
        "authorization": authorization,
        "rms": rms,
        "peak": peak,
        "samples": samples,
        "error": supervisor.stats().last_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::backend::FakeClock,
        mic_pattern::{Blocks, Timing},
    };

    type Playout = super::Playout<FakeClock>;
    fn playout() -> (Producer<Packet>, Playout, Arc<Shared>) {
        let (producer, consumer) = RingBuffer::new(RING);
        let shared = Arc::new(Shared::default());
        let playout = Playout::new(LAN, consumer, Arc::clone(&shared), FakeClock::default());
        (producer, playout, shared)
    }
    fn packet(route_gen: u32, n: u64, value: i16) -> Packet {
        Packet {
            route_gen,
            timestamp: n * 480,
            arrival_us: n * 10_000,
            read_us: n * 10_000,
            samples: [value; 480],
        }
    }
    /// One callback of an awkward size, as real devices use, `after_us` the previous one.
    fn callback(playout: &mut Playout, after_us: u64) -> [f32; 512] {
        let mut out = [0.; 512];
        let now = playout.shared.callback_us.load(Ordering::Relaxed) + after_us;
        playout.pull_at(now, false, &mut out);
        out
    }
    /// Punctual callbacks.
    fn play(playout: &mut Playout, callbacks: usize) -> Vec<f32> {
        let punctual = |_| callback(playout, 512 * 1_000_000 / 48_000);
        (0..callbacks).flat_map(punctual).collect()
    }
    /// A playout in the middle of a loud block of generation 3.
    fn loud_playout() -> (Producer<Packet>, Playout, Arc<Shared>) {
        let (mut ring, mut playout, shared) = playout();
        shared.raise(3, true);
        for n in 0..6 {
            ring.push(packet(3, n, 8192)).ok().unwrap();
        }
        let heard = play(&mut playout, 3);
        assert!((heard.last().unwrap() - 0.25).abs() < 1e-3);
        assert!(playout.used < BLOCK && playout.buffer.depth_samples() > 0);
        (ring, playout, shared)
    }

    #[test]
    fn the_longest_pause_is_remembered_for_one_to_two_seconds() {
        let mut longest = Longest::default();
        longest.record(70, 5_000_000);
        longest.record(30, 5_500_000);
        assert_eq!(longest.get(5_999_999), 70);
        longest.record(40, 6_100_000);
        assert_eq!(longest.get(6_900_000), 70);
        assert_eq!(longest.get(7_100_000), 40);
        assert_eq!(longest.get(60_000_000), 0);
    }
    #[test]
    fn silence_between_routes_is_no_gap() {
        let (mut receiving, _ring, _) = receiving(&[Class::Lan]);
        let mut heard = |route_gen, n: u64, at_us| {
            let reading = Reading::default();
            receiving
                .intake
                .audio(&reading, route_gen, n * 480, || [0; 480], at_us);
            receiving.intake.gap.get(at_us)
        };
        assert_eq!(heard(1, 0, 10_000_000), 0);
        assert_eq!(heard(1, 1, 10_010_000), 10_000);
        assert_eq!(heard(2, 500, 10_800_000), 10_000);
        assert_eq!(heard(2, 501, 10_890_000), 90_000);
    }
    #[test]
    fn silence_is_confirmed_only_after_it_was_played() {
        let (mut ring, mut playout, shared) = playout();
        shared.raise(3, true);
        for n in 0..5 {
            ring.push(packet(3, n, 8192)).ok().unwrap();
        }
        let heard = play(&mut playout, 3);
        assert!(heard.iter().any(|x| (x - 0.25).abs() < 1e-3));
        assert_eq!(
            unpack(shared.rendered.load(Ordering::Relaxed)),
            (3, PLAYING)
        );
        assert!(shared.rendered_samples.load(Ordering::Relaxed) > 0);

        shared.raise(4, false);
        // Late audio of the old route, and audio that wrongly claims the silent one.
        ring.push(packet(3, 5, 8192)).ok().unwrap();
        ring.push(packet(4, 6, 8192)).ok().unwrap();
        let mut last_loud = None;
        for n in 0..10 {
            let loud = play(&mut playout, 1).iter().any(|x| x.abs() > 1e-3);
            let confirmed = unpack(shared.rendered.load(Ordering::Relaxed)) == (4, 0);
            assert!(!(loud && last_loud.is_some_and(|(_, c)| c)));
            if loud {
                last_loud = Some((n, confirmed));
            }
        }
        assert!(last_loud.is_none_or(|(n, _)| n < 2));
        assert_eq!(unpack(shared.rendered.load(Ordering::Relaxed)), (4, 0));
    }
    /// The device stops calling while the route moves away and may already play elsewhere.
    #[test]
    fn a_stalled_callback_never_plays_the_old_route() {
        let rendered = |shared: &Shared| unpack(shared.rendered.load(Ordering::Relaxed));
        // The fence arrived during the stall, with old audio still queued behind it.
        let (mut ring, mut playout, shared) = loud_playout();
        for n in 6..10 {
            ring.push(packet(3, n, 8192)).ok().unwrap();
        }
        shared.raise(4, false);
        assert_eq!(callback(&mut playout, 400_000), [0.; 512]);
        // Exactly the block that was played is confirmed.
        assert_eq!(rendered(&shared), (4, 0));
        assert!(play(&mut playout, 20).iter().all(|x| *x == 0.));

        // The fence and all later audio were lost.
        let (_ring, mut playout, shared) = loud_playout();
        assert_eq!(callback(&mut playout, 400_000), [0.; 512]);
        assert_eq!(rendered(&shared), (3, 0));
        assert!(play(&mut playout, 20).iter().all(|x| *x == 0.));

        // Audio that waited out the stall in the ring is as old as the stall.
        let (mut ring, mut playout, _) = loud_playout();
        for n in 6..14 {
            ring.push(packet(3, n, 8192)).ok().unwrap();
        }
        assert_eq!(callback(&mut playout, 400_000), [0.; 512]);
        assert!(play(&mut playout, 20).iter().all(|x| *x == 0.));

        // Audio of the next generation overtook its fence.
        let (mut ring, mut playout, _) = loud_playout();
        for n in 40..45 {
            ring.push(packet(5, n, -8192)).ok().unwrap();
        }
        let mut heard = callback(&mut playout, 400_000).to_vec();
        heard.extend(play(&mut playout, 3));
        let loudest = heard.iter().copied().fold(0., f32::max);
        assert!(loudest < 1e-3, "played the old route: {loudest}");
        assert!(heard.iter().any(|x| (x + 0.25).abs() < 1e-3));
    }
    /// The system sleeps in the middle of playback. Nobody has told this sink yet that the
    /// route moved away, or that its connection is gone.
    #[test]
    fn a_sleep_invalidates_queued_audio_before_any_fence() {
        let (mut ring, mut playout, shared) = loud_playout();
        let clock = playout.clock.clone();
        clock.advance_ns(shared.callback_us.load(Ordering::Relaxed) * 1000);
        let mut receive = |n: std::ops::Range<u64>, value| {
            for n in n {
                let mut packet = packet(3, n, value);
                packet.arrival_us = age_clock_us(&clock);
                packet.read_us = packet.arrival_us;
                ring.push(packet).ok().unwrap();
            }
        };
        let pull = |playout: &mut Playout| {
            clock.advance_ns(512 * 1_000_000_000 / 48_000);
            let mut out = [0.; 512];
            playout.pull_now(&mut out);
            out
        };
        receive(6..12, 8192);
        let heard = pull(&mut playout);
        assert!(heard.iter().all(|x| (x - 0.25).abs() < 1e-3));
        assert!(playout.buffer.depth_samples() > 0);
        // More of the same, which no callback has taken from the ring yet.
        receive(12..14, 8192);

        clock.sleep_ns(301_000_000);
        let silent = |out: [f32; 512]| out.iter().all(|x| *x == 0.);
        assert!(silent(pull(&mut playout)), "played audio from before");
        assert_eq!(playout.buffer.depth_samples(), 0);
        assert_eq!(unpack(shared.rendered.load(Ordering::Relaxed)), (3, 0));
        assert!((0..20).all(|_| silent(pull(&mut playout))));

        // The connection survived, and audio from after the sleep plays.
        receive(100..105, -8192);
        let heard: Vec<_> = (0..3).flat_map(|_| pull(&mut playout)).collect();
        assert!(heard.iter().all(|x| *x < 1e-3));
        assert!(heard.iter().any(|x| (x + 0.25).abs() < 1e-3));
    }
    /// Expiry follows the clock, not the number of samples that the device asked for.
    #[test]
    fn a_slow_callback_expires_media_on_time() {
        let (_ring, mut playout, _) = loud_playout();
        let heard = playout.heard_us;
        let now = playout.shared.callback_us.load(Ordering::Relaxed);
        // Two callbacks are never further apart than this, or nothing at all is left.
        for at in (now..heard + EXPIRY_US - 1)
            .step_by(HUNG_US as usize - 1)
            .skip(1)
        {
            playout.pull_at(at, false, &mut [0.; 512]);
        }
        playout.pull_at(heard + EXPIRY_US - 1, false, &mut [0.; 512]);
        assert_ne!(playout.buffer.state(), jitter::State::Silent);
        assert_eq!(callback(&mut playout, 1), [0.; 512]);
        assert_eq!(playout.buffer.state(), jitter::State::Silent);
        assert_eq!(playout.buffer.depth_samples(), 0);
    }
    /// A voice in frame `n`.
    fn voice(route_gen: u32, n: u64) -> Packet {
        let sample = |i| (((n * 480 + i as u64) as f64 * 0.03).sin() * 8000.) as i16;
        Packet {
            samples: std::array::from_fn(sample),
            ..packet(route_gen, n, 0)
        }
    }
    /// The Studio lets another Mac play once the lease is over, whether this one still holds
    /// audio or continues the end of it.
    #[test]
    fn nothing_sounds_after_the_lease_without_new_audio() {
        for frames in (3..60).chain([200]) {
            let (mut ring, mut playout, shared) = playout();
            shared.raise(3, true);
            for n in 0..frames {
                let mut packet = voice(3, n);
                (packet.arrival_us, packet.read_us) = (1, 1);
                ring.push(packet).ok().unwrap();
            }
            let mut heard = false;
            for now in (10_000..1_500_000).step_by(10_000) {
                let mut out = [0.; BLOCK];
                playout.pull_at(now, false, &mut out);
                let loud = out.iter().any(|x| *x != 0.);
                heard |= loud;
                // The last sample of this callback is heard 10 ms later.
                let lease_us = crate::transport::SILENCE_LEASE_MS * 1000;
                assert!(!loud || now + 10_000 < lease_us, "{frames} frames at {now}");
            }
            assert!(heard);
            assert!(frames < 200 || playout.buffer.depth_samples() > 0);
        }
    }
    /// Where up to two seconds of speech may wait.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Backlog {
        /// Between the receiver and the callback.
        Ring,
        /// In the jitter buffer, which has not played any of it yet.
        Buffer,
        /// There too, while a crossfade that leaves out a period is in progress.
        CatchingUp,
        /// There too, but the link stalled again and the sink is silent until more arrives.
        Held,
        /// Nothing is left, and the end of the voice is being continued.
        Concealed,
    }
    impl Backlog {
        const ALL: [Self; 5] = [
            Self::Ring,
            Self::Buffer,
            Self::CatchingUp,
            Self::Held,
            Self::Concealed,
        ];
        /// A playout of generation 3 in this state, with callbacks of one block, and the clock.
        fn playout(self) -> (Producer<Packet>, Playout, Arc<Shared>) {
            let (mut ring, mut playout, shared) = playout();
            let clock = playout.clock.clone();
            clock.advance_ns(1_000_000_000);
            let mut receive = |n: std::ops::Range<u64>| {
                for n in n {
                    let mut packet = voice(3, n);
                    packet.arrival_us = age_clock_us(&clock);
                    packet.read_us = packet.arrival_us;
                    ring.push(packet).ok().unwrap();
                }
            };
            shared.raise(3, true);
            for n in 0..10 {
                receive(n..n + 1);
                pull(&mut playout);
            }
            if self == Self::Concealed {
                while playout.buffer.state() == jitter::State::Playing {
                    pull(&mut playout);
                }
                assert!(pull(&mut playout).iter().any(|x| *x != 0.));
                return (ring, playout, shared);
            }
            receive(10..210);
            if self == Self::Ring {
                assert_eq!(playout.packets.slots(), 200);
                return (ring, playout, shared);
            }
            pull(&mut playout);
            assert!(playout.buffer.depth_samples() > 195 * 480);
            let before = playout.buffer.caught_up_samples;
            match self {
                Self::CatchingUp => {
                    while playout.buffer.caught_up_samples == before {
                        pull(&mut playout);
                    }
                }
                Self::Held => {
                    while playout.buffer.state() == jitter::State::Playing {
                        pull(&mut playout);
                    }
                }
                _ => {}
            }
            assert!(playout.buffer.depth_samples() > 100 * 480);
            (ring, playout, shared)
        }
    }
    /// A callback 10 ms after the previous one.
    fn pull(playout: &mut Playout) -> [f32; BLOCK] {
        playout.clock.advance_ns(10_000_000);
        let mut out = [0.; BLOCK];
        playout.pull_now(&mut out);
        out
    }
    /// The next callbacks play none of the old audio: at most the last level falls to zero.
    #[track_caller]
    fn assert_discarded(playout: &mut Playout, case: &str) {
        let mut level = playout.emitted.abs();
        let first = pull(playout);
        for y in &first[..RELEASE] {
            assert!(y.abs() <= level, "{case}: played old audio");
            level = y.abs();
        }
        assert_eq!(first[RELEASE..], [0.; BLOCK - RELEASE], "{case}");
        assert_eq!(playout.buffer.depth_samples(), 0, "{case}");
        assert_eq!(playout.packets.slots(), 0, "{case}");
        for _ in 0..250 {
            assert_eq!(pull(playout), [0.; BLOCK], "{case}");
        }
    }
    /// A mute and a route that moves away are a silent generation. So is what ends a route
    /// whose own fence was lost.
    #[test]
    fn a_fence_discards_every_backlog_at_once() {
        for backlog in Backlog::ALL {
            for (generation, late) in [(3, 3), (4, 3), (9, 4)] {
                let case = format!("{backlog:?}, silent generation {generation}");
                let (mut ring, mut playout, shared) = backlog.playout();
                shared.raise(generation, false);
                // The link still delivers what was on its way.
                let mut packet = voice(late, 211);
                packet.arrival_us = age_clock_us(&playout.clock);
                ring.push(packet).ok().unwrap();
                let discarded = playout.buffer.discarded_samples;
                assert_discarded(&mut playout, &case);
                let rendered = shared.rendered.load(Ordering::Relaxed);
                assert_eq!(unpack(rendered), (generation, 0), "{case}");
                // This is no loss.
                assert_eq!(playout.buffer.discarded_samples, discarded, "{case}");
            }
        }
    }
    /// The same for a sleep, after which nobody can tell whether the route is still open.
    #[test]
    fn a_sleep_discards_every_backlog_at_once() {
        for backlog in Backlog::ALL {
            let (_ring, mut playout, _) = backlog.playout();
            playout.clock.sleep_ns(SHORT_NS);
            // Not even the last level is repeated.
            playout.emitted = 0.;
            assert_discarded(&mut playout, &format!("{backlog:?}"));
            assert_eq!(playout.expired_samples, 0);
        }
    }
    /// What the sink holds when the link stalls again is a loss only once it is too old.
    #[test]
    fn a_backlog_that_expires_is_counted() {
        let (_ring, mut playout, shared) = Backlog::Held.playout();
        let depth = playout.buffer.depth_samples();
        let until = playout.heard_us + EXPIRY_US;
        while age_clock_us(&playout.clock) + 10_000 < until {
            assert_eq!(playout.expired_samples, 0);
            pull(&mut playout);
        }
        assert_eq!(shared.latency.load(Ordering::Relaxed), depth);
        assert_discarded(&mut playout, "too old");
        assert_eq!(playout.expired_samples, depth);
        // Two frames were too many when the backlog arrived.
        let all = playout.buffer.overflows * BLOCK as u64 + depth;
        assert_eq!(shared.discarded.load(Ordering::Relaxed), all);
        assert_eq!(shared.latency.load(Ordering::Relaxed), 0);
    }
    /// A new route plays only its own audio, whether or not its fence arrives.
    #[test]
    fn a_new_generation_plays_nothing_of_a_backlog() {
        for backlog in Backlog::ALL {
            for fenced in [true, false] {
                let case = format!("{backlog:?}, fenced {fenced}");
                let (mut ring, mut playout, shared) = backlog.playout();
                if fenced {
                    shared.raise(5, true);
                }
                let level = playout.emitted.abs();
                let mut heard = vec![];
                for n in 300..320 {
                    let mut packet = packet(5, n, -8192);
                    packet.arrival_us = age_clock_us(&playout.clock);
                    packet.read_us = packet.arrival_us;
                    ring.push(packet).ok().unwrap();
                    heard.extend(pull(&mut playout));
                }
                assert!(heard[..RELEASE].iter().all(|x| x.abs() <= level), "{case}");
                // The fade from silence to the new level, and that level.
                let new = heard[RELEASE..].windows(2);
                assert!(new.clone().all(|w| w[1] <= w[0] + 1e-3), "{case}");
                assert!((heard.last().unwrap() + 0.25).abs() < 1e-3, "{case}");
            }
        }
    }
    /// Two frames of a new route are played, and then it stalls. What continues them is made
    /// from up to three frames, and may contain none of the old route.
    #[test]
    fn a_new_generation_is_never_continued_with_a_backlog() {
        for backlog in Backlog::ALL {
            let (mut ring, mut playout, shared) = backlog.playout();
            shared.raise(5, true);
            // Noise resembles nothing, so as much as possible is repeated. It is much quieter
            // than the old route.
            let mut random = 1_u32;
            for n in 210..212 {
                let mut packet = voice(5, n);
                for x in &mut packet.samples {
                    random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    *x = (random >> 16) as i16 / 64;
                }
                packet.arrival_us = age_clock_us(&playout.clock);
                packet.read_us = packet.arrival_us;
                ring.push(packet).ok().unwrap();
            }
            let heard: Vec<_> = (0..40).flat_map(|_| pull(&mut playout)).collect();
            assert!(playout.buffer.concealed_samples > 0);
            let most = heard[RELEASE..].iter().fold(0_f32, |a, x| a.max(x.abs()));
            assert!((0.01..0.02).contains(&most), "{backlog:?}: {most}");
        }
    }
    /// A reconnect starts another sink with another key. What still arrives for the old one
    /// means nothing to it.
    #[test]
    fn a_new_connection_plays_nothing_of_a_backlog() {
        let mut old = Rig::playing();
        let secret = crate::proto::crypto::Secret::new([6; 32]);
        let mut new = Rig::new();
        new.receiving.sessions = Sessions::new(Session::new(&secret, 10, false, now_ms()));
        new.receiving.shared.raise(1, true);
        std::mem::swap(&mut new.studio, &mut old.studio);
        new.clock.advance_ns(10_000_000);
        new.drain(10..210, 8192);
        assert_eq!(new.playout.packets.slots(), 0);
        for _ in 0..250 {
            new.clock.advance_ns(10_000_000);
            assert!(new.silent(), "played old audio");
        }
        new.studio = Session::new(&secret, 10, true, now_ms());
        new.assert_only_new_audio_plays();
    }
    /// A punctual fence releases the last level without a click and plays nothing newer.
    #[test]
    fn a_fence_drops_the_block_in_progress() {
        let (_ring, mut playout, shared) = loud_playout();
        // The pending rest of the block would be recognizable.
        playout.block.fill(-0.9);
        let mut previous = playout.emitted;
        shared.raise(4, false);
        let out = callback(&mut playout, 10_667);
        for y in &out[..RELEASE] {
            assert!((0.0..=previous).contains(y) && previous - y < 0.01);
            previous = *y;
        }
        assert_eq!(out[RELEASE..], [0.; 512 - RELEASE]);
        assert!(play(&mut playout, 5).iter().all(|x| *x == 0.));
    }
    #[test]
    fn starved_media_expires_and_can_resume() {
        let (mut ring, mut playout, shared) = playout();
        shared.raise(2, true);
        for n in 0..5 {
            ring.push(packet(2, n, 8192)).ok().unwrap();
        }
        // A callback takes 10.7 ms, and audio expires after two seconds.
        play(&mut playout, 200);
        assert_eq!(playout.buffer.state(), jitter::State::Silent);
        assert_eq!(playout.buffer.depth_samples(), 0);
        let underruns = playout.buffer.underruns;
        play(&mut playout, 30);
        assert_eq!(playout.buffer.underruns, underruns);
        for n in 245..250 {
            ring.push(packet(2, n, 8192)).ok().unwrap();
        }
        let heard = play(&mut playout, 4);
        assert!(heard.iter().any(|x| (x - 0.25).abs() < 1e-3));
    }
    /// Media stops for a second and then arrives at once, twice. Each time playback goes on
    /// after one gap with everything that is late, and is soon as punctual as before.
    #[test]
    fn a_long_stall_costs_one_gap() {
        let (mut ring, mut playout, shared) = playout();
        shared.raise(2, true);
        let callback_us = 512 * 1_000_000 / 48_000;
        let (mut next, mut heard) = (1, vec![]);
        for tick in 1..1500 {
            let now = tick * callback_us;
            let within = |length: u64| {
                [3_000_000, 9_000_000]
                    .iter()
                    .any(|from| (*from..from + length).contains(&now))
            };
            let stalled = within(1_000_000);
            while !stalled && next * 10_000 <= now {
                let mut p = packet(2, next, 8192);
                // The burst was read when the link came back.
                if now - p.read_us > 100_000 {
                    p.arrival_us = now;
                    p.read_us = now;
                }
                ring.push(p).ok().unwrap();
                next += 1;
            }
            let out = callback(&mut playout, callback_us);
            heard.push(out.iter().any(|x| *x != 0.));
            let punctual = playout.buffer.latency_samples() <= 7 * 480;
            assert!(punctual || within(5_800_000), "{now}");
        }
        assert_eq!(playout.buffer.underruns, 2);
        assert_eq!(playout.buffer.discarded_samples, 0);
        // Silent until the first start, and then for the two stalls alone.
        let silences = heard.windows(2).filter(|w| w[0] && !w[1]).count();
        assert_eq!(silences, 2);
        let silent = heard.iter().filter(|x| !**x).count() as u64 * callback_us;
        assert!((1_900_000..2_400_000).contains(&silent), "{silent}");
    }
    /// A new route starts from the target, so jitter does not empty the buffer afterwards.
    #[test]
    fn a_new_route_starts_without_gaps_despite_jitter() {
        let callback_us = 512 * 1_000_000 / 48_000;
        for phase in (0..10_000).step_by(700) {
            for jitter in [0, 3_000, 6_000] {
                let (mut ring, mut playout, shared) = playout();
                let mut random = 0x9e37_79b9_7f4a_7c15_u64 ^ phase;
                let (mut next, mut arrival) = (1, 10_000);
                let mut now = phase + 1;
                for route_gen in [2, 4, 6] {
                    shared.raise(route_gen, true);
                    let (from, end) = (now, now + 30_000_000);
                    let mut onset = None;
                    while now < end {
                        while arrival <= now {
                            let mut p = packet(route_gen, next, 8192);
                            (p.arrival_us, p.read_us) = (arrival, arrival);
                            ring.push(p).ok().unwrap();
                            random ^= random << 13;
                            random ^= random >> 7;
                            random ^= random << 17;
                            next += 1;
                            arrival = next * 10_000 + random % (jitter + 1);
                        }
                        let mut out = [0.; 512];
                        playout.pull_at(now, false, &mut out);
                        now += callback_us;
                        if out.iter().any(|x| *x > 0.2) {
                            onset.get_or_insert(now - from);
                        }
                    }
                    let case = format!("phase {phase}, jitter {jitter}, route {route_gen}");
                    assert_eq!(playout.buffer.underruns, 0, "{case}");
                    assert!(onset.unwrap() <= 70_000, "{case}: {onset:?}");
                    shared.raise(route_gen + 1, false);
                    let mut out = [0.; 512];
                    playout.pull_at(now, false, &mut out);
                    now += callback_us;
                }
            }
        }
    }
    /// The microphone's own pattern on a link that adds nothing: blocks leave the Studio as
    /// [`Blocks`] says, and a route ends at any moment between two of them. `fence_us` is how
    /// long after that the sink hears of it. Returns underruns and concealed samples.
    fn routes(
        timing: Timing,
        callback: usize,
        route_us: u64,
        routes: u32,
        fence_us: u64,
    ) -> (u64, u64) {
        let callback_us = |n: u64| n * callback as u64 * 1000 / 48;
        let (mut ring, mut playout, shared) = playout();
        let mut blocks = Blocks::new(timing);
        let (mut callbacks, mut n) = (0, 0);
        let mut out = vec![0.; callback];
        for route in 1..=routes {
            let route_gen = 2 * route;
            shared.raise(route_gen, true);
            // Ends at another moment between two callbacks every time.
            let from = callback_us(callbacks);
            let end = from + route_us + 1_379 * u64::from(route);
            blocks.reroute(from);
            let mut arrival = blocks.next().unwrap();
            let mut heard = false;
            while callback_us(callbacks) < end + fence_us {
                let now = callback_us(callbacks);
                while arrival <= now.min(end) {
                    n += 1;
                    let mut p = packet(route_gen, n, 8192);
                    (p.arrival_us, p.read_us) = (arrival, arrival);
                    ring.push(p).ok().unwrap();
                    arrival = blocks.next().unwrap();
                }
                playout.pull_at(now, false, &mut out);
                callbacks += 1;
                heard |= out.iter().any(|x| *x > 0.2);
            }
            assert!(heard);
            shared.raise(route_gen + 1, false);
            for _ in 0..5 {
                playout.pull_at(callback_us(callbacks), false, &mut out);
                callbacks += 1;
            }
        }
        (playout.buffer.underruns, playout.buffer.concealed_samples)
    }
    /// Runs [`routes`] for all phases between the microphone, the DSP thread and the device.
    fn all_routes(route_us: u64, count: u32, fence_us: u64) -> (u64, u64) {
        let mut sum = (0, 0);
        for poll in (0..1000).step_by(210) {
            for (jitter, inference) in [(0, 0), (4_000, 0), (4_000, 8_000)] {
                for callback in [240, 512] {
                    let timing = Timing {
                        poll,
                        jitter,
                        inference,
                        slow_ppm: 0,
                    };
                    let (underruns, concealed) =
                        routes(timing, callback, route_us, count, fence_us);
                    sum = (sum.0 + underruns, sum.1 + concealed);
                }
            }
        }
        sum
    }
    #[test]
    fn the_pattern_of_the_microphone_causes_no_gaps() {
        assert_eq!(all_routes(30_000_000, 2, 9_000), (0, 0));
    }
    /// The Studio sends the fence within 5 ms, and the link may delay it like any packet.
    #[test]
    fn neither_start_nor_end_of_a_route_is_a_gap() {
        for fence_us in [0, 9_000, 20_000, 40_000] {
            assert_eq!(all_routes(250_000, 25, fence_us), (0, 0), "{fence_us}");
        }
        // This long, audio was missing.
        assert!(all_routes(250_000, 5, 120_000).0 > 0);
    }
    #[test]
    fn fences_only_advance() {
        let shared = Shared::default();
        shared.raise(5, true);
        shared.raise(4, false);
        assert_eq!(unpack(shared.fence.load(Ordering::Relaxed)), (5, 1));
        shared.raise(5, false);
        shared.raise(5, true);
        assert_eq!(unpack(shared.fence.load(Ordering::Relaxed)), (5, 0));
    }
    #[test]
    fn duplicates_and_holes_are_counted_once() {
        let mut arrivals = Arrivals::default();
        let mut accept = |generation, n: u64| arrivals.accept(generation, n * 480 + 7);
        assert!(accept(1, 10) && accept(1, 11));
        assert!(!accept(1, 11) && !accept(1, 10));
        assert!(accept(1, 14) && accept(1, 13));
        assert!(!accept(1, 13));
        assert!(accept(2, 20));
        assert!(!accept(1, 15));
        assert!(accept(2, 200) && !accept(2, 20));
        // Generation 1 lost frame 12; generation 2 lost 179 frames.
        assert_eq!(arrivals.totals(), (6, 1 + 179));
        // A burst after a stall may arrive in any order, and frames stay unique in it.
        let mut accept = |n: u64| arrivals.accept(3, n * 480);
        assert!(accept(1000) && accept(1255));
        assert!((1001..1255).rev().all(&mut accept));
        assert!(!(1000..=1255).any(&mut accept));
        assert!(accept(1256) && !accept(1000));
        assert!(accept(9000) && accept(8745) && !accept(8744));
    }
    const SLEEP_NS: u64 = 300_000_000;
    /// A pause without a sleep, after which nobody can tell how old waiting audio is.
    const PAUSE_NS: u64 = EXPIRY_US * 1000;
    /// A receiver with a loopback socket for each of `classes`, and the Studio's end.
    fn receiving(classes: &[Class]) -> (Receiving<FakeClock>, Consumer<Packet>, Session) {
        // SAFETY: the name is NUL-terminated.
        let index = unsafe { libc::if_nametoindex(c"lo0".as_ptr()) };
        let bind = |class: &Class| {
            Endpoint::bind(crate::net::Interface {
                index,
                ip: Ipv4Addr::LOCALHOST,
                prefix_len: 8,
                class: *class,
            })
            .unwrap()
        };
        let secret = crate::proto::crypto::Secret::new([5; 32]);
        let (packets, ring) = RingBuffer::new(RING);
        let clock = FakeClock::default();
        let receiving = Receiving {
            intake: Intake::new(clock.clone(), packets, Moment::now(&clock)),
            endpoints: classes.iter().map(bind).map(Arc::new).collect(),
            moved: mpsc::channel().1,
            sessions: Sessions::new(Session::new(&secret, 9, false, now_ms())),
            shared: Arc::new(Shared::default()),
            playback: Arc::default(),
            ran_us: 0,
            pause: Longest::default(),
            peers: [None; 2],
            heard: now_ms(),
            control: mpsc::channel().0,
        };
        (receiving, ring, Session::new(&secret, 9, true, now_ms()))
    }
    fn datagram(studio: &mut Session, path_id: u8, n: u64, value: i16) -> [u8; AUDIO_SIZE] {
        sound(studio, path_id, n, &[value; 480])
    }
    fn sound(studio: &mut Session, path_id: u8, n: u64, pcm: &[i16; 480]) -> [u8; AUDIO_SIZE] {
        let mut packet = [0; AUDIO_SIZE];
        let body = packet[HEADER..AUDIO_SIZE - TAG].as_chunks_mut::<2>().0;
        for (bytes, x) in body.iter_mut().zip(pcm) {
            *bytes = x.to_le_bytes();
        }
        let header = Header {
            flags: AUDIO,
            codec: PCM,
            path_id,
            session_id: 0,
            route_gen: 1,
            seq: 0,
            timestamp_samples: n * 480,
        };
        studio.seal(header, &mut packet, now_ms()).unwrap();
        packet
    }
    /// Datagrams that waited in the socket while this thread was stuck are not fresh.
    #[test]
    fn a_stalled_receiver_discards_what_piled_up() {
        let (mut receiving, mut ring, mut studio) = receiving(&[Class::Lan]);
        let address = (Ipv4Addr::LOCALHOST, receiving.endpoints[0].candidate().port);
        let (_waker, wakeup) = waker().unwrap();
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut send = |receiving: &Receiving<_>, n| {
            let packet = datagram(&mut studio, LAN, n, 0);
            socket.send_to(&packet, address).unwrap();
            wait(&receiving.endpoints, &wakeup, Duration::from_secs(1)).unwrap();
        };
        send(&receiving, 0);
        receiving.receive().unwrap();
        assert_eq!(ring.pop().unwrap().timestamp, 0);

        // It makes no difference whether this thread or the whole system stood still.
        let stalls: [fn(&FakeClock); 2] = [|c| c.advance_ns(PAUSE_NS), |c| c.sleep_ns(SLEEP_NS)];
        for (stall, n) in stalls.iter().zip([1, 3]) {
            let dropped = receiving.intake.dropped;
            send(&receiving, n);
            stall(&receiving.intake.clock);
            receiving.receive().unwrap();
            assert!(ring.pop().is_err());
            assert_eq!(receiving.intake.dropped, dropped + 1);
            send(&receiving, n + 1);
            receiving.receive().unwrap();
            assert_eq!(ring.pop().unwrap().timestamp, (n + 1) * 480);
        }
    }
    /// The system sleeps while the sockets are being read. What was still unread then is as
    /// old as the sleep, whichever socket it is in.
    #[test]
    fn a_sleep_while_draining_makes_nothing_fresh() {
        let (mut receiving, mut ring, mut studio) = receiving(&[Class::Lan, Class::Overlay]);
        let clock = receiving.intake.clock.clone();
        let studio_socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let studio_address = studio_socket.local_addr().unwrap();
        // Reads `queued` in order. `None` is a socket that has been read empty, and each
        // datagram says whether the system sleeps just before it is read.
        let mut drain = |receiving: &mut Receiving<_>, queued: &[Option<(u8, u64, bool)>]| {
            let mut queued = queued.iter();
            receiving
                .drain(|_, buffer| {
                    let Some((path, n, sleep)) = *queued.next().expect("read too often") else {
                        return Err(io::ErrorKind::WouldBlock.into());
                    };
                    if sleep {
                        clock.sleep_ns(SLEEP_NS);
                    }
                    let packet = datagram(&mut studio, path, n, 0);
                    buffer[..packet.len()].copy_from_slice(&packet);
                    Ok((packet.len(), studio_address))
                })
                .unwrap();
            assert!(queued.next().is_none(), "stopped reading early");
        };
        let mut timestamps = || {
            let next = || ring.pop().ok().map(|p| p.timestamp / 480);
            std::iter::from_fn(next).collect::<Vec<_>>()
        };
        let (lan, slept) = (|n| Some((LAN, n, false)), |path, n| Some((path, n, true)));

        drain(
            &mut receiving,
            &[lan(0), lan(1), slept(LAN, 2), lan(3), None, None],
        );
        assert_eq!(timestamps(), [0, 1]);
        assert_eq!(receiving.intake.dropped, 2);
        // The sockets were read empty after the sleep, so this is new.
        drain(&mut receiving, &[lan(4), None, None]);
        assert_eq!(timestamps(), [4]);

        // The first socket was read before the sleep, and may have filled up until then.
        drain(&mut receiving, &[lan(5), None, slept(OVERLAY, 6), None]);
        assert_eq!(timestamps(), [5]);
        drain(&mut receiving, &[lan(7), None, None]);
        assert_eq!(timestamps(), [0; 0]);
        assert_eq!(receiving.intake.dropped, 4);
        drain(&mut receiving, &[lan(8), None, None]);
        assert_eq!(timestamps(), [8]);
    }
    /// Both halves of a sink on one clock, driven step by step without sockets or threads.
    struct Rig {
        clock: FakeClock,
        receiving: Receiving<FakeClock>,
        playout: Playout,
        studio: Session,
    }
    impl Rig {
        fn new() -> Self {
            let (receiving, ring, studio) = receiving(&[Class::Lan]);
            let clock = receiving.intake.clock.clone();
            let playout = Playout::new(LAN, ring, Arc::clone(&receiving.shared), clock.clone());
            Self {
                clock,
                receiving,
                playout,
                studio,
            }
        }
        /// Read the socket empty while `frames` are waiting in it.
        fn drain(&mut self, mut frames: std::ops::Range<u64>, value: i16) {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
            let studio = &mut self.studio;
            self.receiving
                .drain(|_, buffer| {
                    let n = frames.next().ok_or(io::ErrorKind::WouldBlock)?;
                    let packet = datagram(studio, LAN, n, value);
                    buffer[..packet.len()].copy_from_slice(&packet);
                    Ok((packet.len(), address))
                })
                .unwrap();
        }
        fn pull(&mut self) -> [f32; BLOCK] {
            let mut out = [0.; BLOCK];
            self.playout.pull_now(&mut out);
            out
        }
        fn silent(&mut self) -> bool {
            self.pull().iter().all(|x| *x == 0.)
        }
        /// Healthy playback of frames 0 to 9, one every 10 ms.
        fn playing() -> Self {
            let mut rig = Self::new();
            for n in 0..10 {
                rig.clock.advance_ns(10_000_000);
                rig.drain(n..n + 1, 8192);
                rig.pull();
            }
            assert!(rig.pull().iter().all(|x| (x - 0.25).abs() < 1e-3));
            assert!(rig.playout.buffer.depth_samples() > 0);
            rig
        }
        /// Nothing old is left anywhere, and audio that arrives from now on plays.
        fn assert_only_new_audio_plays(&mut self) {
            for _ in 0..20 {
                self.clock.advance_ns(10_000_000);
                self.drain(0..0, 0);
                assert!(self.silent(), "played old audio");
            }
            let mut heard = vec![];
            for n in 100..110 {
                self.clock.advance_ns(10_000_000);
                self.drain(n..n + 1, -8192);
                heard.extend(self.pull());
            }
            assert!(heard.iter().all(|x| *x < 1e-3), "played old audio");
            assert!(heard.iter().any(|x| (x + 0.25).abs() < 1e-3));
        }
    }
    /// What the link delivers to a `Rig`.
    #[derive(Clone, Copy)]
    enum Sent {
        /// Frame `n` of a voice, in generation 1.
        Voice(u64),
        /// This generation is over.
        Silence(u32),
    }
    impl Rig {
        /// Read the socket empty while `sent` waits in it, and call `between` before each one.
        fn read(
            &mut self,
            sent: impl IntoIterator<Item = Sent>,
            mut between: impl FnMut(&mut Playout),
        ) {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
            let (studio, playout) = (&mut self.studio, &mut self.playout);
            let mut sent = sent.into_iter();
            self.receiving
                .drain(|_, buffer| {
                    between(playout);
                    let sent = sent.next().ok_or(io::ErrorKind::WouldBlock)?;
                    let packet = match sent {
                        Sent::Voice(n) => sound(studio, LAN, n, &voice(1, n).samples).to_vec(),
                        Sent::Silence(route_gen) => {
                            let mut packet = vec![0; HEADER + TAG];
                            let header = Header {
                                flags: SILENCE,
                                codec: CONTROL,
                                path_id: LAN,
                                session_id: 0,
                                route_gen,
                                seq: 0,
                                timestamp_samples: 0,
                            };
                            studio.seal(header, &mut packet, now_ms()).unwrap();
                            packet
                        }
                    };
                    buffer[..packet.len()].copy_from_slice(&packet);
                    Ok((packet.len(), address))
                })
                .unwrap();
        }
        /// The next 10 ms, in which `sent` arrives.
        fn tick(&mut self, sent: impl IntoIterator<Item = Sent>) -> [f32; BLOCK] {
            self.clock.advance_ns(10_000_000);
            self.read(sent, |_| ());
            self.pull()
        }
        /// Frames 0 to 9 of a voice are played, one every 10 ms, and nothing arrives for
        /// `silent` ticks after that.
        fn stalled(silent: u64) -> Self {
            let mut rig = Self::new();
            for n in 0..10 {
                rig.tick([Sent::Voice(n)]);
            }
            for _ in 0..silent {
                rig.tick([]);
            }
            rig
        }
        #[track_caller]
        fn assert_silent_for_good(&mut self, case: &str) {
            for _ in 0..250 {
                assert!(self.tick([]).iter().all(|x| *x == 0.), "{case}");
            }
        }
    }
    /// The route was muted or moved during a stall. Then everything arrives together: first the
    /// old audio, and the fence behind it. Callbacks that run while the receiver still reads
    /// must not play any of it.
    #[test]
    fn a_fence_behind_a_burst_silences_all_of_it() {
        // The sink was quiet after the second stall, but not yet after the first.
        for stall in [30, 150] {
            for generation in [1, 2] {
                let case = format!("{stall} frames, silent generation {generation}");
                let mut rig = Rig::stalled(stall);
                let old = (10..10 + stall).map(Sent::Voice);
                let burst = old.chain([Sent::Silence(generation)]);
                rig.clock.advance_ns(10_000_000);
                rig.read(burst, |playout| {
                    let mut out = [0.; BLOCK];
                    playout.pull_now(&mut out);
                    assert_eq!(out, [0.; BLOCK], "{case}");
                });
                assert_eq!(rig.pull(), [0.; BLOCK], "{case}");
                assert_eq!(rig.playout.buffer.depth_samples(), 0, "{case}");
                rig.assert_silent_for_good(&case);
            }
        }
        // Without the fence it is heard.
        let mut rig = Rig::stalled(30);
        assert!(rig.tick((10..41).map(Sent::Voice)).iter().any(|x| *x != 0.));
    }
    /// The callback had already looked for a fence when the receiver raised one and passed on
    /// what it had read before it.
    #[test]
    fn a_fence_during_a_callback_silences_the_burst_before_it() {
        let mut rig = Rig::stalled(30);
        rig.playout.heed_fence();
        rig.read((10..41).map(Sent::Voice).chain([Sent::Silence(1)]), |_| ());
        assert_eq!(rig.playout.packets.slots(), 31);
        let now = age_clock_us(&rig.clock);
        rig.playout.take(now, EXPIRY_US);
        assert_eq!(rig.playout.packets.slots(), 0);
        assert_eq!(rig.playout.buffer.depth_samples(), 0);
        rig.assert_silent_for_good("");
    }
    /// The sink got two seconds of speech at once, and was then cut off for 600 ms: frames 210
    /// to 269 are still on their way. Returns it with the backlog that it holds.
    fn cut_off_with_a_backlog() -> Rig {
        let mut rig = Rig::stalled(199);
        rig.tick((10..210).map(Sent::Voice));
        assert!(rig.playout.buffer.depth_samples() > 195 * 480);
        for tick in 1..=60 {
            let heard = rig.tick([]);
            let lease_over = tick * 10 >= crate::transport::SILENCE_LEASE_MS;
            assert!(!lease_over || heard.iter().all(|x| *x == 0.), "{tick}");
        }
        assert!(rig.playout.buffer.depth_samples() > 130 * 480);
        rig
    }
    /// Then the Studio gave the route to another Mac, without waiting for this one to confirm
    /// silence. When its link returns, it delivers the old audio first, however slowly.
    #[test]
    fn a_sink_that_was_cut_off_stays_silent_when_the_route_moved() {
        // Frames in each tick, and whether the fence follows.
        for (pace, fenced) in [(60, true), (6, true), (1, true), (6, false)] {
            let case = format!("{pace} frames at once, fenced {fenced}");
            let mut rig = cut_off_with_a_backlog();
            // The last audio was sent just before the route moved.
            let mut old = (210..220).map(Sent::Voice).collect::<Vec<_>>().into_iter();
            while old.len() > 0 {
                let heard = rig.tick(old.by_ref().take(pace));
                assert_eq!(heard, [0.; BLOCK], "{case}");
            }
            assert!(rig.playout.buffer.depth_samples() > 130 * 480);
            if fenced {
                rig.tick([Sent::Silence(2)]);
                assert_eq!(rig.playout.buffer.depth_samples(), 0, "{case}");
            }
            rig.assert_silent_for_good(&case);
            assert_eq!(rig.playout.buffer.depth_samples(), 0, "{case}");
        }
    }
    /// If the route did not move, the first audio that is not too late proves it, and all that
    /// waited is played.
    #[test]
    fn a_sink_that_was_cut_off_goes_on_with_its_backlog() {
        let mut rig = cut_off_with_a_backlog();
        // Frame 270 is sent now. The link delivers seven frames in the time of one.
        let (mut next, mut sent) = (210, 270);
        let held = rig.playout.buffer.depth_samples();
        let mut heard = vec![];
        while next < sent {
            sent += 1;
            let burst = next..sent.min(next + 7);
            next = burst.end;
            let sound = rig.tick(burst.map(Sent::Voice)).iter().any(|x| *x != 0.);
            heard.push((sent - next, sound));
        }
        // 450 ms are 45 frames, and the clock of the receiver may be 10 ms behind.
        for (late, sound) in heard {
            assert_eq!(sound, late <= 43, "{late}");
        }
        // Only what is beyond two seconds is lost.
        let arrived = held + (sent - 210) * 480;
        let discarded = rig.playout.buffer.discarded_samples;
        assert!(discarded <= arrived - EXPIRY_US * 48 / 1000, "{discarded}");
        assert_eq!(rig.playout.expired_samples, 0);
    }
    /// The Studio stood still for a second and its count of samples with it. All that it sends
    /// from then on looks late, but no longer than a fence could take.
    #[test]
    fn a_studio_that_stood_still_is_heard_again() {
        let mut rig = Rig::stalled(100);
        let mut silent = 0;
        for n in 10..310 {
            if rig.tick([Sent::Voice(n)]).iter().any(|x| *x != 0.) {
                break;
            }
            silent += 1;
        }
        assert!((195..=201).contains(&silent), "{silent}");
        assert_eq!(rig.playout.buffer.discarded_samples, 0);
    }
    const SHORT_NS: u64 = 230_000_000;
    /// Too short to expire anything by itself, but long enough for the route to move.
    #[test]
    fn a_short_sleep_makes_queued_datagrams_stale() {
        let mut rig = Rig::playing();
        rig.clock.sleep_ns(SHORT_NS);
        // These arrived before the sleep. The fence that followed them was lost.
        rig.drain(10..16, 8192);
        assert_eq!(rig.receiving.intake.dropped, 6);
        rig.clock.advance_ns(340_000_000 - SHORT_NS);
        assert!(rig.silent(), "played old audio");
        rig.assert_only_new_audio_plays();
    }
    /// The same when only this process stood still. Nothing tells how long the datagrams
    /// waited, so they count as being as old as they can be.
    #[test]
    fn a_short_pause_does_not_restart_expiry() {
        let mut rig = Rig::playing();
        rig.clock.advance_ns(SHORT_NS);
        rig.drain(10..16, 8192);
        rig.clock.advance_ns(340_000_000 - SHORT_NS);
        assert!(rig.silent(), "played old audio");
        rig.assert_only_new_audio_plays();
    }
    /// The Studio reads `Ready` and starts sending while this thread is still stuck in
    /// writing it, or before it first looks at the sockets.
    #[test]
    fn a_pause_around_ready_makes_the_first_audio_stale() {
        struct Stuck<'a>(&'a FakeClock, fn(&FakeClock));
        impl Write for Stuck<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                (self.1)(self.0);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let ready = Message::Ready {
            device_uid: "fake".into(),
            render_callbacks: 2,
        };
        let stalls: [fn(&FakeClock); 3] = [
            |c| c.advance_ns(PAUSE_NS),
            |c| c.sleep_ns(SLEEP_NS),
            |c| c.sleep_ns(SHORT_NS),
        ];
        let nothing: fn(&FakeClock) = |_| {};
        for stall in stalls {
            for (during, after) in [(stall, nothing), (nothing, stall)] {
                let mut rig = Rig::new();
                // The output device was opened, and has asked for audio, long before.
                rig.clock.advance_ns(1_000_000_000);
                assert!(rig.silent());
                let mut output = Stuck(&rig.clock, during);
                rig.receiving.intake.drained = announce(&rig.clock, &mut output, &ready).unwrap();
                after(&rig.clock);
                rig.drain(0..6, 8192);
                assert_eq!(rig.receiving.intake.dropped, 6);
                assert!(rig.silent(), "played old audio");
                rig.assert_only_new_audio_plays();
            }
        }
    }
    /// The first callback after a short sleep finds old audio in the block in progress, in
    /// the jitter buffer and in the ring, and more reaches the ring afterwards.
    #[test]
    fn a_short_sleep_silences_playback_at_once() {
        let mut rig = Rig::playing();
        rig.drain(10..13, 8192);
        // The receiver had already read this one when the system went to sleep.
        let mut late = packet(1, 13, 8192);
        late.arrival_us = age_clock_us(&rig.clock);
        rig.clock.sleep_ns(SHORT_NS);
        assert!(rig.silent(), "played old audio");
        assert_eq!(rig.playout.buffer.depth_samples(), 0);
        rig.receiving.intake.packets.push(late).ok().unwrap();
        rig.assert_only_new_audio_plays();
    }
    /// The first socket was read empty just before a short sleep, which then ended while the
    /// second one was being read. What the first one received until then is stale.
    #[test]
    fn a_short_sleep_between_sockets_is_not_forgotten() {
        let (mut receiving, mut ring, mut studio) = receiving(&[Class::Lan, Class::Overlay]);
        let clock = receiving.intake.clock.clone();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        let mut calls = 0;
        receiving
            .drain(|_, _| {
                calls += 1;
                if calls == 2 {
                    clock.sleep_ns(SHORT_NS);
                }
                Err(io::ErrorKind::WouldBlock.into())
            })
            .unwrap();
        for (n, played) in [(0, false), (1, true)] {
            let mut queued = Some(datagram(&mut studio, LAN, n, 0));
            receiving
                .drain(|_, buffer| {
                    let packet = queued.take().ok_or(io::ErrorKind::WouldBlock)?;
                    buffer[..packet.len()].copy_from_slice(&packet);
                    Ok((packet.len(), address))
                })
                .unwrap();
            assert_eq!(ring.pop().is_ok(), played);
        }
    }
    /// Idle wakeups of the receiver move the earliest arrival, but are no network jitter.
    #[test]
    fn conservative_arrival_does_not_inflate_the_jitter_buffer() {
        let mut rig = Rig::new();
        for n in 0..200 {
            rig.clock.advance_ns(9_000_000);
            if n % 2 == 0 {
                rig.drain(0..0, 0);
            }
            rig.clock.advance_ns(1_000_000);
            rig.drain(n..n + 1, 8192);
            rig.pull();
        }
        assert!(rig.playout.buffer.jitter_us < 1.);
        assert_eq!(rig.playout.buffer.target_frames(), 3);
    }
    /// Every reading takes a while, as when the thread is preempted between two of them.
    struct SlowClock(FakeClock, std::cell::Cell<u64>);
    impl SlowClock {
        fn pause(&self) {
            // 0 to 30 ms in no simple order.
            let random = (self.1.get() * 1_103_515_245 + 12_345) % (1 << 31);
            self.1.set(random);
            self.0.advance_ns((random >> 16) % 31 * 1_000_000);
        }
    }
    impl Clock for SlowClock {
        fn now_ns(&self) -> u64 {
            self.pause();
            self.0.now_ns()
        }
        fn continuous_ns(&self) -> u64 {
            self.pause();
            self.0.continuous_ns()
        }
    }
    #[test]
    fn only_a_sleep_counts_as_a_sleep() {
        let clock = SlowClock(FakeClock::default(), 0.into());
        let mut last = Moment::now(&clock);
        for round in 0..50 {
            for _ in 0..100 {
                let now = Moment::now(&clock).following(&last);
                assert!(!now.slept_since(&last), "false alarm in round {round}");
                last = now;
            }
            clock.0.sleep_ns(SHORT_NS);
            let now = Moment::now(&clock).following(&last);
            assert!(now.slept_since(&last), "missed the sleep in round {round}");
            last = now;
        }
        // One shorter than the pauses is noticed as soon as a reading is exact enough, if
        // there was such a reading before it, too.
        for round in 0..50 {
            for _ in 0..100 {
                last = Moment::now(&clock).following(&last);
            }
            clock.0.sleep_ns(20_000_000);
            let noticed = (0..100).any(|_| {
                let now = Moment::now(&clock).following(&last);
                let slept = now.slept_since(&last);
                last = now;
                slept
            });
            assert!(noticed, "missed the short sleep in round {round}");
        }

        // The real clocks are not read together, either.
        let clock = MachClock::new();
        let mut last = Moment::now(&clock);
        for _ in 0..100_000 {
            let now = Moment::now(&clock).following(&last);
            assert!(!now.slept_since(&last));
            last = now;
        }
    }
    #[test]
    fn lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/sink.lock");
        let held = acquire(&path).unwrap();
        let file = File::open(&path).unwrap();
        assert!(matches!(file.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        // This waits, because a process that another test is spawning right now may hold a
        // copy of the descriptor until it executes.
        acquire(&path).unwrap();
    }

    struct MockBridge {
        status: RingDriverStatus,
    }
    impl RingDriverBridge for MockBridge {
        fn attach_ring(&self, _: DeviceId, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        fn driver_status(&self, _: DeviceId) -> Result<RingDriverStatus, BackendError> {
            Ok(self.status)
        }
    }

    fn omnimic_device(id: DeviceId) -> DeviceInfo {
        DeviceInfo {
            id,
            uid: OMNIMIC_UID.into(),
            name: OMNIMIC_NAME.into(),
            transport: crate::audio::backend::Transport::Virtual,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.,
        }
    }
    fn blackhole_device(id: DeviceId) -> DeviceInfo {
        DeviceInfo {
            id,
            uid: "BlackHole2ch_UID".into(),
            name: DEVICE.into(),
            transport: crate::audio::backend::Transport::Virtual,
            input_channels: 2,
            output_channels: 2,
            sample_rate: 48_000.,
        }
    }
    fn speakers_device(id: DeviceId) -> DeviceInfo {
        DeviceInfo {
            id,
            uid: "BuiltInSpeakerDevice".into(),
            name: "Mac Studio Speakers".into(),
            transport: crate::audio::backend::Transport::BuiltIn,
            input_channels: 0,
            output_channels: 2,
            sample_rate: 48_000.,
        }
    }

    #[test]
    fn check_device_auto_prefers_omnimic_then_blackhole_and_never_speakers() {
        use crate::audio::backend::FakeBackend;
        let bridge = MockBridge {
            status: RingDriverStatus {
                session_id: 42,
                closes: 0,
                reopens: 0,
                version: 1,
                poisoned: false,
                client_count: 3,
                attached: true,
            },
        };

        // Both OmniMic and BlackHole present -> auto selects shm_driver.
        let both = FakeBackend::new(
            vec![omnimic_device(1), blackhole_device(2), speakers_device(3)],
            None,
        );
        let report = check_device_with(&both, Some(&bridge), AUTO_DEVICE);
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["backend"], "shm_driver");
        assert_eq!(report["uid"], OMNIMIC_UID);
        assert_eq!(report["output_channels"], 0);
        assert_eq!(report["driver_clients"], 3);

        // Explicit BlackHole override still selects hal_playback even when OmniMic is present.
        let explicit = check_device_with(&both, Some(&bridge), DEVICE);
        assert_eq!(explicit["ok"], true, "{explicit}");
        assert_eq!(explicit["backend"], "hal_playback");
        assert_eq!(explicit["uid"], "BlackHole2ch_UID");
        assert_eq!(explicit["output_channels"], 2);
        assert!(explicit["driver_clients"].is_null());

        // Only BlackHole + Speakers -> auto falls back to hal_playback (BlackHole 2ch).
        let bh_only = FakeBackend::new(vec![blackhole_device(2), speakers_device(3)], None);
        let fallback = check_device_with(&bh_only, Some(&bridge), AUTO_DEVICE);
        assert_eq!(fallback["ok"], true, "{fallback}");
        assert_eq!(fallback["backend"], "hal_playback");
        assert_eq!(fallback["uid"], "BlackHole2ch_UID");
        assert_eq!(fallback["output_channels"], 2);

        // Only Speakers -> auto fails (never opens speakers).
        let speakers_only = FakeBackend::new(vec![speakers_device(3)], None);
        let missing = check_device_with(&speakers_only, Some(&bridge), AUTO_DEVICE);
        assert_eq!(missing["ok"], false, "{missing}");
        assert!(missing["backend"].is_null());

        // Poisoned OmniMic.driver -> ok is false.
        let poisoned_bridge = MockBridge {
            status: RingDriverStatus {
                poisoned: true,
                ..bridge.status
            },
        };
        let poisoned = check_device_with(&both, Some(&poisoned_bridge), AUTO_DEVICE);
        assert_eq!(poisoned["ok"], false, "{poisoned}");
        assert_eq!(poisoned["backend"], "shm_driver");
    }

    #[test]
    fn auto_fallback_rejects_same_name_physical_device() {
        use crate::audio::backend::{FakeBackend, Transport};
        // A physical speaker or USB interface named "BlackHole 2ch" must never be auto-selected.
        let fake_named = DeviceInfo {
            id: 10,
            uid: "AppleUSBAudioEngine:FakeSpeaker".into(),
            name: DEVICE.into(),
            transport: Transport::Usb,
            input_channels: 0,
            output_channels: 2,
            sample_rate: 48_000.,
        };
        let backend = FakeBackend::new(vec![fake_named], None);
        assert!(resolve_sink_target(&backend, AUTO_DEVICE).is_err());
        let report = check_device_with(&backend, None, AUTO_DEVICE);
        assert_eq!(report["ok"], false, "{report}");

        // Even with the BlackHole UID, a non-virtual transport (including Aggregate) must be rejected.
        for transport in [Transport::BuiltIn, Transport::Aggregate] {
            let non_virtual_uid = DeviceInfo {
                id: 11,
                uid: BLACKHOLE_2CH_UID.into(),
                name: DEVICE.into(),
                transport,
                input_channels: 2,
                output_channels: 2,
                sample_rate: 48_000.,
            };
            let backend = FakeBackend::new(vec![non_virtual_uid], None);
            assert!(
                resolve_sink_target(&backend, AUTO_DEVICE).is_err(),
                "expected auto fallback to reject transport {transport:?}"
            );
            let report = check_device_with(&backend, None, AUTO_DEVICE);
            assert_eq!(report["ok"], false, "{transport:?}: {report}");
        }
    }

    #[test]
    fn healthy_shm_requires_readable_attached_matching_session() {
        use crate::audio::backend::FakeBackend;
        struct ErrBridge;
        impl RingDriverBridge for ErrBridge {
            fn attach_ring(&self, _: DeviceId, _: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn driver_status(&self, _: DeviceId) -> Result<RingDriverStatus, BackendError> {
                Err(BackendError::Lost)
            }
        }

        let backend = FakeBackend::new(vec![omnimic_device(1)], None);
        let (_io, playback) = PlaybackIo::new(Box::new(Silence));
        let ok_status = RingDriverStatus {
            session_id: 99,
            closes: 0,
            reopens: 0,
            version: 1,
            poisoned: false,
            client_count: 1,
            attached: true,
        };
        let mut watch = (0, Instant::now());

        // Matching attached session succeeds.
        healthy(
            &backend,
            Some(&MockBridge { status: ok_status }),
            SinkBackendKind::ShmDriver,
            1,
            OMNIMIC_UID,
            Some(99),
            &playback,
            &mut watch,
        )
        .unwrap();

        // Missing bridge fails.
        assert!(
            healthy(
                &backend,
                None,
                SinkBackendKind::ShmDriver,
                1,
                OMNIMIC_UID,
                Some(99),
                &playback,
                &mut watch,
            )
            .is_err()
        );

        // Unreadable status fails.
        assert!(
            healthy(
                &backend,
                Some(&ErrBridge),
                SinkBackendKind::ShmDriver,
                1,
                OMNIMIC_UID,
                Some(99),
                &playback,
                &mut watch,
            )
            .is_err()
        );

        // Detached fails.
        assert!(
            healthy(
                &backend,
                Some(&MockBridge {
                    status: RingDriverStatus {
                        attached: false,
                        ..ok_status
                    },
                }),
                SinkBackendKind::ShmDriver,
                1,
                OMNIMIC_UID,
                Some(99),
                &playback,
                &mut watch,
            )
            .is_err()
        );

        // Session mismatch fails.
        assert!(
            healthy(
                &backend,
                Some(&MockBridge {
                    status: RingDriverStatus {
                        session_id: 100,
                        ..ok_status
                    },
                }),
                SinkBackendKind::ShmDriver,
                1,
                OMNIMIC_UID,
                Some(99),
                &playback,
                &mut watch,
            )
            .is_err()
        );

        // Poisoned fails.
        assert!(
            healthy(
                &backend,
                Some(&MockBridge {
                    status: RingDriverStatus {
                        poisoned: true,
                        ..ok_status
                    },
                }),
                SinkBackendKind::ShmDriver,
                1,
                OMNIMIC_UID,
                Some(99),
                &playback,
                &mut watch,
            )
            .is_err()
        );
    }

    struct Silence;
    impl PullSource for Silence {
        fn pull(&mut self, out: &mut [f32]) {
            out.fill(0.0);
        }
    }
}
