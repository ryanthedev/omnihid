//! `omnimic run`: follow the active slot and send the microphone only there.
use crate::{
    audio::{
        backend::{AudioBackend, Clock, Direction, MicAuthorization, event},
        capture::{CaptureReader, CaptureShared, capture_channel},
        hal::{HalBackend, MachClock},
        supervisor::{CaptureConfig, DeviceSelector, State, Stats, Supervisor},
    },
    config::{Config, DenoiserKind, Dsp as DspConfig, LocalMode},
    control::{Control, answer, bind},
    denoise::{Denoiser, DenoiserConfig, DenoiserHealth, Realtime, warm_rnnoise_thread},
    dropouts::{self, Monitor},
    dsp::{
        BLOCK, Frame, FrameFlags, RATE,
        dither::Dither,
        meter::Meter,
        pipeline::{Pipeline, Settings},
        processor::PrepareError,
        resample::Resampler,
    },
    log_tail::LogTail,
    logger::Logger,
    losses::{Count, Losses},
    net::{Discover, Waker, now_ms, overlay_v4, waker},
    realtime::Schedule,
    sink::{RingDriverBridge, attach_ring_writer, find_omnimic_driver},
    state::{Routing, Snapshot},
    transport::{
        Launch, LocalHandoff, Log, Pcm, REKEY_AFTER_MS, ReconnectSignal, Remote, RoundTrips,
        Transport, lock,
    },
};
use omnimic_ring::{OMNIMIC_UID, RingWriter};
use rtrb::{Consumer, Producer, RingBuffer};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::unix::{fs::OpenOptionsExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

const LOG_POLL: Duration = Duration::from_millis(20);
const SUPERVISE: Duration = Duration::from_millis(20);
/// Frames after a route change during which the denoiser may still be starting over.
const SETTLING: u32 = 50;
/// How often the DSP thread looks for a finished capture frame.
const DSP_POLL: Duration = Duration::from_millis(1);
/// Duration of one frame.
const FRAME_NS: u64 = 10_000_000;
/// Maximum time (ns) to defer popping the next queued burst block while an async DFN3 hop is in flight.
/// Matches the full 10 ms hop budget so inferences completing in 6-10 ms do not trigger false overloads,
/// while a stall >= 10 ms still advances into overload handling.
const DFN3_BURST_WAIT_NS: u64 = FRAME_NS;
/// Frames queued to a transport. It drains them every few milliseconds.
const RING: usize = 16;
/// RMS 0.177, as v1's selftest expects.
const TONE_PEAK: f64 = 0.25;
/// Local shm pump block size: 5 ms at 48 kHz.
const LOCAL_BLOCK: usize = 240;
const LOCAL_PERIOD_NS: u64 = 5_000_000;
/// Average depth of the Studio's local FIFO, 19.5 ms, that drift correction aims at. Blocks do
/// not come every 10 ms: the microphone delivers 512 samples at a time, so a block is up to
/// 10 ms later than another one, besides the DSP thread's poll and up to 4 ms of scheduling.
/// A microphone that is 50 ppm slow keeps the depth 100 samples below this. The tests simulate
/// all that, and 0.5 ms less is not enough.
const LOCAL_TARGET_SAMPLES: usize = 936;
/// What the FIFO holds at least when it starts to play, made up with silence. Drift correction
/// needs minutes to raise a low level. The first block may be the most punctual one, and then the
/// second comes up to 25 ms after it: that is five of `LOCAL_BLOCK`, and 1 ms to spare.
const LOCAL_START_SAMPLES: usize = 5 * LOCAL_BLOCK + 48;
const LOCAL_FIFO_CAP: usize = 4096;
/// Above this, 45 ms, audio is cut. When the first block was the latest one and two follow at
/// once, the FIFO holds 41 ms.
const LOCAL_MAX_FILL: usize = 2160;
/// Fixed-capacity capture-timestamp FIFO (supports >= 10 hops / 100 ms, zero-alloc).
const TIMESTAMP_FIFO_CAP: usize = 16;
/// Lock-free DSP step duration ring size.
const DSP_RING_LEN: usize = 256;
/// Frame processing time threshold (us) counted as a DSP overload.
const DSP_OVERLOAD_US: u64 = 8_000;

/// Whether Studio's local virtual mic should be active under `mode`.
pub fn local_is_active(mode: LocalMode, local_slot: Option<u8>, route: Snapshot) -> bool {
    match mode {
        LocalMode::Off => false,
        LocalMode::Always => !route.muted,
        LocalMode::Follow => {
            !route.muted && local_slot.is_some() && route.effective_target == local_slot
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LocalStatus {
    pub driver_installed: bool,
    pub driver_clients: u32,
    pub local_mode: LocalMode,
    pub local_active: bool,
    pub local_route_gen: u32,
}

#[derive(Default)]
struct LocalEnergy {
    samples: AtomicU64,
    power: AtomicU64,
}
impl LocalEnergy {
    fn record(&self, pcm: &[f32]) {
        let p: f64 = pcm.iter().map(|x| f64::from(*x).powi(2)).sum();
        let total = f64::from_bits(self.power.load(Ordering::Relaxed)) + p;
        self.power.store(total.to_bits(), Ordering::Relaxed);
        self.samples.fetch_add(pcm.len() as u64, Ordering::Release);
    }
    fn snapshot(&self) -> (f64, u64) {
        let samples = self.samples.load(Ordering::Acquire);
        (f64::from_bits(self.power.load(Ordering::Relaxed)), samples)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DspStatus {
    pub denoiser: DenoiserKind,
    pub attenuation_limit_db: Option<f64>,
    pub mix: f64,
    pub dsp_us_p50: u64,
    pub dsp_us_p95: u64,
    pub dsp_us_max: u64,
    pub dsp_overloads: u64,
    pub denoiser_missed_deadlines: u64,
    pub denoiser_worker_restarts: u64,
    pub denoiser_fault: bool,
}

struct DspTelemetry {
    denoiser: DenoiserKind,
    attenuation_limit_db: Option<f64>,
    mix: f64,
    samples: [AtomicU32; DSP_RING_LEN],
    count: AtomicU64,
    dsp_overloads: AtomicU64,
    denoiser_missed_deadlines: AtomicU64,
    denoiser_worker_restarts: AtomicU64,
    denoiser_fault: AtomicBool,
}
impl DspTelemetry {
    fn new(dsp: &DspConfig) -> Self {
        Self {
            denoiser: dsp.denoiser,
            attenuation_limit_db: dsp.attenuation_limit_db,
            mix: dsp.mix,
            samples: [const { AtomicU32::new(0) }; DSP_RING_LEN],
            count: AtomicU64::new(0),
            dsp_overloads: AtomicU64::new(0),
            denoiser_missed_deadlines: AtomicU64::new(0),
            denoiser_worker_restarts: AtomicU64::new(0),
            denoiser_fault: AtomicBool::new(false),
        }
    }
    fn record(&self, elapsed_us: u32, health: Option<DenoiserHealth>, prev_overloads: &mut u64) {
        let n = self.count.load(Ordering::Relaxed);
        self.samples[(n as usize) % DSP_RING_LEN].store(elapsed_us, Ordering::Relaxed);
        self.count.store(n.wrapping_add(1), Ordering::Release);
        let mut overload_delta = 0_u64;
        if let Some(h) = health {
            let h_delta = h.overloads.saturating_sub(*prev_overloads);
            *prev_overloads = h.overloads;
            overload_delta += h_delta;
            self.denoiser_missed_deadlines
                .store(h.missed_deadlines, Ordering::Relaxed);
            self.denoiser_worker_restarts
                .store(h.worker_restarts, Ordering::Relaxed);
            self.denoiser_fault.store(h.faulted, Ordering::Relaxed);
        }
        if u64::from(elapsed_us) > DSP_OVERLOAD_US && overload_delta == 0 {
            overload_delta = 1;
        }
        if overload_delta > 0 {
            self.dsp_overloads
                .fetch_add(overload_delta, Ordering::Relaxed);
        }
    }
    fn snapshot(&self) -> DspStatus {
        let count = self.count.load(Ordering::Acquire) as usize;
        let (p50, p95, max) = if count == 0 {
            (0, 0, 0)
        } else {
            let start = count.saturating_sub(DSP_RING_LEN);
            let mut vals: Vec<u32> = (start..count)
                .map(|i| self.samples[i % DSP_RING_LEN].load(Ordering::Relaxed))
                .collect();
            vals.sort_unstable();
            let at = |p: usize| u64::from(vals[(vals.len() * p).div_ceil(100) - 1]);
            (at(50), at(95), at(100))
        };
        DspStatus {
            denoiser: self.denoiser,
            attenuation_limit_db: self.attenuation_limit_db,
            mix: self.mix,
            dsp_us_p50: p50,
            dsp_us_p95: p95,
            dsp_us_max: max,
            dsp_overloads: self.dsp_overloads.load(Ordering::Relaxed),
            denoiser_missed_deadlines: self.denoiser_missed_deadlines.load(Ordering::Relaxed),
            denoiser_worker_restarts: self.denoiser_worker_restarts.load(Ordering::Relaxed),
            denoiser_fault: self.denoiser_fault.load(Ordering::Relaxed),
        }
    }
}

#[derive(Default)]
struct CaptureStatus {
    state: Option<State>,
    authorization: Option<MicAuthorization>,
    device: Option<String>,
    stats: Stats,
}
/// Telemetry that `status` reads while the router runs.
pub struct Live {
    test_tone: Option<u32>,
    capture: Mutex<CaptureStatus>,
    shared: Arc<CaptureShared>,
    /// Level after processing, which is what remotes receive.
    output: Meter,
    dsp: DspTelemetry,
    remotes: Vec<Arc<Remote>>,
    local: Mutex<LocalStatus>,
    local_energy: LocalEnergy,
    /// Also says how the Studio's own virtual microphone fares.
    local_handoff: Arc<LocalHandoff>,
}
fn dbfs(level: f32) -> f64 {
    (20. * f64::from(level).log10()).max(-120.)
}
impl Live {
    pub fn capture_state(&self) -> String {
        self.name_state(lock(&self.capture).state)
    }
    fn name_state(&self, state: Option<State>) -> String {
        match (self.test_tone, state) {
            (Some(_), _) => "test_tone".into(),
            (None, None) => "starting".into(),
            (None, Some(State::Backoff { .. })) => "backoff".into(),
            (None, Some(state)) => format!("{state:?}").to_lowercase(),
        }
    }
    /// Whether the sink on this remote is connected.
    pub fn connected(&self, name: &str) -> bool {
        self.remotes
            .iter()
            .any(|r| r.name == name && r.status().connected)
    }
    pub fn capture_json(&self) -> Value {
        let capture = lock(&self.capture);
        let (input, output) = (self.shared.meter().snapshot(), self.output.snapshot());
        let state = self.name_state(capture.state);
        json!({
            "running": self.test_tone.is_some() || capture.state == Some(State::Running),
            "state": state,
            "test_tone_hz": self.test_tone,
            "input_device": capture.device,
            // Consent belongs to the responsible process, so only the router can tell its own.
            "microphone_access": capture.authorization.map(crate::sink::authorization_name),
            "rms_dbfs": dbfs(output.rms),
            "peak_dbfs": dbfs(output.peak),
            "noise_floor_dbfs": dbfs(output.noise_floor),
            "limiter_active": output.limiter_active,
            "input_rms_dbfs": dbfs(input.rms),
            "input_peak_dbfs": dbfs(input.peak),
            "dead_input": self.shared.dead_input(),
            "callbacks": self.shared.callbacks(),
            "overruns": self.shared.overruns(),
            "starts": capture.stats.starts,
            "faults": capture.stats.faults,
            "frozen_resets": capture.stats.frozen_resets,
            "wakes": capture.stats.wakes,
            "last_fault": capture.stats.last_fault.map(|f| format!("{f:?}").to_lowercase()),
            "last_error": capture.stats.last_error,
        })
    }
    pub fn local_status(&self) -> LocalStatus {
        lock(&self.local).clone()
    }
    pub fn dsp_status(&self) -> DspStatus {
        self.dsp.snapshot()
    }
    pub fn local_recent_dropouts_json(&self) -> Value {
        self.local_handoff.losses.recent.json(SystemTime::now())
    }
    pub fn local_dropouts_json(&self) -> Value {
        self.local_handoff.losses.totals().local_json()
    }
    pub fn local_energy(&self) -> (f64, u64) {
        self.local_energy.snapshot()
    }
    pub fn remotes_json(&self) -> Value {
        let one = |r: &Arc<Remote>| {
            let s = r.status();
            let value = json!({
                "slot": r.slot,
                "connected": s.connected,
                "sink_backend": s.sink_backend,
                "route_ip": s.route_ip,
                "path_kind": s.path_kind,
                "rtt_ms": s.rtt_ms,
                "lan_rtt_ms": s.lan_rtt_ms,
                "overlay_rtt_ms": s.overlay_rtt_ms,
                "jitter_ms": s.jitter_ms,
                "loss_pct": s.loss_pct,
                "underruns": s.underruns,
                "overflows": s.overflows,
                "late": s.late,
                "reordered": s.reordered,
                "concealed_samples": s.concealed_samples,
                "caught_up_samples": s.caught_up_samples,
                "discarded_samples": s.discarded_samples,
                "latency_ms": s.latency_ms,
                "depth_ms": s.depth_ms,
                "target_ms": s.target_ms,
                "playout_alive": s.playout_alive,
                "render_alive": s.render_alive,
                "remote_route_gen": s.remote_route_gen,
                "reconnects": s.reconnects,
                "rekeys": s.rekeys,
                "last_error": s.last_error,
                "dropouts": r.losses.totals().remote_json(),
                "recent_dropouts": r.losses.recent.json(SystemTime::now()),
            });
            (r.name.clone(), value)
        };
        Value::Object(self.remotes.iter().map(one).collect())
    }
    /// Every recent round trip by remote and path, for `omnimic bench`.
    pub fn round_trips_json(&self) -> Value {
        let path = |p: &RoundTrips| json!({"count": p.count, "recent_us": p.recent_us});
        let one = |r: &Arc<Remote>| {
            let [lan, overlay] = r.round_trips();
            let paths = json!({"lan": path(&lan), "overlay": path(&overlay)});
            (r.name.clone(), paths)
        };
        Value::Object(self.remotes.iter().map(one).collect())
    }
}

pub struct Options {
    /// Holds the lock, saved state, control socket and log.
    pub dir: PathBuf,
    pub config: Config,
    /// Send a sine wave instead of the microphone, without processing.
    pub test_tone: Option<u32>,
    pub launch: Launch,
    pub discover: Discover,
    pub rekey_after_ms: u64,
    #[cfg(test)]
    pub(crate) test_local_writer: Option<RingWriter>,
}
impl Options {
    /// Production wiring for everything except the audio backend.
    pub fn new(dir: PathBuf, config: Config, test_tone: Option<u32>, log: Log) -> Self {
        Self {
            launch: crate::transport::ssh(config.remote_bin.clone(), log),
            dir,
            config,
            test_tone,
            discover: Arc::new(crate::net::discover),
            rekey_after_ms: REKEY_AFTER_MS,
            #[cfg(test)]
            test_local_writer: None,
        }
    }
}

/// Log to a rotating file. Failures go to stderr, never back to the caller.
pub fn file_log(path: PathBuf, settings: crate::config::Logging) -> Log {
    let logger = Mutex::new(Logger::new(path, settings));
    Arc::new(move |message| {
        if let Err(error) = lock(&logger).write(message) {
            eprintln!("cannot write log: {error}: {message}");
        }
    })
}

/// Take the single-router lock without waiting.
pub(crate) fn acquire(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another omnimic router is running",
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

pub struct Router {
    stop: Arc<AtomicBool>,
    socket: PathBuf,
    threads: Vec<(String, JoinHandle<()>)>,
    remotes: Vec<Arc<Remote>>,
    live: Arc<Live>,
    _lock: File,
}
impl Router {
    /// Start every thread. `backend` runs on the capture thread, which owns its result.
    pub fn start<B, F>(options: Options, backend: F, log: Log) -> io::Result<Self>
    where
        B: AudioBackend + 'static,
        F: FnOnce() -> io::Result<B> + Send + 'static,
    {
        let Options {
            dir,
            config,
            test_tone,
            launch,
            discover,
            rekey_after_ms,
            #[cfg(test)]
            test_local_writer,
        } = options;
        fs::create_dir_all(&dir)?;
        let lock_file = acquire(&dir.join("router.lock"))?;
        let socket = dir.join("control.sock");
        // We hold the lock, so an existing socket was left by a dead router.
        match fs::remove_file(&socket) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let settings = Settings::from(&config.dsp);
        let denoiser_config = DenoiserConfig::from(&config.dsp);
        let dsp_telemetry = DspTelemetry::new(&config.dsp);
        let capture_config = CaptureConfig {
            input: config.input_device.clone().map(DeviceSelector::Name),
            allow_virtual_input: false,
        };
        let mut tail = LogTail::new(config.log_path.clone().into());
        let (overlay_ips, prefer_lan) = (
            config.network.overlay_ips.clone(),
            config.network.prefer_lan,
        );
        let overlay = overlay_v4(overlay_ips.values());
        let local_mode = config.privacy.local_mode;
        let local = config.slots.iter().find(|(_, s)| s.ssh.is_none());
        let local_slot: Option<u8> = local.and_then(|(k, _)| k.parse().ok());
        let local_name = local.map(|(_, s)| s.name.clone());
        let mut remotes = Vec::new();
        for (key, s) in &config.slots {
            if let Some(alias) = &s.ssh {
                let id: u8 = key.parse().map_err(io::Error::other)?;
                remotes.push((alias.clone(), Arc::new(Remote::new(s.name.clone(), id))));
            }
        }
        let all: Vec<_> = remotes.iter().map(|(_, r)| Arc::clone(r)).collect();
        let reconnect = Arc::new(ReconnectSignal::default());
        let (capture_io, reader, shared) = capture_channel();
        // Prepare the capture DSP pipeline before starting capture or other threads,
        // propagating PrepareError loudly rather than falling back to `off`.
        let processed = if test_tone.is_none() {
            Some(
                Processed::live(
                    reader,
                    settings,
                    denoiser_config,
                    Arc::clone(&reconnect),
                    Arc::new(Schedule::denoiser(&log)),
                )
                .map_err(|e| io::Error::other(e.to_string()))?,
            )
        } else {
            None
        };
        let latency_ns = processed.as_ref().map_or(0, |p| {
            p.pipeline.latency_frames() as u64 * 1_000_000_000 / u64::from(RATE)
        });
        let local_handoff = Arc::new(LocalHandoff::new(local_mode == LocalMode::Follow));
        let live = Arc::new(Live {
            test_tone,
            capture: Mutex::default(),
            shared: Arc::clone(&shared),
            output: Meter::new(),
            dsp: dsp_telemetry,
            remotes: all.clone(),
            local: Mutex::new(LocalStatus {
                local_mode,
                ..LocalStatus::default()
            }),
            local_energy: LocalEnergy::default(),
            local_handoff: Arc::clone(&local_handoff),
        });

        let mut control = Control::new(config, dir.join("state.json"))?;
        control.attach(Arc::clone(&live));
        let routing = Arc::clone(&control.routing);
        // Learn the current slot before anything can send.
        if let Some(message) = control.follow(tail.follow(), Instant::now()) {
            log(&message);
        }
        let control = Arc::new(Mutex::new(control));
        let listener = bind(&socket)?;

        let stop = Arc::new(AtomicBool::new(false));
        // From here on, an early return drops this and stops whatever has started.
        let mut router = Self {
            stop: Arc::clone(&stop),
            socket,
            threads: Vec::new(),
            remotes: all.clone(),
            live: Arc::clone(&live),
            _lock: lock_file,
        };
        let (local_output, local_consumer) = if local_mode != LocalMode::Off {
            let (producer, consumer) = RingBuffer::new(RING);
            (
                Some(LocalShmOutput {
                    local_slot,
                    mode: local_mode,
                    ring: producer,
                    handoff: Arc::clone(&local_handoff),
                }),
                Some(consumer),
            )
        } else {
            (None, None)
        };
        {
            let routing = Arc::clone(&routing);
            let live = Arc::clone(&live);
            let stop = Arc::clone(&stop);
            let log = Arc::clone(&log);
            let remotes = all.clone();
            let local_handoff = Arc::clone(&local_handoff);
            router.spawn("local-shm".into(), move || {
                #[cfg(test)]
                if let Some(writer) = test_local_writer {
                    run_local_shm_with_writer(
                        local_mode,
                        local_slot,
                        local_consumer,
                        writer,
                        routing,
                        remotes,
                        local_handoff,
                        live,
                        stop,
                    );
                    return;
                }
                run_local_shm(
                    local_mode,
                    local_slot,
                    local_consumer,
                    routing,
                    remotes,
                    local_handoff,
                    live,
                    stop,
                    log,
                );
            })?;
        }
        let mut outputs = Vec::new();
        let schedule = Arc::new(Schedule::media(&log));
        for (alias, remote) in remotes {
            let (producer, consumer) = RingBuffer::new(RING);
            let (waker, wakeup) = waker()?;
            outputs.push(Output {
                remote: Arc::clone(&remote),
                ring: producer,
                waker,
            });
            let name = format!("remote-{}", remote.name);
            let transport = Transport {
                alias,
                remote_overlay: overlay_v4(overlay_ips.get(&remote.name)).first().copied(),
                remote,
                remotes: all.clone(),
                local_handoff: Arc::clone(&local_handoff),
                routing: Arc::clone(&routing),
                reconnect: Arc::clone(&reconnect),
                launch: Arc::clone(&launch),
                discover: Arc::clone(&discover),
                overlay: overlay.clone(),
                prefer_lan,
                rekey_after_ms,
                latency_ns,
                schedule: Arc::clone(&schedule),
                log: Arc::clone(&log),
                stop: Arc::clone(&stop),
            };
            router.spawn(name, move || transport.run(consumer, wakeup))?;
        }
        {
            let (control, stop, log) = (Arc::clone(&control), Arc::clone(&stop), Arc::clone(&log));
            router.spawn("slot-log".into(), move || {
                while !stop.load(Ordering::Relaxed) {
                    let followed = tail.follow();
                    let (message, notes) = {
                        let mut control = lock(&control);
                        let message = control.follow(followed, Instant::now());
                        (message, control.take_notes())
                    };
                    message.iter().chain(&notes).for_each(|line| log(line));
                    thread::sleep(LOG_POLL);
                }
            })?;
        }
        {
            let (stop, log) = (Arc::clone(&stop), Arc::clone(&log));
            router.spawn("control".into(), move || {
                for client in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let client = match client {
                        Ok(client) => client,
                        Err(e) => {
                            log(&format!("control socket failed: {e}"));
                            thread::sleep(LOG_POLL);
                            continue;
                        }
                    };
                    let (control, log, stop) =
                        (Arc::clone(&control), Arc::clone(&log), Arc::clone(&stop));
                    // A client that hangs up early only loses its own reply.
                    thread::spawn(move || answer(&control, client, &log, &stop));
                }
            })?;
        }
        {
            let mut monitor = Monitor::new(Arc::clone(&log));
            for remote in &all {
                monitor.watch(&remote.name, false, Arc::clone(&remote.losses));
            }
            let name = local_name.as_deref().unwrap_or("local microphone");
            monitor.watch(name, true, Arc::clone(&local_handoff.losses));
            let (stop, log) = (Arc::clone(&stop), Arc::clone(&log));
            router.spawn("dropouts".into(), move || {
                let mut start = Instant::now();
                loop {
                    sleep_interruptible(dropouts::INTERVAL, &stop);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let length = start.elapsed();
                    start = Instant::now();
                    let load = dropouts::load_average();
                    if let Err(e) = monitor.tick(SystemTime::now(), length, load) {
                        log(&format!("cannot report dropouts: {e}"));
                    }
                }
            })?;
        }
        let source = match test_tone {
            Some(hz) => Source::Tone(Tone::new(hz)),
            None => {
                let (live, stop, log) = (Arc::clone(&live), Arc::clone(&stop), Arc::clone(&log));
                let shared = Arc::clone(&shared);
                router.spawn("capture".into(), move || {
                    let backend = match backend() {
                        Ok(backend) => backend,
                        Err(e) => return log(&format!("cannot start audio: {e}")),
                    };
                    let clock = MachClock::new();
                    let supervisor =
                        Supervisor::new(backend, clock, capture_config, capture_io, shared);
                    supervise(supervisor, &live, &stop, &log);
                })?;
                Source::Capture(Box::new(processed.expect("capture pipeline prepared")))
            }
        };
        let dsp = Dsp {
            source,
            shared,
            routing,
            live,
            outputs,
            local_output,
            dither: Dither::new(0x6f6d_6963),
            prev_denoiser_overloads: 0,
            last_async_submit_ns: None,
            denoiser_seen: (0, 0),
            settled: (0, 0),
        };
        router.spawn("dsp".into(), move || dsp.run(&stop, &log))?;
        Ok(router)
    }
    fn spawn(&mut self, name: String, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let handle = thread::Builder::new().name(name.clone()).spawn(body)?;
        self.threads.push((name, handle));
        Ok(())
    }
    pub fn remotes(&self) -> &[Arc<Remote>] {
        &self.remotes
    }
    pub fn local_status(&self) -> LocalStatus {
        self.live.local_status()
    }
    pub fn local_energy(&self) -> (f64, u64) {
        self.live.local_energy()
    }
    /// Block until a thread ends, which none should. The caller exits so that launchd
    /// starts a clean router, instead of running on without one of its parts.
    pub fn wait(&self) -> io::Error {
        self.wait_until(&AtomicBool::new(false))
            .expect_err("wait without shutdown signal only returns on thread exit")
    }
    /// Block until `shutdown` is set (orderly stop, returning `Ok(())`) or a thread ends.
    pub fn wait_until(&self, shutdown: &AtomicBool) -> io::Result<()> {
        loop {
            if shutdown.load(Ordering::Relaxed) {
                return Ok(());
            }
            if let Some((name, _)) = self.threads.iter().find(|(_, h)| h.is_finished()) {
                return Err(io::Error::other(format!("router thread {name} ended")));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    /// Block until `SIGTERM`/`SIGINT` arrives (returning `Ok(())` so `Drop` fences cleanly)
    /// or a router thread exits unexpectedly.
    pub fn wait_for_shutdown(&self) -> io::Result<()> {
        self.wait_until(&SHUTDOWN_SIGNALED)
    }
}

static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);

/// Whether `SIGTERM` or `SIGINT` has been received since `install_signal_handlers()`.
pub fn shutdown_signaled() -> bool {
    SHUTDOWN_SIGNALED.load(Ordering::Relaxed)
}

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_SIGNALED.store(true, Ordering::Relaxed);
}

/// Install async-signal-safe `SIGTERM` and `SIGINT` handlers so `launchctl bootout` or
/// Ctrl-C triggers an orderly shutdown that drops `Router` and fences the local ring writer.
pub fn install_signal_handlers() {
    SHUTDOWN_SIGNALED.store(false, Ordering::Relaxed);
    // SAFETY: `handle_shutdown_signal` only performs a relaxed atomic store, which is
    // async-signal-safe. `sigaction` with a zeroed `sa_mask` and no SA_RESTART is standard.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_shutdown_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}
impl Drop for Router {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblock `accept`. It fails only if that thread is already gone.
        let _ = UnixStream::connect(&self.socket);
        for (_, handle) in self.threads.drain(..) {
            // A panic was already printed, and `wait` reports it in production.
            let _ = handle.join();
        }
    }
}

fn supervise<B: AudioBackend, C: Clock>(
    mut supervisor: Supervisor<B, C>,
    live: &Live,
    stop: &AtomicBool,
    log: &Log,
) {
    let mut known = (0, None);
    while !stop.load(Ordering::Relaxed) {
        let state = supervisor.tick();
        let stats = supervisor.stats();
        if stats.faults != known.0 {
            let reason = stats.last_error.as_deref().unwrap_or("unknown");
            log(&format!("capture fault {:?}: {reason}", stats.last_fault));
        }
        let device = supervisor.device().map(|d| d.name.clone());
        if state == State::Running && known.1 != Some(stats.starts) {
            log(&format!(
                "capturing from {}",
                device.as_deref().unwrap_or("?")
            ));
            known.1 = Some(stats.starts);
        }
        known.0 = stats.faults;
        *lock(&live.capture) = CaptureStatus {
            state: Some(state),
            authorization: supervisor.authorization(),
            device,
            stats: stats.clone(),
        };
        // Opening a device takes several steps, so do not idle between them.
        if !matches!(state, State::Starting | State::Resolving) {
            thread::sleep(SUPERVISE);
        } else {
            thread::sleep(DSP_POLL);
        }
    }
    supervisor.stop();
}

/// A calibrated sine wave, paced by the monotonic clock.
struct Tone {
    step: f64,
    phase: f64,
    seq: u64,
    next_ns: Option<u64>,
}
impl Tone {
    fn new(hz: u32) -> Self {
        Self {
            step: std::f64::consts::TAU * f64::from(hz) / f64::from(RATE),
            phase: 0.,
            seq: 0,
            next_ns: None,
        }
    }
    fn read(&mut self, route_gen: u32, now_ns: u64) -> Option<Frame> {
        let due = *self.next_ns.get_or_insert(now_ns);
        if now_ns < due {
            return None;
        }
        // Catch up on short delays, but do not burst after a long one.
        self.next_ns = Some(due.max(now_ns.saturating_sub(5 * FRAME_NS)) + FRAME_NS);
        let mut frame = Frame {
            seq: self.seq,
            host_ns: now_ns,
            route_gen,
            ..Frame::default()
        };
        for x in &mut frame.pcm {
            *x = (TONE_PEAK * self.phase.sin()) as f32;
            self.phase = (self.phase + self.step) % std::f64::consts::TAU;
        }
        self.seq += 1;
        Some(frame)
    }
}
/// Fixed-capacity zero-alloc capture-timestamp FIFO for multi-hop DSP delay compensation.
struct TimestampFifo {
    buf: [u64; TIMESTAMP_FIFO_CAP],
    head: usize,
    len: usize,
    window: usize,
    latency_frames: usize,
    has_stateful_history: bool,
    epoch_oldest_ns: Option<u64>,
}
impl TimestampFifo {
    fn new(latency_frames: usize, has_stateful_history: bool) -> Self {
        let window = (latency_frames.div_ceil(BLOCK) + 1).clamp(1, TIMESTAMP_FIFO_CAP);
        Self {
            buf: [0; TIMESTAMP_FIFO_CAP],
            head: 0,
            len: 0,
            window,
            latency_frames,
            has_stateful_history,
            epoch_oldest_ns: None,
        }
    }
    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.epoch_oldest_ns = None;
    }
    fn push(&mut self, host_ns: u64) {
        self.epoch_oldest_ns = Some(match self.epoch_oldest_ns {
            Some(prev) => prev.min(host_ns),
            None => host_ns,
        });
        if self.len == self.window {
            self.buf[self.head] = host_ns;
            self.head = (self.head + 1) % self.window;
        } else {
            let idx = (self.head + self.len) % self.window;
            self.buf[idx] = host_ns;
            self.len += 1;
        }
    }
    fn nth_back(&self, hops_back: usize) -> Option<u64> {
        if hops_back >= self.len {
            return None;
        }
        Some(self.buf[(self.head + self.len - 1 - hops_back) % self.window])
    }
    /// Oldest capture timestamp strictly among the hops that contribute samples to the
    /// current output frame for delay `D = full_hops * BLOCK + rem`:
    /// - hop `full_hops` back (sample 0 of that hop), and
    /// - when `rem > 0`, hop `full_hops + 1` back (sample `BLOCK - rem` of that hop).
    ///
    /// Non-contributing later hops are never extrapolated backward.
    fn oldest_contributing(&self, host_ns: u64) -> u64 {
        let full_hops = self.latency_frames / BLOCK;
        let rem = self.latency_frames % BLOCK;
        let delay_ns = self.latency_frames as u64 * 1_000_000_000 / u64::from(RATE);
        let rem_ns = rem as u64 * 1_000_000_000 / u64::from(RATE);
        let tail_offset_ns = (BLOCK - rem) as u64 * 1_000_000_000 / u64::from(RATE);
        if rem == 0 {
            if let Some(ts_full) = self.nth_back(full_hops) {
                return ts_full;
            }
            return self.pre_fill_bound(host_ns, delay_ns);
        }
        match (self.nth_back(full_hops), self.nth_back(full_hops + 1)) {
            (Some(ts_full), Some(ts_prev)) => ts_full.min(ts_prev.saturating_add(tail_offset_ns)),
            (Some(ts_full), None) => ts_full.saturating_sub(rem_ns),
            _ => self.pre_fill_bound(host_ns, delay_ns),
        }
    }
    fn epoch_oldest_ns(&self) -> Option<u64> {
        self.epoch_oldest_ns
    }
    /// Lower bound on ALL audio present in the pipeline's stateful DSP history epoch.
    /// When wet denoising or a nonzero HPF is active, equals `epoch_oldest_ns.min(window_oldest)`;
    /// otherwise equals `window_oldest`.
    fn state_epoch_oldest(&self, window_oldest: u64) -> u64 {
        if self.has_stateful_history
            && let Some(epoch_oldest) = self.epoch_oldest_ns
        {
            window_oldest.min(epoch_oldest)
        } else {
            window_oldest
        }
    }
    fn pre_fill_bound(&self, host_ns: u64, delay_ns: u64) -> u64 {
        let current_bound = host_ns.saturating_sub(delay_ns);
        if self.len == 0 {
            return current_bound;
        }
        let oldest_known = self.buf[self.head];
        let age_ns = (self.len - 1) as u64 * FRAME_NS;
        let first_bound = oldest_known.saturating_sub(delay_ns.saturating_sub(age_ns));
        current_bound.min(first_bound)
    }
}

#[derive(Clone, Copy)]
struct FrameStamps {
    captured_ns: u64,
    state_epoch_ns: u64,
}

/// Microphone audio after processing, with the time at which it was captured.
struct Processed {
    reader: CaptureReader,
    pipeline: Pipeline<Denoiser>,
    /// Fixed-capacity capture-timestamp FIFO covering `ceil(latency_frames / BLOCK) + 1` hops.
    ts_fifo: TimestampFifo,
    route_gen: Option<u32>,
    last_capture_ns: Option<u64>,
    reconnect: Arc<ReconnectSignal>,
}
impl Processed {
    #[cfg(test)]
    fn new(
        reader: CaptureReader,
        settings: Settings,
        denoiser: DenoiserConfig,
    ) -> Result<Self, PrepareError> {
        Self::with_reconnect(
            reader,
            settings,
            denoiser,
            Arc::new(ReconnectSignal::default()),
        )
    }
    #[cfg(test)]
    fn with_reconnect(
        reader: CaptureReader,
        settings: Settings,
        denoiser: DenoiserConfig,
        reconnect: Arc<ReconnectSignal>,
    ) -> Result<Self, PrepareError> {
        let processor = Denoiser::new(denoiser)?;
        Self::with_processor(reader, settings, denoiser, processor, reconnect)
    }
    fn live(
        reader: CaptureReader,
        settings: Settings,
        denoiser: DenoiserConfig,
        reconnect: Arc<ReconnectSignal>,
        realtime: Arc<dyn Realtime>,
    ) -> Result<Self, PrepareError> {
        let processor = Denoiser::live(denoiser, realtime)?;
        Self::with_processor(reader, settings, denoiser, processor, reconnect)
    }
    fn with_processor(
        reader: CaptureReader,
        settings: Settings,
        denoiser: DenoiserConfig,
        processor: Denoiser,
        reconnect: Arc<ReconnectSignal>,
    ) -> Result<Self, PrepareError> {
        let wet_active = denoiser.kind != crate::denoise::DenoiserKind::Off && denoiser.mix > 0.0;
        let has_stateful_history = wet_active || settings.hpf_hz > 0.0;
        let pipeline = Pipeline::with_processor(settings, processor)?;
        let ts_fifo = TimestampFifo::new(pipeline.latency_frames(), has_stateful_history);
        Ok(Self {
            reader,
            pipeline,
            ts_fifo,
            route_gen: None,
            last_capture_ns: None,
            reconnect,
        })
    }
    /// The next frame, and timestamps bounding its contributing window and wet state epoch.
    fn read(&mut self, now_ns: u64, effective_target: Option<u8>) -> Option<(Frame, FrameStamps)> {
        let mut frame = self.reader.read(now_ns)?;
        // Audio from before an interruption, route change, reconnect floor crossing, or
        // backward clock jump must not come out after it. Update `self.route_gen` and
        // `self.last_capture_ns` unconditionally so flagged frames cannot trigger a second reset.
        let route_changed = self
            .route_gen
            .replace(frame.route_gen)
            .is_some_and(|prev| prev != frame.route_gen);
        let clock_jumped_back = self
            .last_capture_ns
            .replace(frame.host_ns)
            .is_some_and(|prev| frame.host_ns < prev);
        let floor_ns = self.reconnect.ready_floor(effective_target);
        let crossing_floor = floor_ns > 0
            && frame.host_ns >= floor_ns
            && self
                .ts_fifo
                .epoch_oldest_ns()
                .is_some_and(|old| old < floor_ns);
        if self.ts_fifo.len > 0
            && (route_changed
                || clock_jumped_back
                || crossing_floor
                || frame.flags.contains(FrameFlags::DISCONTINUITY)
                || frame.flags.contains(FrameFlags::SUBSTITUTED_SILENCE))
        {
            self.pipeline.reset();
            self.ts_fifo.clear();
        }
        // Resets all history first when the route generation, clock, or slot readiness floor requires it.
        self.pipeline.process_frame(&mut frame);
        self.ts_fifo.push(frame.host_ns);
        let captured_ns = self.ts_fifo.oldest_contributing(frame.host_ns);
        let state_epoch_ns = self.ts_fifo.state_epoch_oldest(captured_ns);
        Some((
            frame,
            FrameStamps {
                captured_ns,
                state_epoch_ns,
            },
        ))
    }
}
enum Source {
    Capture(Box<Processed>),
    Tone(Tone),
}
struct LocalFrame {
    route_gen: u32,
    samples: [f32; BLOCK],
}
struct LocalShmOutput {
    local_slot: Option<u8>,
    mode: LocalMode,
    ring: Producer<LocalFrame>,
    handoff: Arc<LocalHandoff>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalPhase {
    Silent,
    Waiting,
    Active,
}

/// Zero-alloc local f32 -> Resampler (19.5 ms target fill) -> RingWriter pump core.
/// Bridges PodMic USB crystal drift against `mach_absolute_time()` without a jitter buffer
/// or i16 quantization, participating in the same silence-ack + `SILENCE_LEASE_MS` lease handoff
/// protocol as remote transports.
struct LocalPumpCore {
    mode: LocalMode,
    local_slot: Option<u8>,
    resampler: Resampler,
    fifo: [f32; LOCAL_FIFO_CAP],
    fifo_len: usize,
    primed: bool,
    phase: LocalPhase,
    last_route_gen: u32,
    last_want_active: bool,
}
impl LocalPumpCore {
    fn new(mode: LocalMode, local_slot: Option<u8>, initial_route_gen: u32) -> Self {
        Self {
            mode,
            local_slot,
            resampler: Resampler::new(),
            fifo: [0.0; LOCAL_FIFO_CAP],
            fifo_len: 0,
            primed: false,
            phase: LocalPhase::Silent,
            last_route_gen: initial_route_gen,
            last_want_active: false,
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        consumer: &mut Consumer<LocalFrame>,
        writer: &mut RingWriter,
        route: Snapshot,
        routing: &Routing,
        remotes: &[Arc<Remote>],
        local_handoff: &LocalHandoff,
        now_ms: u64,
        now_continuous_ns: u64,
        energy: Option<&LocalEnergy>,
    ) -> bool {
        let want_active = local_is_active(self.mode, self.local_slot, route);
        if route.route_gen != self.last_route_gen || want_active != self.last_want_active {
            self.fifo_len = 0;
            self.resampler.reset();
            self.primed = false;
            // Fence the previous generation immediately on mute / route_gen change.
            let quiet = route.route_gen.saturating_sub(u32::from(want_active));
            writer.set_fence(quiet, false);
            if want_active {
                self.phase = LocalPhase::Waiting;
            } else {
                self.phase = LocalPhase::Silent;
                // The ring fence is synchronous, so local playback of this generation is fenced.
                local_handoff.mark_silenced(route.route_gen);
            }
            self.last_route_gen = route.route_gen;
            self.last_want_active = want_active;
        }
        if self.phase == LocalPhase::Waiting
            && (self.mode == LocalMode::Always
                || remotes.iter().all(|r| r.silenced(route.route_gen, now_ms)))
        {
            self.phase = LocalPhase::Active;
            writer.set_fence(route.route_gen, true);
        }
        let active = self.phase == LocalPhase::Active;
        local_handoff.losses.set_open(active);
        while let Ok(frame) = consumer.pop() {
            if !active || frame.route_gen != route.route_gen {
                continue;
            }
            if self.fifo_len + BLOCK > LOCAL_MAX_FILL {
                let drop_n = (self.fifo_len + BLOCK).saturating_sub(LOCAL_MAX_FILL);
                let drop_n = drop_n.min(self.fifo_len);
                self.fifo.copy_within(drop_n..self.fifo_len, 0);
                self.fifo_len -= drop_n;
                local_handoff.losses.add(Count::LocalTrims, 1);
            }
            self.fifo[self.fifo_len..self.fifo_len + BLOCK].copy_from_slice(&frame.samples);
            self.fifo_len += BLOCK;
        }
        let mut out = [0.0_f32; LOCAL_BLOCK];
        if active {
            if !self.primed && self.fifo_len >= BLOCK {
                self.pad_to_start();
                self.primed = true;
            }
            if self.primed {
                // Commit before the final route check (matching transport.rs). Any remote
                // taking over on a later route change is then certain to see this and wait.
                local_handoff.note_audio(now_ms);
                let latest = routing.load();
                if latest.route_gen != route.route_gen
                    || !local_is_active(self.mode, self.local_slot, latest)
                {
                    self.fifo_len = 0;
                    self.resampler.reset();
                    self.primed = false;
                    self.phase = LocalPhase::Silent;
                    self.last_route_gen = latest.route_gen;
                    self.last_want_active = false;
                    writer.set_fence(latest.route_gen, false);
                    local_handoff.mark_silenced(latest.route_gen);
                    if let Some(energy) = energy {
                        energy.record(&out);
                    }
                    return false;
                }
                let error = self.fifo_len as f64 - LOCAL_TARGET_SAMPLES as f64;
                let ppm = (error * 0.5).clamp(-500.0, 500.0);
                self.resampler.drift().set_ppm(ppm);
                let progress = self
                    .resampler
                    .process(&self.fifo[..self.fifo_len], &mut out);
                if progress.read > 0 {
                    self.fifo.copy_within(progress.read..self.fifo_len, 0);
                    self.fifo_len -= progress.read;
                }
                if progress.written < LOCAL_BLOCK {
                    out[progress.written..].fill(0.0);
                    self.primed = false;
                    local_handoff.losses.add(Count::LocalUnderruns, 1);
                }
                writer.write_samples(&out, now_continuous_ns);
            } else {
                writer.write_samples(&[], now_continuous_ns);
            }
        } else {
            writer.write_samples(&[], now_continuous_ns);
        }
        if let Some(energy) = energy {
            energy.record(&out);
        }
        active
    }
    /// Put silence before the first audio, so that playback starts from a level that lasts.
    fn pad_to_start(&mut self) {
        let silence = LOCAL_START_SAMPLES.saturating_sub(self.fifo_len);
        self.fifo.copy_within(..self.fifo_len, silence);
        self.fifo[..silence].fill(0.0);
        self.fifo_len += silence;
    }
    /// Temporary driver detach (e.g. `coreaudiod` restart or driver reload): fence ONLY the
    /// actual generation so subsequent reattach still participates in local-to-remote handoff.
    fn detach(
        &mut self,
        writer: &mut RingWriter,
        local_handoff: &LocalHandoff,
        current_route_gen: u32,
    ) {
        self.fifo_len = 0;
        self.resampler.reset();
        self.primed = false;
        self.phase = LocalPhase::Silent;
        self.last_want_active = false;
        let fenced = self.last_route_gen.max(current_route_gen);
        writer.set_fence(fenced, false);
        local_handoff.losses.set_open(false);
        local_handoff.mark_silenced(fenced);
    }
    /// Final router shutdown: fence past the last generation and permanently release remotes.
    fn shutdown(&mut self, writer: &mut RingWriter, local_handoff: &LocalHandoff) {
        self.fifo_len = 0;
        self.resampler.reset();
        self.primed = false;
        self.phase = LocalPhase::Silent;
        self.last_want_active = false;
        writer.set_fence(self.last_route_gen.saturating_add(1), false);
        local_handoff.losses.set_open(false);
        local_handoff.mark_silenced(u32::MAX);
    }
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        thread::sleep(left.min(Duration::from_millis(20)));
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn run_local_shm_with_writer(
    mode: LocalMode,
    local_slot: Option<u8>,
    mut consumer: Option<Consumer<LocalFrame>>,
    mut writer: RingWriter,
    routing: Arc<Routing>,
    remotes: Vec<Arc<Remote>>,
    local_handoff: Arc<LocalHandoff>,
    live: Arc<Live>,
    stop: Arc<AtomicBool>,
) {
    let clock = MachClock::new();
    let initial_gen = routing.load().route_gen;
    let mut core = LocalPumpCore::new(mode, local_slot, initial_gen);
    let Some(c) = consumer.as_mut() else {
        core.shutdown(&mut writer, &local_handoff);
        return;
    };
    while !stop.load(Ordering::Relaxed) {
        let route = routing.load();
        let active = core.step(
            c,
            &mut writer,
            route,
            &routing,
            &remotes,
            &local_handoff,
            now_ms(),
            clock.continuous_ns(),
            Some(&live.local_energy),
        );
        *lock(&live.local) = LocalStatus {
            driver_installed: true,
            driver_clients: 1,
            local_mode: mode,
            local_active: active,
            local_route_gen: route.route_gen,
        };
        thread::sleep(Duration::from_millis(5));
    }
    core.shutdown(&mut writer, &local_handoff);
}

/// Manages Studio's local `OmniMic.driver` attachment and pump loop, surviving dynamic
/// driver load/unload and `coreaudiod` restarts without crashing the router.
#[allow(clippy::too_many_arguments)]
fn run_local_shm(
    mode: LocalMode,
    local_slot: Option<u8>,
    mut consumer: Option<Consumer<LocalFrame>>,
    routing: Arc<Routing>,
    remotes: Vec<Arc<Remote>>,
    local_handoff: Arc<LocalHandoff>,
    live: Arc<Live>,
    stop: Arc<AtomicBool>,
    log: Log,
) {
    let mut hal = match HalBackend::new() {
        Ok(hal) => hal,
        Err(e) => {
            log(&format!("local virtual mic HAL unavailable: {e}"));
            return;
        }
    };
    let clock = MachClock::new();
    let schedule = Schedule::driver_feed(&log);
    while !stop.load(Ordering::Relaxed) {
        let events = hal.take_events();
        if events & event::SERVICE_RESTARTED != 0 {
            let _ = hal.rebuild_listeners();
        }
        if let Some(c) = consumer.as_mut() {
            while c.pop().is_ok() {}
        }
        let Some(dev) = find_omnimic_driver(&hal) else {
            *lock(&live.local) = LocalStatus {
                driver_installed: false,
                driver_clients: 0,
                local_mode: mode,
                local_active: false,
                local_route_gen: routing.load().route_gen,
            };
            sleep_interruptible(Duration::from_millis(250), &stop);
            continue;
        };
        let clients = hal
            .driver_status(dev.id)
            .map(|s| s.client_count)
            .unwrap_or(0);
        if mode == LocalMode::Off {
            *lock(&live.local) = LocalStatus {
                driver_installed: true,
                driver_clients: clients,
                local_mode: mode,
                local_active: false,
                local_route_gen: routing.load().route_gen,
            };
            sleep_interruptible(Duration::from_millis(500), &stop);
            continue;
        }
        if let Err(e) = hal.check_format(dev.id, Direction::Input) {
            log(&format!("Studio OmniMic.driver format error: {e}"));
            sleep_interruptible(Duration::from_millis(500), &stop);
            continue;
        }
        let initial_gen = routing.load().route_gen;
        let mut writer = match attach_ring_writer(&hal, dev.id, initial_gen, &clock) {
            Ok(writer) => writer,
            Err(e) => {
                log(&format!("Studio local virtual mic attach failed: {e}"));
                *lock(&live.local) = LocalStatus {
                    driver_installed: true,
                    driver_clients: clients,
                    local_mode: mode,
                    local_active: false,
                    local_route_gen: initial_gen,
                };
                sleep_interruptible(Duration::from_millis(500), &stop);
                continue;
            }
        };
        log("Studio local virtual mic attached to OmniMic");
        let Some(c) = consumer.as_mut() else {
            let mut core = LocalPumpCore::new(mode, local_slot, initial_gen);
            core.shutdown(&mut writer, &local_handoff);
            break;
        };
        let session = writer.session_id();
        // Whether audio flows, and for which generation.
        let pumping = AtomicU64::new(u64::from(initial_gen) << 1);
        let detach = AtomicBool::new(false);
        let mut driver_clients = clients;
        // CoreAudio may take long to answer, so only this thread asks it, while another one
        // that is real-time moves the audio.
        let restarted = thread::scope(|scope| {
            let (routing, remotes, local_handoff) = (&routing, &remotes, &local_handoff);
            let (schedule, live, stop) = (&schedule, &live, &stop);
            let (pumping, detach) = (&pumping, &detach);
            let pump = thread::Builder::new()
                .name("local-pump".into())
                .spawn_scoped(scope, move || {
                    schedule.enter();
                    let mut core = LocalPumpCore::new(mode, local_slot, initial_gen);
                    let mut next_ns = clock.now_ns();
                    while !stop.load(Ordering::Relaxed) && !detach.load(Ordering::Relaxed) {
                        let now = clock.now_ns();
                        if now < next_ns {
                            thread::sleep(Duration::from_nanos(next_ns - now));
                        }
                        let now = clock.now_ns();
                        if now > next_ns + LOCAL_PERIOD_NS * 4 {
                            next_ns = now + LOCAL_PERIOD_NS;
                        } else {
                            next_ns += LOCAL_PERIOD_NS;
                        }
                        let route = routing.load();
                        let active = core.step(
                            c,
                            &mut writer,
                            route,
                            routing,
                            remotes,
                            local_handoff,
                            now_ms(),
                            clock.continuous_ns(),
                            Some(&live.local_energy),
                        );
                        let word = u64::from(route.route_gen) << 1 | u64::from(active);
                        pumping.store(word, Ordering::Relaxed);
                    }
                    if stop.load(Ordering::Relaxed) {
                        core.shutdown(&mut writer, local_handoff);
                    } else {
                        core.detach(&mut writer, local_handoff, routing.load().route_gen);
                    }
                });
            let pump = match pump {
                Ok(pump) => pump,
                Err(e) => {
                    log(&format!("cannot start the local virtual mic: {e}"));
                    sleep_interruptible(Duration::from_millis(500), stop);
                    return false;
                }
            };
            let mut last_poll = Instant::now();
            while !pump.is_finished() {
                let ev = hal.take_events();
                if ev != 0 || last_poll.elapsed() >= Duration::from_millis(200) {
                    last_poll = Instant::now();
                    let same = ev & event::SERVICE_RESTARTED == 0
                        && matches!(hal.device_by_uid(OMNIMIC_UID), Ok(Some(id)) if id == dev.id);
                    match hal.driver_status(dev.id) {
                        Ok(status)
                            if same
                                && !status.poisoned
                                && status.attached
                                && status.session_id == session =>
                        {
                            driver_clients = status.client_count;
                        }
                        _ => {
                            detach.store(true, Ordering::Relaxed);
                            return ev & event::SERVICE_RESTARTED != 0;
                        }
                    }
                }
                let word = pumping.load(Ordering::Relaxed);
                *lock(&live.local) = LocalStatus {
                    driver_installed: true,
                    driver_clients,
                    local_mode: mode,
                    local_active: word & 1 != 0,
                    local_route_gen: u32::try_from(word >> 1).unwrap_or(u32::MAX),
                };
                thread::sleep(SUPERVISE);
            }
            false
        });
        if detach.load(Ordering::Relaxed) {
            log("Studio local virtual mic detached (driver unloaded or restarted)");
            if restarted {
                let _ = hal.rebuild_listeners();
            }
            *lock(&live.local) = LocalStatus {
                driver_installed: false,
                driver_clients: 0,
                local_mode: mode,
                local_active: false,
                local_route_gen: routing.load().route_gen,
            };
        }
    }
}

struct Output {
    remote: Arc<Remote>,
    ring: Producer<Pcm>,
    waker: Waker,
}
/// The real-time thread between capture and transports. Its loop does not allocate or lock.
struct Dsp {
    source: Source,
    shared: Arc<CaptureShared>,
    routing: Arc<Routing>,
    live: Arc<Live>,
    outputs: Vec<Output>,
    local_output: Option<LocalShmOutput>,
    dither: Dither,
    prev_denoiser_overloads: u64,
    last_async_submit_ns: Option<u64>,
    /// Missed deadlines and restarts so far.
    denoiser_seen: (u64, u64),
    /// The newest generation, and frames since it began.
    settled: (u32, u32),
}
/// Whether the DSP drain loop should defer popping the next queued burst block
/// while an async denoiser hop is in flight within the 10 ms hop budget.
fn should_defer_async_burst(
    awaiting_output: bool,
    last_submit_ns: Option<u64>,
    now_ns: u64,
) -> bool {
    awaiting_output
        && last_submit_ns
            .is_some_and(|submitted| now_ns.saturating_sub(submitted) < DFN3_BURST_WAIT_NS)
}

impl Dsp {
    fn awaiting_async_output(&self) -> bool {
        matches!(
            &self.source,
            Source::Capture(capture) if capture.pipeline.processor().awaiting_async_output()
        )
    }
    fn drain_with(&mut self, clock: &impl Clock, awaiting: impl Fn(&Self) -> bool) {
        while !should_defer_async_burst(awaiting(self), self.last_async_submit_ns, clock.now_ns())
            && self.step(clock)
        {}
    }
    fn drain(&mut self, clock: &impl Clock) {
        self.drain_with(clock, Self::awaiting_async_output);
    }
    fn run(mut self, stop: &AtomicBool, log: &Log) {
        if let Source::Capture(capture) = &self.source
            && matches!(capture.pipeline.processor(), Denoiser::Rnnoise(_))
        {
            warm_rnnoise_thread();
        }
        Schedule::dsp(log).enter();
        let clock = MachClock::new();
        while !stop.load(Ordering::Relaxed) {
            self.drain(&clock);
            thread::sleep(DSP_POLL);
        }
    }
    /// Deadlines that the denoiser missed for this frame, and restarts. A new route resets
    /// it, and what it misses until a fresh model has taken over is no fault.
    fn denoiser_trouble(&mut self, route_gen: u32, health: Option<DenoiserHealth>) -> (u64, u64) {
        let seen = health.map_or((0, 0), |h| (h.missed_deadlines, h.worker_restarts));
        let old = std::mem::replace(&mut self.denoiser_seen, seen);
        let (generation, frames) = &mut self.settled;
        if *generation != route_gen {
            (*generation, *frames) = (route_gen, 0);
        }
        *frames = frames.saturating_add(1);
        if *frames <= SETTLING {
            return (0, 0);
        }
        (seen.0.saturating_sub(old.0), seen.1.saturating_sub(old.1))
    }
    /// Process one frame. Returns false when none is due.
    fn step(&mut self, clock: &impl Clock) -> bool {
        let start = Instant::now();
        let route = self.routing.load();
        let route_gen = route.route_gen;
        // Read after the route, so that audio from before a change is always older.
        let now_ns = clock.now_ns();
        self.shared.set_route_gen(route_gen, now_ns);
        let (next, limiting, health) = match &mut self.source {
            Source::Tone(tone) => (
                tone.read(route_gen, now_ns).map(|f| {
                    let ns = f.host_ns;
                    (
                        f,
                        FrameStamps {
                            captured_ns: ns,
                            state_epoch_ns: ns,
                        },
                    )
                }),
                false,
                None,
            ),
            Source::Capture(capture) => {
                let next = capture.read(now_ns, route.effective_target);
                let limiting = capture.pipeline.limiter().is_active();
                let health = capture.pipeline.processor().health();
                (next, limiting, Some(health))
            }
        };
        let Some((frame, stamps)) = next else {
            return false;
        };
        if matches!(self.source, Source::Capture(_)) {
            self.last_async_submit_ns = Some(now_ns);
        }
        self.live.output.update(&frame.pcm, limiting);
        let mic_gap = u64::from(frame.flags.contains(FrameFlags::SUBSTITUTED_SILENCE));
        let trouble = self.denoiser_trouble(frame.route_gen, health);
        let count = |losses: &Losses| losses.processed(mic_gap, trouble.0, trouble.1);
        let route = self.routing.load();
        if route.route_gen == frame.route_gen {
            if let Some(local) = &mut self.local_output
                && local_is_active(local.mode, local.local_slot, route)
            {
                let losses = &local.handoff.losses;
                count(losses);
                let frame = LocalFrame {
                    route_gen: frame.route_gen,
                    samples: frame.pcm,
                };
                if local.ring.push(frame).is_err() {
                    losses.ring_full();
                }
            }
            if let Some(target) = route.effective_target
                && let Some(output) = self.outputs.iter_mut().find(|o| o.remote.slot == target)
            {
                let mut samples = [0; BLOCK];
                self.dither.process(&frame.pcm, &mut samples);
                let losses = &output.remote.losses;
                count(losses);
                let pcm = Pcm {
                    route_gen: frame.route_gen,
                    captured_ns: stamps.captured_ns,
                    state_epoch_ns: stamps.state_epoch_ns,
                    timestamp: frame.seq * BLOCK as u64,
                    samples,
                };
                // Stale audio is useless to a remote that is offline or too slow.
                if output.ring.push(pcm).is_err() {
                    losses.ring_full();
                }
                output.waker.wake();
            }
        }
        let elapsed_us = start.elapsed().as_micros().min(u32::MAX as u128) as u32;
        self.live
            .dsp
            .record(elapsed_us, health, &mut self.prev_denoiser_overloads);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{
        backend::FakeClock,
        capture::{BufferRef, CaptureIo},
    };
    use crate::mic_pattern::{Blocks, CALLBACK, Timing};

    #[test]
    fn tone_is_calibrated_and_paced() {
        let mut tone = Tone::new(440);
        let mut pcm = vec![];
        for ms in 0..1000 {
            while let Some(frame) = tone.read(7, 1 + ms * 1_000_000) {
                assert_eq!((frame.route_gen, frame.seq), (7, pcm.len() as u64 / 480));
                pcm.extend(frame.pcm);
            }
        }
        assert_eq!(pcm.len(), 48_000);
        let power: f64 = pcm.iter().map(|x| f64::from(*x).powi(2)).sum();
        assert!(((power / 48_000.).sqrt() - 0.25 / 2_f64.sqrt()).abs() < 1e-4);
        let crossings = pcm.windows(2).filter(|w| w[0] < 0. && w[1] >= 0.).count();
        assert!(crossings.abs_diff(440) <= 1);
        // A long stall is not made up for.
        let mut burst = 0;
        while tone.read(7, 10_000_000_000).is_some() {
            burst += 1;
        }
        assert!(burst <= 6);
    }
    const MS: u64 = 1_000_000;
    type Remotes = Vec<(rtrb::Consumer<Pcm>, crate::net::Wakeup)>;
    /// The DSP thread's body, with remotes on slots 0 and 2.
    fn dsp() -> (Box<CaptureIo>, Dsp, Arc<Routing>, Remotes) {
        let (io, reader, shared) = capture_channel();
        let routing = Arc::new(Routing::new(false));
        let mut consumers = Vec::new();
        let outputs = [0, 2].map(|slot| {
            let (ring, consumer) = RingBuffer::new(RING);
            let (waker, wakeup) = waker().unwrap();
            consumers.push((consumer, wakeup));
            let remote = Arc::new(Remote::new(format!("r{slot}"), slot));
            Output {
                remote,
                ring,
                waker,
            }
        });
        let dsp = Dsp {
            source: Source::Capture(Box::new(
                Processed::new(reader, Settings::default(), DenoiserConfig::default()).unwrap(),
            )),
            shared: Arc::clone(&shared),
            routing: Arc::clone(&routing),
            live: Arc::new(Live {
                test_tone: None,
                capture: Mutex::default(),
                shared,
                output: Meter::new(),
                dsp: DspTelemetry::new(&DspConfig::default()),
                remotes: vec![],
                local: Mutex::default(),
                local_energy: LocalEnergy::default(),
                local_handoff: Arc::new(LocalHandoff::new(false)),
            }),
            outputs: outputs.into(),
            local_output: None,
            dither: Dither::new(1),
            prev_denoiser_overloads: 0,
            last_async_submit_ns: None,
            denoiser_seen: (0, 0),
            settled: (0, 0),
        };
        (io, dsp, routing, consumers)
    }
    /// Run a microphone callback with 10 ms of `level`.
    fn feed(io: &mut CaptureIo, level: f32, host_ns: u64) {
        let buffer = BufferRef {
            data: &[level; BLOCK],
            channels: 1,
        };
        io.capture(&[buffer], host_ns);
    }
    #[test]
    fn a_full_ring_is_counted_and_is_a_fault_only_of_a_connected_remote() {
        let (mut io, mut dsp, routing, consumers) = dsp();
        let clock = FakeClock::default();
        clock.advance_ns(1000 * MS);
        routing.publish(Some(0), None, false, true);
        dsp.step(&clock);
        let remote = Arc::clone(&dsp.outputs[0].remote);
        let mut capture = |frames| {
            for _ in 0..frames {
                feed(&mut io, 0.1, clock.now_ns());
                clock.advance_ns(10 * MS);
                while dsp.step(&clock) {}
            }
            let totals = remote.losses.totals();
            (
                totals.count(Count::OfflineDrops),
                totals.count(Count::RingDrops),
            )
        };
        assert_eq!(capture(RING), (0, 0));
        assert_eq!(capture(3), (3, 0));
        remote.losses.set_open(true);
        assert_eq!(capture(2), (3, 2));
        drop(consumers);
    }
    #[test]
    fn a_silent_microphone_is_a_dropout_only_of_a_connected_remote() {
        let (_io, mut dsp, routing, _consumers) = dsp();
        let clock = FakeClock::default();
        clock.advance_ns(1000 * MS);
        routing.publish(Some(0), None, false, true);
        let losses = Arc::clone(&dsp.outputs[0].remote.losses);
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&lines);
        let mut monitor = Monitor::new(Arc::new(move |line| lock(&log).push(line.to_owned())));
        monitor.watch("ska", false, Arc::clone(&losses));
        // Away, connected, and away again. The microphone delivers nothing at all.
        for (open, reported) in [(false, 0), (true, 1), (false, 1)] {
            losses.set_open(open);
            for _ in 0..50 {
                clock.advance_ns(10 * MS);
                while dsp.step(&clock) {}
            }
            let now = SystemTime::now();
            monitor.tick(now, dropouts::INTERVAL, None).unwrap();
            let written = lock(&lines).clone();
            assert_eq!(written.len(), reported, "{written:?}");
            assert_eq!(losses.recent.json(now)["intervals"], reported);
        }
        assert!(losses.totals().count(Count::MicGaps) > 0);
    }
    #[test]
    fn the_denoiser_is_blamed_only_after_the_route_has_settled() {
        let (_io, mut dsp, _, _consumers) = dsp();
        let mut missed = 0;
        let mut frame = |generation, misses| {
            missed += misses;
            let health = DenoiserHealth {
                missed_deadlines: missed,
                worker_restarts: missed / 3,
                ..DenoiserHealth::default()
            };
            dsp.denoiser_trouble(generation, Some(health))
        };
        for generation in [1, 2] {
            for _ in 0..SETTLING {
                assert_eq!(frame(generation, 3), (0, 0));
            }
            assert_eq!(frame(generation, 0), (0, 0));
            assert_eq!(frame(generation, 3), (3, 1));
        }
    }
    /// Drives the DSP thread's body against a microphone callback that runs late.
    #[test]
    fn a_delayed_callback_cannot_reach_the_next_route() {
        let (mut io, mut dsp, routing, mut consumers) = dsp();
        let mut feed = |level, host_ns| feed(&mut io, level, host_ns);
        let clock = FakeClock::default();
        clock.advance_ns(1000 * MS);
        routing.publish(Some(0), None, false, true);
        dsp.step(&clock);
        clock.advance_ns(10 * MS);
        feed(0.5, 1000 * MS);
        while dsp.step(&clock) {}
        let old = consumers[0].0.pop().unwrap();
        // The first samples out were captured before the frame's own time.
        let held = 1000 * MS - old.captured_ns;
        assert!(held > 0 && held < 10 * MS, "{held}");

        // The route moves at 1010 ms, and the DSP thread notices at once. The callback for
        // the 10 ms before that runs only now.
        routing.publish(Some(2), None, false, true);
        dsp.step(&clock);
        feed(0.5, 1000 * MS);
        clock.advance_ns(10 * MS);
        feed(-0.25, 1010 * MS);
        while dsp.step(&clock) {}
        let mut samples = Vec::new();
        while let Ok(pcm) = consumers[1].0.pop() {
            samples.extend(pcm.samples);
        }
        assert!(samples.iter().all(|x| *x < 100), "the old route leaked");
        assert!(samples.iter().any(|x| *x < -8000));
        assert!(consumers[0].0.pop().is_err());
    }
    /// A sink reconnects while the microphone is interrupted. The limiter still held the
    /// last 5 ms from before that when the sink became ready.
    #[test]
    fn a_reconnected_sink_never_hears_audio_from_before_it_was_ready() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Gap {
            /// Silence stands in for the missing audio.
            Silence,
            /// The stream restarts before the DSP thread notices that it had stopped.
            Restart,
            /// Nothing but the capture times shows that audio is missing.
            Unmarked,
        }
        for gap in [Gap::Silence, Gap::Restart, Gap::Unmarked] {
            let (mut io, mut dsp, routing, mut consumers) = dsp();
            let clock = FakeClock::default();
            clock.advance_ns(1000 * MS);
            routing.publish(Some(0), None, false, true);
            dsp.step(&clock);
            clock.advance_ns(10 * MS);
            feed(&mut io, 0.5, 1000 * MS);
            while dsp.step(&clock) {}
            assert!(consumers[0].0.pop().unwrap().samples[BLOCK - 1] > 16_000);

            let ready_ns = 1012 * MS;
            if gap == Gap::Silence {
                clock.advance_ns(10 * MS);
                while dsp.step(&clock) {}
                assert_eq!(consumers[0].0.slots(), 1, "no silence was substituted");
            } else {
                clock.advance_ns(20 * MS);
            }
            if gap == Gap::Restart {
                io.begin_epoch();
            }
            for n in 0..3 {
                feed(&mut io, -0.25, (1020 + n * 10) * MS);
                clock.advance_ns(10 * MS);
                while dsp.step(&clock) {}
            }
            // What the transport of the new connection lets through.
            let mut heard = Vec::new();
            while let Ok(pcm) = consumers[0].0.pop() {
                // A marked gap clears what was held back, whoever is listening.
                let clean = pcm.samples.iter().all(|x| *x < 100);
                assert!(clean || gap == Gap::Unmarked, "{gap:?}: old audio kept");
                if crate::transport::live(pcm.captured_ns, ready_ns, clock.now_ns()) {
                    heard.extend(pcm.samples);
                }
            }
            assert!(heard.iter().all(|x| *x < 100), "{gap:?}: old audio leaked");
            assert!(heard.iter().any(|x| *x < -8000), "{gap:?}: no new audio");
        }
    }
    #[test]
    fn second_router_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("router.lock");
        let held = acquire(&path).unwrap();
        assert_eq!(
            acquire(&path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
        // A process that another test is spawning right now may hold a copy of the
        // descriptor until it executes.
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Err(e) = acquire(&path) {
            assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
            assert!(Instant::now() < deadline, "the lock was never released");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn local_mode_gating_rules() {
        let routing = Routing::new(false);
        // Active on local slot 1.
        routing.publish(Some(1), None, false, true);
        let on_local = routing.load();
        assert!(local_is_active(LocalMode::Follow, Some(1), on_local));
        assert!(local_is_active(LocalMode::Always, Some(1), on_local));
        assert!(!local_is_active(LocalMode::Off, Some(1), on_local));

        // Active on remote slot 0.
        routing.publish(Some(0), None, false, true);
        let on_remote = routing.load();
        assert!(!local_is_active(LocalMode::Follow, Some(1), on_remote));
        assert!(local_is_active(LocalMode::Always, Some(1), on_remote));
        assert!(!local_is_active(LocalMode::Off, Some(1), on_remote));

        // Muted -> inactive in all modes.
        routing.publish(Some(1), None, true, false);
        let muted = routing.load();
        assert!(!local_is_active(LocalMode::Follow, Some(1), muted));
        assert!(!local_is_active(LocalMode::Always, Some(1), muted));
        assert!(!local_is_active(LocalMode::Off, Some(1), muted));
    }

    #[test]
    fn local_pump_core_fences_immediately_on_mute_route_change_and_shutdown() {
        let (mut writer, reader) = omnimic_ring::heap_ring_for_test(7);
        let (mut prod, mut cons) = RingBuffer::new(RING);
        let routing = Routing::new(false);
        routing.publish(Some(1), None, false, true);
        let route = routing.load();
        let mut core = LocalPumpCore::new(LocalMode::Follow, Some(1), 0);
        let handoff = LocalHandoff::new(true);
        let energy = LocalEnergy::default();

        // Push enough f32 frames that no silence comes first, and step: audio should flow
        // through Resampler into RingWriter.
        for _ in 0..LOCAL_START_SAMPLES.div_ceil(BLOCK) {
            prod.push(LocalFrame {
                route_gen: route.route_gen,
                samples: [0.25_f32; BLOCK],
            })
            .unwrap();
        }
        assert!(core.step(
            &mut cons,
            &mut writer,
            route,
            &routing,
            &[],
            &handoff,
            1_000,
            1_000_000,
            Some(&energy),
        ));
        assert_eq!(reader.fence(), (route.route_gen, true));
        assert!(writer.write_pos() >= LOCAL_BLOCK as u64);
        let (power, samples) = energy.snapshot();
        assert!(samples >= LOCAL_BLOCK as u64 && power > 0.0);

        // Mute -> immediately sets active = false and bumps fence_pos + fence.
        routing.publish(Some(1), None, true, false);
        let muted = routing.load();
        assert!(!core.step(
            &mut cons,
            &mut writer,
            muted,
            &routing,
            &[],
            &handoff,
            1_010,
            2_000_000,
            Some(&energy),
        ));
        assert_eq!(reader.fence(), (muted.route_gen, false));

        // Shutdown -> bumps generation with active = false.
        core.shutdown(&mut writer, &handoff);
        let (gen_after, active_after) = reader.fence();
        assert!(!active_after && gen_after > muted.route_gen);
    }

    #[test]
    fn local_handoff_waits_for_remote_silence_or_lease_in_both_directions() {
        use crate::transport::SILENCE_LEASE_MS;

        let (mut writer, reader) = omnimic_ring::heap_ring_for_test(9);
        let (mut prod, mut cons) = RingBuffer::new(RING);
        let routing = Routing::new(false);
        let remote = Arc::new(Remote::new("ska".into(), 0));
        let remotes = vec![Arc::clone(&remote)];
        let handoff = LocalHandoff::new(true);
        let mut core = LocalPumpCore::new(LocalMode::Follow, Some(1), 0);

        // 1. Remote -> Local: remote recently sent audio at t=1000 and has not confirmed silence.
        remote.record_audio_for_test(1_000);
        routing.publish(Some(1), None, false, true);
        let to_local = routing.load();
        prod.push(LocalFrame {
            route_gen: to_local.route_gen,
            samples: [0.2_f32; BLOCK],
        })
        .unwrap();
        // Before silence ack and before `SILENCE_LEASE_MS` lease -> local must stay fenced (Waiting).
        assert!(!core.step(
            &mut cons,
            &mut writer,
            to_local,
            &routing,
            &remotes,
            &handoff,
            1_000 + SILENCE_LEASE_MS - 1,
            1_000_000,
            None,
        ));
        assert_eq!(reader.fence(), (to_local.route_gen - 1, false));

        // Remote confirms silence for this generation -> local activates immediately.
        remote.confirm_silence_for_test(to_local.route_gen);
        for _ in 0..2 {
            prod.push(LocalFrame {
                route_gen: to_local.route_gen,
                samples: [0.2_f32; BLOCK],
            })
            .unwrap();
        }
        assert!(core.step(
            &mut cons,
            &mut writer,
            to_local,
            &routing,
            &remotes,
            &handoff,
            1_050,
            2_000_000,
            None,
        ));
        assert_eq!(reader.fence(), (to_local.route_gen, true));

        // 2. Local -> Remote: route moves back to remote slot 0.
        // Before LocalPumpCore steps to fence the new generation, remote MUST wait.
        routing.publish(Some(0), None, false, true);
        let to_remote = routing.load();
        assert!(!handoff.silenced(to_remote.route_gen, 1_050 + SILENCE_LEASE_MS - 1));
        // Lease expiry releases the remote even if local were stuck.
        assert!(handoff.silenced(to_remote.route_gen, 1_050 + SILENCE_LEASE_MS));

        // Once LocalPumpCore steps on the new route_gen, it fences and unblocks remote immediately.
        assert!(!core.step(
            &mut cons,
            &mut writer,
            to_remote,
            &routing,
            &remotes,
            &handoff,
            1_060,
            3_000_000,
            None,
        ));
        assert_eq!(reader.fence(), (to_remote.route_gen, false));
        assert!(handoff.silenced(to_remote.route_gen, 1_060));

        // 3. Remote -> Local lease expiry without ack:
        remote.record_audio_for_test(2_000);
        routing.publish(Some(1), None, false, true);
        let to_local_2 = routing.load();
        assert!(!core.step(
            &mut cons,
            &mut writer,
            to_local_2,
            &routing,
            &remotes,
            &handoff,
            2_000 + SILENCE_LEASE_MS - 1,
            4_000_000,
            None,
        ));
        assert!(core.step(
            &mut cons,
            &mut writer,
            to_local_2,
            &routing,
            &remotes,
            &handoff,
            2_000 + SILENCE_LEASE_MS,
            5_000_000,
            None,
        ));
        assert_eq!(reader.fence(), (to_local_2.route_gen, true));
    }

    #[test]
    fn local_detach_reattach_preserves_handoff_wait() {
        use crate::transport::SILENCE_LEASE_MS;

        let (mut writer1, reader1) = omnimic_ring::heap_ring_for_test(11);
        let (mut prod, mut cons) = RingBuffer::new(RING);
        let routing = Routing::new(false);
        let handoff = LocalHandoff::new(true);

        // Activate local on slot 1 and play audio.
        routing.publish(Some(1), None, false, true);
        let gen1 = routing.load();
        let mut core = LocalPumpCore::new(LocalMode::Follow, Some(1), 0);
        for _ in 0..2 {
            prod.push(LocalFrame {
                route_gen: gen1.route_gen,
                samples: [0.25_f32; BLOCK],
            })
            .unwrap();
        }
        assert!(core.step(
            &mut cons,
            &mut writer1,
            gen1,
            &routing,
            &[],
            &handoff,
            1_000,
            1_000_000,
            None,
        ));
        assert_eq!(reader1.fence(), (gen1.route_gen, true));

        // Temporary driver detach: must fence ONLY gen1 (never u32::MAX!).
        core.detach(&mut writer1, &handoff, gen1.route_gen);
        assert_eq!(reader1.fence(), (gen1.route_gen, false));

        // Driver reattaches with a fresh RingWriter and LocalPumpCore, and plays audio.
        let (mut writer2, reader2) = omnimic_ring::heap_ring_for_test(12);
        let mut core2 = LocalPumpCore::new(LocalMode::Follow, Some(1), gen1.route_gen);
        for _ in 0..2 {
            prod.push(LocalFrame {
                route_gen: gen1.route_gen,
                samples: [0.3_f32; BLOCK],
            })
            .unwrap();
        }
        assert!(core2.step(
            &mut cons,
            &mut writer2,
            gen1,
            &routing,
            &[],
            &handoff,
            2_000,
            2_000_000,
            None,
        ));
        assert_eq!(reader2.fence(), (gen1.route_gen, true));

        // Route switches to remote slot 0: remote MUST wait until local fences the new gen.
        routing.publish(Some(0), None, false, true);
        let to_remote = routing.load();
        assert!(
            !handoff.silenced(to_remote.route_gen, 2_000 + SILENCE_LEASE_MS - 1),
            "temporary detach must not permanently disable local-to-remote handoff"
        );

        // Stepping on the new route fences local and unblocks remote immediately.
        assert!(!core2.step(
            &mut cons,
            &mut writer2,
            to_remote,
            &routing,
            &[],
            &handoff,
            2_010,
            3_000_000,
            None,
        ));
        assert_eq!(reader2.fence(), (to_remote.route_gen, false));
        assert!(handoff.silenced(to_remote.route_gen, 2_010));
    }

    #[test]
    fn local_pump_aborts_ring_commit_on_concurrent_route_change_after_note_audio() {
        let (mut writer, reader) = omnimic_ring::heap_ring_for_test(13);
        let (mut prod, mut cons) = RingBuffer::new(RING);
        let routing = Routing::new(false);
        let handoff = LocalHandoff::new(true);

        // Prime local on slot 1.
        routing.publish(Some(1), None, false, true);
        let snap = routing.load();
        let mut core = LocalPumpCore::new(LocalMode::Follow, Some(1), 0);
        for _ in 0..2 {
            prod.push(LocalFrame {
                route_gen: snap.route_gen,
                samples: [0.25_f32; BLOCK],
            })
            .unwrap();
        }
        let pos_before = writer.write_pos();

        // Simulate a concurrent route change to remote slot 0 occurring between loading `snap`
        // and committing samples into the ring after `note_audio`.
        routing.publish(Some(0), None, false, true);
        let newer = routing.load();
        assert!(newer.route_gen > snap.route_gen);

        let active = core.step(
            &mut cons,
            &mut writer,
            snap,
            &routing,
            &[],
            &handoff,
            5_000,
            5_000_000,
            None,
        );

        // Must immediately fence inactive at `newer.route_gen`, acknowledge silence, return
        // `false`, and commit NO stale samples into the ring.
        assert!(!active);
        assert_eq!(reader.fence(), (newer.route_gen, false));
        assert!(handoff.silenced(newer.route_gen, 5_000));
        assert_eq!(writer.write_pos(), pos_before);
    }

    /// The Studio's own microphone with the blocks of [`Blocks`], and a pump that steps every
    /// 5 ms.
    struct LocalBench {
        core: LocalPumpCore,
        writer: RingWriter,
        producer: Producer<LocalFrame>,
        consumer: Consumer<LocalFrame>,
        routing: Routing,
        handoff: LocalHandoff,
        energy: LocalEnergy,
        /// Of the pump's steps.
        now_us: u64,
        blocks: Blocks,
        /// When the next block arrives, and the route on which it was recorded.
        arrival_us: u64,
        recorded: Snapshot,
        /// Blocks do not arrive at all.
        lost: bool,
        amplitude: f32,
    }
    /// How much slower than the Studio's clock a microphone's may be. Usual crystals are good to
    /// 50 ppm.
    const SLOW_PPM: u64 = 50;
    /// How a stretch of `LocalBench` went.
    #[derive(Default)]
    struct Stretch {
        /// From the arrival of the first block for this route to the end of the first step
        /// that played some of it.
        onset_us: Option<u64>,
        loudest: f64,
        fullest: usize,
        /// The queue before each step that played, summed up.
        levels: usize,
        steps: usize,
    }
    impl Stretch {
        fn mean_level(&self) -> usize {
            self.levels / self.steps
        }
    }
    impl LocalBench {
        const LOCAL: Option<u8> = Some(1);
        const REMOTE: Option<u8> = Some(0);
        /// `phase_us` is when the pump first steps.
        fn new(phase_us: u64, timing: Timing) -> Self {
            let (producer, consumer) = RingBuffer::new(RING);
            let routing = Routing::new(false);
            let recorded = routing.load();
            Self {
                core: LocalPumpCore::new(LocalMode::Follow, Self::LOCAL, recorded.route_gen),
                writer: omnimic_ring::heap_ring_for_test(17).0,
                producer,
                consumer,
                routing,
                handoff: LocalHandoff::new(true),
                energy: LocalEnergy::default(),
                now_us: phase_us,
                blocks: Blocks::new(timing),
                arrival_us: 0,
                recorded,
                lost: false,
                amplitude: 0.1,
            }
        }
        fn next_block(&mut self) {
            self.arrival_us = self.blocks.next().unwrap();
            self.recorded = self.routing.load();
        }
        fn route(&mut self, target: Option<u8>, muted: bool) {
            self.routing.publish(target, None, muted, !muted);
            // A block of the old route leaves the DSP thread at the last moment.
            self.arrival_us = self.now_us;
            self.blocks.reroute(self.now_us);
        }
        fn run(&mut self, us: u64) -> Stretch {
            let route = self.routing.load();
            let mut stretch = Stretch::default();
            let mut first = None;
            let end = self.now_us + us;
            while self.now_us < end {
                while self.arrival_us <= self.now_us {
                    if !self.lost && local_is_active(LocalMode::Follow, Self::LOCAL, self.recorded)
                    {
                        if self.recorded.route_gen == route.route_gen {
                            first.get_or_insert(self.arrival_us);
                        }
                        let frame = LocalFrame {
                            route_gen: self.recorded.route_gen,
                            samples: [self.amplitude; BLOCK],
                        };
                        self.producer.push(frame).ok().unwrap();
                    }
                    self.next_block();
                }
                let before = self.energy.snapshot().0;
                self.core.step(
                    &mut self.consumer,
                    &mut self.writer,
                    route,
                    &self.routing,
                    &[],
                    &self.handoff,
                    self.now_us / 1000,
                    self.now_us * 1000,
                    Some(&self.energy),
                );
                self.now_us += LOCAL_PERIOD_NS / 1000;
                let power = self.energy.snapshot().0 - before;
                stretch.loudest = stretch.loudest.max(power);
                if power > 0.
                    && let Some(first) = first
                {
                    stretch.onset_us.get_or_insert(self.now_us - first);
                }
                if self.core.primed {
                    let level = self.core.fifo_len + LOCAL_BLOCK;
                    stretch.fullest = stretch.fullest.max(level);
                    stretch.levels += level;
                    stretch.steps += 1;
                }
            }
            stretch
        }
        /// Trims and underruns so far.
        fn losses(&self) -> (u64, u64) {
            let totals = self.handoff.losses.totals();
            let n = |count| totals.count(count);
            (n(Count::LocalTrims), n(Count::LocalUnderruns))
        }
        /// More than one step can have of audio at `amplitude`, but less than at its double.
        fn power_limit(amplitude: f32) -> f64 {
            2. * LOCAL_BLOCK as f64 * f64::from(amplitude).powi(2)
        }
    }

    /// All phases between the microphone's callbacks, the DSP thread and the pump. A callback
    /// comes every 32/3 ms and the pump steps every 5 ms, so their phases return in steps of
    /// 1/3 ms. Every callback moves on by one more of them.
    fn local_patterns(slow_ppm: u64) -> Vec<(u64, Timing)> {
        let phases = (0..333)
            .step_by(111)
            .flat_map(|p| [(p, 0), (p, 350), (p, 700)]);
        let timings = |(phase, poll)| {
            [(0, 0), (2_000, 8_000), (4_000, 0), (4_000, 4_000)].map(|(jitter, inference)| {
                let timing = Timing {
                    poll,
                    jitter,
                    inference,
                    slow_ppm,
                };
                (phase, timing)
            })
        };
        phases.flat_map(timings).collect()
    }
    /// Run `check` for all of `cases`, on a few threads because there is much to simulate.
    fn for_all<T: Sync>(cases: &[T], check: impl Fn(&T) + Sync) {
        thread::scope(|scope| {
            for part in cases.chunks(cases.len().div_ceil(8)) {
                let check = &check;
                scope.spawn(move || part.iter().for_each(check));
            }
        });
    }

    /// [`Blocks`] claims to do what the capture callback and the DSP thread do.
    #[test]
    fn blocks_leave_the_dsp_thread_as_simulated() {
        // None of these looks falls exactly between two samples, where rounding would decide.
        for (poll, inference) in [(10, 0), (350, 4_000), (700, 8_000)] {
            let (mut io, mut dsp, routing, _consumers) = dsp();
            let (ring, mut consumer) = RingBuffer::new(RING);
            let handoff = Arc::new(LocalHandoff::new(true));
            handoff.losses.set_open(true);
            dsp.local_output = Some(LocalShmOutput {
                local_slot: LocalBench::LOCAL,
                mode: LocalMode::Follow,
                ring,
                handoff: Arc::clone(&handoff),
            });
            io.begin_epoch();
            dsp.shared.set_running(true);
            let clock = FakeClock::default();
            let mut blocks = Blocks::new(Timing {
                poll,
                jitter: 0,
                inference,
                slow_ppm: 0,
            });
            let buffer = [0.25; CALLBACK];
            let recorded_ns = |callbacks: u64| callbacks * CALLBACK as u64 * 1_000_000 / 48;
            let mut callbacks = 0;
            let mut look = |now_us: u64| {
                clock.advance_ns(now_us * 1000 - clock.now_ns());
                while recorded_ns(callbacks + 1) <= clock.now_ns() {
                    let buffer = BufferRef {
                        data: &buffer,
                        channels: 1,
                    };
                    io.capture(&[buffer], recorded_ns(callbacks));
                    callbacks += 1;
                }
                dsp.drain_with(&clock, |dsp| {
                    dsp.last_async_submit_ns
                        .is_some_and(|at| clock.now_ns() - at < inference * 1000)
                });
            };
            for change in 0..60 {
                let from = poll + 1_000 + change * 251_000;
                // Looks at the old route, and then the change.
                look(from - 1_000);
                routing.publish(LocalBench::LOCAL, None, false, true);
                blocks.reroute(from - 999);
                let route_gen = routing.load().route_gen;
                for ms in 0..250 {
                    let now = from + ms * 1000;
                    look(now);
                    while let Ok(frame) = consumer.pop() {
                        // Silence stands in for audio that belongs to the old route.
                        if frame.route_gen == route_gen && frame.samples != [0.; BLOCK] {
                            assert_eq!(blocks.next(), Some(now), "{poll}, change {change}");
                        }
                    }
                }
            }
            let gaps = handoff.losses.totals().count(Count::MicGaps);
            assert_eq!(gaps, 0, "poll {poll}");
        }
    }

    #[test]
    fn a_new_route_starts_the_local_microphone_without_gaps() {
        for_all(&local_patterns(0), |(phase, timing)| {
            let mut bench = LocalBench::new(*phase, *timing);
            // The first route, a change to a remote and back, and a mute.
            for (away, muted) in [(None, false), (LocalBench::REMOTE, false), (None, true)] {
                bench.route(away, muted);
                // Always at another moment between two callbacks.
                assert_eq!(bench.run(503_000 + 7 * phase).loudest, 0.);
                bench.route(LocalBench::LOCAL, false);
                let start = bench.run(30_000_000);
                let case = format!("phase {phase}, {timing:?}, {away:?}, muted {muted}");
                assert_eq!(bench.losses(), (0, 0), "{case}");
                let onset = start.onset_us.unwrap();
                assert!(onset <= 30_000, "{case}: {onset} us");
            }
        });
    }

    /// A route may change at any moment. The first block may be the most punctual one, or the
    /// latest.
    #[test]
    fn the_local_microphone_starts_without_gaps_at_any_moment() {
        for_all(&local_patterns(0), |(phase, timing)| {
            let mut bench = LocalBench::new(*phase, *timing);
            for change in 0..200 {
                bench.route(LocalBench::REMOTE, false);
                // A pump period and a prime number of microseconds.
                bench.now_us += 5_000 + 179;
                bench.run(5_000);
                bench.route(LocalBench::LOCAL, false);
                let start = bench.run(200_000);
                assert_eq!(bench.losses(), (0, 0), "{phase}, {timing:?}, {change}");
                // Some room is left below the level at which audio is cut.
                assert!(start.fullest <= 1968, "{}", start.fullest);
            }
        });
    }

    /// Drift correction takes minutes to reach the steady level, so begin there.
    #[test]
    fn the_steady_level_of_the_local_queue_is_enough() {
        let phases = (0..333).step_by(30);
        let polls = |phase| (0..1000).step_by(90).map(move |poll| (phase, poll));
        let cases: Vec<_> = phases.flat_map(polls).collect();
        for_all(&cases, |(phase, poll)| {
            // With this timing blocks come most unevenly.
            let timing = &Timing {
                poll: *poll,
                jitter: 4_000,
                inference: 0,
                slow_ppm: SLOW_PPM,
            };
            let mut bench = LocalBench::new(*phase, *timing);
            bench.route(LocalBench::LOCAL, false);
            let level = bench.run(1_600_000).mean_level();
            // The correction needs an error of two samples for each ppm.
            let steady = LOCAL_TARGET_SAMPLES - 2 * SLOW_PPM as usize;
            let excess = level.saturating_sub(steady);
            while bench.core.fifo_len < excess {
                bench.run(LOCAL_PERIOD_NS / 1000);
            }
            bench.core.fifo_len -= excess;
            let level = bench.run(30_000_000).mean_level();
            let case = format!("phase {phase}, {timing:?}");
            assert!(level.abs_diff(steady) <= 24, "{case}: {level}");
            assert_eq!(bench.losses(), (0, 0), "{case}");
        });
    }

    /// A start that needs no gaps must not be paid for with latency that stays.
    #[test]
    fn the_local_queue_settles_at_its_target() {
        for_all(&local_patterns(0)[1..4], |(phase, timing)| {
            let mut bench = LocalBench::new(*phase, *timing);
            bench.route(LocalBench::LOCAL, false);
            bench.run(240_000_000);
            let settled = bench.run(10_000_000).mean_level();
            assert!(settled.abs_diff(LOCAL_TARGET_SAMPLES) <= 24, "{settled}");
            assert_eq!(bench.losses(), (0, 0));
        });
    }

    #[test]
    fn lost_blocks_cost_the_local_microphone_one_counted_gap() {
        for_all(&local_patterns(0), |(phase, timing)| {
            let mut bench = LocalBench::new(*phase, *timing);
            bench.route(LocalBench::LOCAL, false);
            bench.run(2_000_000);
            bench.lost = true;
            bench.run(60_000);
            bench.lost = false;
            bench.run(10_000_000);
            assert_eq!(bench.losses(), (0, 1), "phase {phase}, {timing:?}");
        });
    }

    #[test]
    fn the_local_microphone_starts_without_audio_from_before() {
        const LOUD: f32 = 0.8;
        const QUIET: f32 = 0.1;
        for (phase, timing) in local_patterns(0) {
            let changes: [fn(&mut LocalBench); 3] = [
                // The slot stays, but it is another route.
                |b| {
                    b.route(LocalBench::REMOTE, false);
                    b.route(LocalBench::LOCAL, false);
                },
                |b| {
                    b.route(LocalBench::LOCAL, true);
                    assert_eq!(b.run(5_000).loudest, 0.);
                    b.route(LocalBench::LOCAL, false);
                },
                |b| {
                    let generation = b.routing.load().route_gen;
                    b.core.detach(&mut b.writer, &b.handoff, generation);
                    // As `run_local_shm` does before it attaches again.
                    while b.consumer.pop().is_ok() {}
                },
            ];
            for change in changes {
                let mut bench = LocalBench::new(phase, timing);
                bench.route(LocalBench::LOCAL, false);
                bench.amplitude = LOUD;
                let loud = bench.run(500_000).loudest;
                assert!(loud > LocalBench::power_limit(QUIET));
                assert!(bench.core.fifo_len > 0);
                change(&mut bench);
                bench.amplitude = QUIET;
                let quiet = bench.run(500_000);
                assert!(quiet.onset_us.is_some());
                assert!(quiet.loudest < LocalBench::power_limit(QUIET));
                assert_eq!(bench.losses(), (0, 0));
            }
        }
    }

    #[test]
    fn orderly_sigterm_fences_active_local_ring_writer() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.slots.retain(|_, s| s.ssh.is_none());
        cfg.privacy.local_mode = LocalMode::Always;
        let log: Log = Arc::new(|_| {});
        let (writer, reader) = omnimic_ring::heap_ring_for_test(42);
        let mut options = Options::new(dir.path().into(), cfg, Some(440), Arc::clone(&log));
        options.test_local_writer = Some(writer);
        let no_mic = || Err::<HalBackend, _>(io::Error::other("unused"));

        install_signal_handlers();
        assert!(!shutdown_signaled());
        let router = Router::start(options, no_mic, log).unwrap();

        // Wait until the local-shm thread has activated the RingWriter and pumped audio.
        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while !reader.fence().1 {
            assert!(
                Instant::now() < ready_deadline,
                "local-shm never activated RingWriter"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let (active_gen, active_before) = reader.fence();
        assert!(active_before);

        // Send a real SIGTERM to this process while `wait_for_shutdown()` is blocking.
        let started = Instant::now();
        let waiter = thread::spawn(move || {
            let res = router.wait_for_shutdown();
            drop(router);
            res
        });
        thread::sleep(Duration::from_millis(30));
        // SAFETY: `install_signal_handlers()` installed an async-signal-safe SIGTERM handler.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        waiter.join().unwrap().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "SIGTERM shutdown took too long: {:?}",
            started.elapsed()
        );
        assert!(shutdown_signaled());

        // Verify Drop fenced the active RingWriter cleanly.
        let (fenced_gen, active_after) = reader.fence();
        assert!(!active_after, "expected RingWriter to be fenced inactive");
        assert!(
            fenced_gen > active_gen,
            "expected fence generation {fenced_gen} > {active_gen}"
        );
    }

    #[test]
    fn timestamp_fifo_propagates_oldest_sample_across_multihop_gaps() {
        // DFN3 = 4 * 480 + 240 = 2160 frames = 45 ms (5 hops).
        let delay_frames = 4 * BLOCK + 240;
        let mut fifo = TimestampFifo::new(delay_frames, false);
        assert!(fifo.window == 6 && TIMESTAMP_FIFO_CAP >= 11);

        // Frame 0 at 1000 ms, then an unmarked 20 ms gap before frame 1 at 1020 ms.
        fifo.push(1000 * MS);
        assert_eq!(fifo.oldest_contributing(1000 * MS), 955 * MS);
        for (i, t) in [1020, 1030, 1040, 1050].into_iter().enumerate() {
            fifo.push(t * MS);
            let got = fifo.oldest_contributing(t * MS);
            // Oldest contributing sample is still bounded by frame 0 (1000 ms).
            assert!(got <= 1000 * MS, "step {i}: {got}");
        }
        // Frame 5 at 1060 ms still carries the trailing 5 ms of frame 0 (1005..1010 ms).
        fifo.push(1060 * MS);
        assert_eq!(fifo.oldest_contributing(1060 * MS), 1005 * MS);
        // Frame 6 at 1070 ms starts at frame 1's trailing 5 ms (1025..1030 ms).
        fifo.push(1070 * MS);
        assert_eq!(fifo.oldest_contributing(1070 * MS), 1025 * MS);

        // Verify >= 10 hops (100 ms) capacity without truncation.
        let ten_hop_frames = 10 * BLOCK;
        let mut big = TimestampFifo::new(ten_hop_frames, false);
        assert_eq!(big.window, 11);
        big.push(1000 * MS);
        for n in 1..=10 {
            let t = (1020 + (n - 1) * 10) * MS;
            big.push(t);
        }
        assert_eq!(big.oldest_contributing(1110 * MS), 1000 * MS);
    }

    #[test]
    fn processed_propagates_prepare_error_instead_of_falling_back() {
        let (_io, reader, _shared) = capture_channel();
        let bad = DenoiserConfig {
            kind: crate::denoise::DenoiserKind::Dfn3,
            mix: 2.0,
            ..Default::default()
        };
        assert!(Processed::new(reader, Settings::default(), bad).is_err());
    }

    #[test]
    fn dsp_telemetry_computes_percentiles_and_tracks_overloads_and_faults() {
        let dsp_cfg = DspConfig {
            denoiser: DenoiserKind::Dfn3,
            attenuation_limit_db: Some(12.0),
            mix: 0.8,
            ..Default::default()
        };
        let telemetry = DspTelemetry::new(&dsp_cfg);
        let mut prev_overloads = 0;

        for us in 1..=200_u32 {
            telemetry.record(us * 10, None, &mut prev_overloads);
        }
        let s = telemetry.snapshot();
        assert_eq!(s.denoiser, DenoiserKind::Dfn3);
        assert_eq!(s.attenuation_limit_db, Some(12.0));
        assert_eq!(s.mix, 0.8);
        assert_eq!(
            (s.dsp_us_p50, s.dsp_us_p95, s.dsp_us_max),
            (1000, 1900, 2000)
        );
        assert_eq!(s.dsp_overloads, 0);
        assert!(!s.denoiser_fault);

        // Exceeding 8_000 us increments dsp_overloads.
        telemetry.record(8_500, None, &mut prev_overloads);
        assert_eq!(telemetry.snapshot().dsp_overloads, 1);

        // Denoiser health reports missed deadline, overload, and fault.
        telemetry.record(
            500,
            Some(DenoiserHealth {
                missed_deadlines: 3,
                overloads: 2,
                worker_restarts: 1,
                faulted: true,
            }),
            &mut prev_overloads,
        );
        let s2 = telemetry.snapshot();
        assert_eq!(s2.dsp_overloads, 3);
        assert_eq!(s2.denoiser_missed_deadlines, 3);
        assert!(s2.denoiser_fault);
    }

    #[test]
    fn flagged_route_switch_does_not_double_reset() {
        for kind in [
            crate::denoise::DenoiserKind::Off,
            crate::denoise::DenoiserKind::Dfn3,
        ] {
            let (mut io, reader, shared) = capture_channel();
            let mut processed = Processed::new(
                reader,
                Settings::default(),
                DenoiserConfig {
                    kind,
                    mix: 0.0,
                    ..Default::default()
                },
            )
            .unwrap();
            let wait_worker = |p: &Processed| {
                if let Denoiser::Dfn3(worker) = p.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            };

            // Route gen 1: prime with one frame, then queue a stale gen-1 frame so
            // switching to route gen 2 drops it and flags the first gen-2 frame with DISCONTINUITY.
            shared.set_route_gen(1, 1000 * MS);
            feed(&mut io, 0.0, 1000 * MS);
            let _ = processed.read(1010 * MS, Some(0)).unwrap();
            wait_worker(&processed);
            feed(&mut io, 0.0, 1010 * MS);

            // Route gen 2 with DISCONTINUITY + impulse at sample 300.
            shared.set_route_gen(2, 1020 * MS);
            let mut impulse_block = [0.0_f32; BLOCK];
            impulse_block[300] = 0.5;
            io.capture(
                &[BufferRef {
                    data: &impulse_block,
                    channels: 1,
                }],
                1020 * MS,
            );
            let (f1, _) = processed.read(1030 * MS, Some(0)).unwrap();
            assert!(f1.flags.contains(FrameFlags::DISCONTINUITY));
            assert_eq!(processed.route_gen, Some(2));
            assert_eq!(processed.ts_fifo.len, 1);
            wait_worker(&processed);

            // Second frame on route gen 2 (unflagged): must NOT reset pipeline or ts_fifo again.
            let mut collected = Vec::new();
            collected.extend_from_slice(&f1.pcm);
            let latency = processed.pipeline.latency_frames();
            let extra_hops = latency.div_ceil(BLOCK) + 1;
            for hop in 1..=extra_hops {
                let ts = (1020 + hop as u64 * 10) * MS;
                feed(&mut io, 0.0, ts);
                let (frame, _) = processed.read(ts + 10 * MS, Some(0)).unwrap();
                if hop == 1 {
                    assert_eq!(
                        processed.ts_fifo.len, 2,
                        "{kind:?}: second unflagged frame spuriously reset ts_fifo"
                    );
                }
                collected.extend_from_slice(&frame.pcm);
                wait_worker(&processed);
            }
            let expected_idx = 300 + latency;
            assert!(
                collected[expected_idx].abs() > 0.1,
                "{kind:?}: impulse from flagged route-switch frame was wiped by a double reset (val={})",
                collected[expected_idx]
            );
            assert_eq!(processed.pipeline.processor().health().missed_deadlines, 0);
        }
    }

    #[test]
    fn dfn3_burst_drains_without_missed_deadlines() {
        let (mut io, reader, shared) = capture_channel();
        let routing = Arc::new(Routing::new(false));
        routing.publish(Some(0), None, false, true);
        let (ring, mut consumer) = RingBuffer::new(RING);
        let (waker, _wakeup) = waker().unwrap();
        let dsp_cfg = DspConfig {
            denoiser: DenoiserKind::Dfn3,
            ..Default::default()
        };
        let mut dsp = Dsp {
            source: Source::Capture(Box::new(
                Processed::new(
                    reader,
                    Settings::from(&dsp_cfg),
                    DenoiserConfig::from(&dsp_cfg),
                )
                .unwrap(),
            )),
            shared: Arc::clone(&shared),
            routing: Arc::clone(&routing),
            live: Arc::new(Live {
                test_tone: None,
                capture: Mutex::default(),
                shared: Arc::clone(&shared),
                output: Meter::new(),
                dsp: DspTelemetry::new(&dsp_cfg),
                remotes: vec![],
                local: Mutex::default(),
                local_energy: LocalEnergy::default(),
                local_handoff: Arc::new(LocalHandoff::new(false)),
            }),
            outputs: vec![Output {
                remote: Arc::new(Remote::new("ska".into(), 0)),
                ring,
                waker,
            }],
            local_output: None,
            dither: Dither::new(1),
            prev_denoiser_overloads: 0,
            last_async_submit_ns: None,
            denoiser_seen: (0, 0),
            settled: (0, 0),
        };
        let clock = MachClock::new();
        let now = clock.now_ns();
        shared.set_route_gen(routing.load().route_gen, now);
        // Publish 3 back-to-back 480-sample blocks in one burst (simulating a large CoreAudio callback).
        let burst = [0.25_f32; 3 * BLOCK];
        io.capture(
            &[BufferRef {
                data: &burst,
                channels: 1,
            }],
            now,
        );
        let mut received = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        while received < 3 && Instant::now() < deadline {
            dsp.drain(&clock);
            while consumer.pop().is_ok() {
                received += 1;
            }
            thread::sleep(DSP_POLL);
        }
        assert_eq!(received, 3);
        let snap = dsp.live.dsp.snapshot();
        assert_eq!(snap.denoiser_missed_deadlines, 0);
        assert!(!snap.denoiser_fault);
    }

    #[test]
    fn dfn3_burst_pacing_allows_8ms_completion_and_advances_on_10ms_stall() {
        let (mut io, reader, shared) = capture_channel();
        let routing = Arc::new(Routing::new(false));
        routing.publish(Some(0), None, false, true);
        let (ring, mut consumer) = RingBuffer::new(RING);
        let (waker, _wakeup) = waker().unwrap();
        let dsp_cfg = DspConfig {
            denoiser: DenoiserKind::Dfn3,
            ..Default::default()
        };
        let mut dsp = Dsp {
            source: Source::Capture(Box::new(
                Processed::new(
                    reader,
                    Settings::from(&dsp_cfg),
                    DenoiserConfig::from(&dsp_cfg),
                )
                .unwrap(),
            )),
            shared: Arc::clone(&shared),
            routing: Arc::clone(&routing),
            live: Arc::new(Live {
                test_tone: None,
                capture: Mutex::default(),
                shared: Arc::clone(&shared),
                output: Meter::new(),
                dsp: DspTelemetry::new(&dsp_cfg),
                remotes: vec![],
                local: Mutex::default(),
                local_energy: LocalEnergy::default(),
                local_handoff: Arc::new(LocalHandoff::new(false)),
            }),
            outputs: vec![Output {
                remote: Arc::new(Remote::new("ska".into(), 0)),
                ring,
                waker,
            }],
            local_output: None,
            dither: Dither::new(1),
            prev_denoiser_overloads: 0,
            last_async_submit_ns: None,
            denoiser_seen: (0, 0),
            settled: (0, 0),
        };
        let clock = FakeClock::default();
        clock.advance_ns(1000 * MS);
        shared.set_route_gen(routing.load().route_gen, clock.now_ns());

        // Part 1: 3-block burst with deterministic 8 ms worker completion per hop.
        let burst = [0.25_f32; 3 * BLOCK];
        io.capture(
            &[BufferRef {
                data: &burst,
                channels: 1,
            }],
            clock.now_ns(),
        );
        let mut received = 0;
        for hop in 0..3 {
            let submit_ns = clock.now_ns();
            let worker_ready_ns = submit_ns + 8 * MS;
            // Submit one hop, then defer while that hop's worker is still busy (< 8 ms).
            dsp.drain_with(&clock, |d| {
                (d.last_async_submit_ns == Some(submit_ns) && clock.now_ns() < worker_ready_ns)
                    || d.awaiting_async_output()
            });
            while consumer.pop().is_ok() {
                received += 1;
            }
            assert_eq!(received, hop + 1, "hop {hop}: must pop exactly one block");

            // At 6 ms and 7.9 ms (< 10 ms budget), drain must still defer the next queued block.
            if hop < 2 {
                clock.advance_ns(6 * MS);
                dsp.drain_with(&clock, |_| true);
                assert!(
                    consumer.pop().is_err(),
                    "hop {hop}: must not pop early at 6 ms"
                );
                clock.advance_ns(1_900_000);
                dsp.drain_with(&clock, |_| true);
                assert!(
                    consumer.pop().is_err(),
                    "hop {hop}: must not pop early at 7.9 ms"
                );
                // Advance to 8 ms when worker completes.
                clock.advance_ns(100_000);
                if let Source::Capture(capture) = &dsp.source
                    && let Denoiser::Dfn3(worker) = capture.pipeline.processor()
                {
                    worker.wait_offline().unwrap();
                }
            }
        }
        let snap = dsp.live.dsp.snapshot();
        assert_eq!(snap.denoiser_missed_deadlines, 0);
        assert_eq!(snap.dsp_overloads, 0);
        assert!(!snap.denoiser_fault);

        // Part 2: Stall >= 10 ms must advance instead of blocking indefinitely.
        if let Source::Capture(capture) = &dsp.source
            && let Denoiser::Dfn3(worker) = capture.pipeline.processor()
        {
            worker.wait_offline().unwrap();
        }
        clock.advance_ns(20 * MS);
        let two_blocks = [0.25_f32; 2 * BLOCK];
        io.capture(
            &[BufferRef {
                data: &two_blocks,
                channels: 1,
            }],
            clock.now_ns(),
        );
        // Submit first block, then simulate a stalled worker.
        dsp.drain_with(&clock, |_| true);
        assert!(consumer.pop().is_ok());
        assert!(consumer.pop().is_err());
        // At 9.9 ms elapsed, still deferred.
        clock.advance_ns(9_900_000);
        dsp.drain_with(&clock, |_| true);
        assert!(consumer.pop().is_err());
        // At 10.0 ms elapsed (== DFN3_BURST_WAIT_NS), drain must advance and pop the second block.
        clock.advance_ns(100_000);
        dsp.drain_with(&clock, |_| true);
        assert!(
            consumer.pop().is_ok(),
            "stalled worker at >= 10 ms must advance"
        );
    }

    #[test]
    fn processed_reflects_contributing_hops_only_and_gates_transport_live() {
        let (mut io, reader, shared) = capture_channel();
        let mut processed = Processed::new(
            reader,
            Settings::default(),
            DenoiserConfig {
                kind: crate::denoise::DenoiserKind::Dfn3,
                mix: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        shared.set_route_gen(1, 500 * MS);

        // Part 1: Contributing-hop timestamp calculation on TimestampFifo and Processed
        // with non-uniform monotonic spacing (non-contributing later hops are never extrapolated).
        // DFN3 delay = 45 ms (full_hops=4, rem=240).
        let mut fifo = TimestampFifo::new(4 * BLOCK + 240, false);
        let timestamps = [1000, 1010, 900, 1030, 1040, 1050, 1060, 1070, 1080];
        let mut fifo_out = Vec::new();
        for &t_ms in &timestamps {
            fifo.push(t_ms * MS);
            fifo_out.push(fifo.oldest_contributing(t_ms * MS));
        }
        assert_eq!(
            fifo_out[5],
            1005 * MS,
            "non-contributing hop 2 must not be extrapolated"
        );
        assert_eq!(fifo_out[6], 900 * MS, "hop 2 contributes starting at hop 6");
        assert_eq!(fifo_out[7], 905 * MS, "hop 2 tail contributes at hop 7");
        assert_eq!(
            fifo_out[8],
            1035 * MS,
            "hop 3 tail and hop 4 head contribute at hop 8"
        );

        // In Processed, an unmarked backward timestamp jump resets pipeline + ts_fifo immediately.
        let mut captured = Vec::new();
        for &t_ms in &timestamps {
            feed(&mut io, 0.1, t_ms * MS);
            let (_, stamps) = processed.read(1090 * MS, Some(0)).unwrap();
            captured.push(stamps.captured_ns);
            if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                worker.wait_offline().unwrap();
            }
        }
        assert_eq!(
            captured[2],
            855 * MS,
            "backward jump at hop 2 resets fifo so pre-fill bound is 900 - 45 = 855 ms"
        );
        assert_eq!(captured[6], 895 * MS, "hop 2 (900 ms) minus 5 ms rem");
        assert_eq!(captured[7], 905 * MS, "hop 2 tail contributes at hop 7");
        assert_eq!(
            captured[8],
            1035 * MS,
            "hop 3 tail and hop 4 head contribute at hop 8"
        );

        // Part 2: Pass (frame, captured_ns) through transport::live with ready_ns between
        // contributing capture times (using mix=0.0 delayed dry path).
        let (mut io2, reader2, shared2) = capture_channel();
        let mut proc2 = Processed::new(
            reader2,
            Settings::default(),
            DenoiserConfig {
                kind: crate::denoise::DenoiserKind::Dfn3,
                mix: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        shared2.set_route_gen(1, 500 * MS);
        // Pre-reconnect hops (+0.5) at 1000, 1010 ms; sink becomes ready at 1016 ms;
        // post-reconnect hops (-0.25) at 1020..=1080 ms.
        let ready_ns = 1016 * MS;
        let mut accepted = Vec::new();
        let mut rejected_boundary = false;
        let mut accepted_post = false;
        for (idx, t_ms) in (1000..=1080).step_by(10).enumerate() {
            let level = if t_ms < 1020 { 0.5 } else { -0.25 };
            feed(&mut io2, level, t_ms * MS);
            let now_ns = (t_ms + 10) * MS;
            let (frame, stamps) = proc2.read(now_ns, Some(0)).unwrap();
            let is_live = crate::transport::live_epoch(
                stamps.captured_ns,
                stamps.state_epoch_ns,
                ready_ns,
                now_ns,
            );
            if idx == 6 {
                // Hop 6 mixes hop 1 tail (1015 ms, +0.5) and hop 2 head (1020 ms, -0.25): must be rejected.
                assert_eq!(stamps.captured_ns, 1015 * MS);
                assert!(
                    !is_live,
                    "boundary frame containing pre-reconnect tail must be rejected"
                );
                rejected_boundary = true;
            }
            if idx == 7 {
                // Hop 7 carries hop 2 tail (1025 ms) and hop 3 head (1030 ms): must be accepted.
                assert_eq!(stamps.captured_ns, 1025 * MS);
                assert!(is_live, "post-reconnect frame must be accepted");
                accepted_post = true;
            }
            if is_live {
                accepted.extend_from_slice(&frame.pcm);
            }
            if let Denoiser::Dfn3(worker) = proc2.pipeline.processor() {
                worker.wait_offline().unwrap();
            }
        }
        assert!(rejected_boundary && accepted_post);
        assert!(
            accepted.iter().all(|&x| x < 0.01),
            "pre-reconnect +0.5 audio leaked past transport::live"
        );
        assert!(
            accepted.iter().any(|&x| x < -0.1),
            "post-reconnect -0.25 audio was not delivered"
        );
    }

    #[test]
    fn wet_denoiser_backward_timestamp_jump_resets_state_and_gates_transport_live() {
        for kind in [
            crate::denoise::DenoiserKind::Rnnoise,
            crate::denoise::DenoiserKind::Dfn3,
        ] {
            let (mut io, reader, shared) = capture_channel();
            let mut processed = Processed::new(
                reader,
                Settings::default(),
                DenoiserConfig {
                    kind,
                    mix: 1.0,
                    ..Default::default()
                },
            )
            .unwrap();
            shared.set_route_gen(1, 500 * MS);

            // Populate wet RNN/STFT state with a strong 1 kHz tone before the jump.
            let mut tone = [0.0_f32; BLOCK];
            for (i, sample) in tone.iter_mut().enumerate() {
                *sample =
                    0.5 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / RATE as f32).sin();
            }
            for step in 0..8_u64 {
                let ts = (1000 + step * 10) * MS;
                io.capture(
                    &[BufferRef {
                        data: &tone,
                        channels: 1,
                    }],
                    ts,
                );
                let _ = processed.read(ts + 10 * MS, Some(0)).unwrap();
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }

            // Unmarked backward timestamp jump (1070 ms -> 900 ms) followed by silence.
            // Both wet RNN/STFT state and dry lookahead must reset immediately so zero
            // pre-jump audio leaks into any post-jump frame (including frames accepted by
            // transport::live after ready_ns = 900 ms).
            let silence = [0.0_f32; BLOCK];
            let ready_ns = 900 * MS;
            let mut live_frames = 0_usize;
            for step in 0..8_u64 {
                let ts = (900 + step * 10) * MS;
                io.capture(
                    &[BufferRef {
                        data: &silence,
                        channels: 1,
                    }],
                    ts,
                );
                let now_ns = ts + 10 * MS;
                let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
                let peak = frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
                assert!(
                    peak < 1e-6,
                    "{kind:?} leaked pre-jump wet audio at post-jump step {step}: peak={peak}"
                );
                if crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns,
                ) {
                    live_frames += 1;
                    assert!(
                        stamps.state_epoch_ns >= ready_ns,
                        "{kind:?} live frame state_epoch_ns {} < ready_ns {ready_ns}",
                        stamps.state_epoch_ns
                    );
                }
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }
            assert!(
                live_frames > 0,
                "{kind:?} must accept post-jump frames via transport::live_epoch once latency clears"
            );
        }
    }

    #[test]
    fn wet_epoch_rejects_pre_ready_tainted_frames_until_reset_and_allows_monotonic_reconnect() {
        for kind in [
            crate::denoise::DenoiserKind::Rnnoise,
            crate::denoise::DenoiserKind::Dfn3,
        ] {
            // Distinguishable 1 kHz tone for pre-ready audio.
            let mut tone = [0.0_f32; BLOCK];
            for (i, sample) in tone.iter_mut().enumerate() {
                *sample =
                    0.5 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / RATE as f32).sin();
            }
            // Distinguishable 250 Hz tone for post-reconnect audio.
            let mut post_tone = [0.0_f32; BLOCK];
            for (i, sample) in post_tone.iter_mut().enumerate() {
                *sample = 0.4 * (2.0 * std::f32::consts::PI * 250.0 * i as f32 / RATE as f32).sin();
            }
            let silence = [0.0_f32; BLOCK];

            // Scenario (1): Distinguishable audio inside the backward-jump 900 ms hop itself,
            // followed by post-ready frames (ready_ns = 990 ms) WITHOUT a reconnect reset.
            // Because wet RNN/DFN3 state was tainted at 900 ms (< 990 ms), transport::live_epoch
            // must reject EVERY frame in that epoch even after the 45 ms latency window passes
            // 990 ms, until a reset occurs.
            let (mut io, reader, shared) = capture_channel();
            let reconnect = Arc::new(ReconnectSignal::default());
            let mut processed = Processed::with_reconnect(
                reader,
                Settings::default(),
                DenoiserConfig {
                    kind,
                    mix: 1.0,
                    ..Default::default()
                },
                Arc::clone(&reconnect),
            )
            .unwrap();
            shared.set_route_gen(1, 500 * MS);

            // Seed pre-jump frame at 1050 ms so 900 ms is a backward jump.
            io.capture(
                &[BufferRef {
                    data: &tone,
                    channels: 1,
                }],
                1050 * MS,
            );
            let _ = processed.read(1060 * MS, Some(0)).unwrap();
            if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                worker.wait_offline().unwrap();
            }

            // Backward-jump hop at 900 ms carries distinguishable tone, followed by frames
            // up to 1080 ms (well past ready_ns = 990 ms + 45 ms latency).
            let ready_ns = 990 * MS;
            for step in 0..19_u64 {
                let ts = (900 + step * 10) * MS;
                let data = if step == 0 { &tone } else { &silence };
                io.capture(&[BufferRef { data, channels: 1 }], ts);
                let now_ns = ts + 10 * MS;
                let (_, stamps) = processed.read(now_ns, Some(0)).unwrap();
                assert!(
                    stamps.state_epoch_ns <= 900 * MS,
                    "{kind:?} step {step}: wet state_epoch_ns {} must remain <= 900 ms",
                    stamps.state_epoch_ns
                );
                assert!(
                    !crate::transport::live_epoch(
                        stamps.captured_ns,
                        stamps.state_epoch_ns,
                        ready_ns,
                        now_ns
                    ),
                    "{kind:?} step {step}: frame tainted by 900 ms wet history must be rejected for ready_ns=990 ms"
                );
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }

            // Once slot 0's readiness floor updates to 1090 ms, wet state resets cleanly and post-ready
            // frames pass even beyond MAX_AGE_NS (30+ hops = 300+ ms).
            let reset_ready_ns = 1090 * MS;
            reconnect.notify(0, reset_ready_ns);
            let mut accepted_after_reset = 0_usize;
            for step in 0..35_u64 {
                let ts = (1090 + step * 10) * MS;
                io.capture(
                    &[BufferRef {
                        data: &silence,
                        channels: 1,
                    }],
                    ts,
                );
                let now_ns = ts + 10 * MS;
                let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
                let peak = frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
                assert!(
                    peak < 1e-6,
                    "{kind:?} leaked pre-reset wet audio at step {step}: peak={peak}"
                );
                if crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    reset_ready_ns,
                    now_ns,
                ) {
                    accepted_after_reset += 1;
                }
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }
            assert!(
                accepted_after_reset >= 25,
                "{kind:?} must keep accepting live frames past MAX_AGE_NS after reset (got {accepted_after_reset})"
            );

            // Scenario (2): Monotonic reconnect mid-stream (ready_ns = 2080 ms) updating
            // slot 0's readiness floor. Pre-reconnect tone must never leak and post-reconnect audio passes.
            let (mut io2, reader2, shared2) = capture_channel();
            let reconnect2 = Arc::new(ReconnectSignal::default());
            let mut proc2 = Processed::with_reconnect(
                reader2,
                Settings::default(),
                DenoiserConfig {
                    kind,
                    mix: 1.0,
                    ..Default::default()
                },
                Arc::clone(&reconnect2),
            )
            .unwrap();
            shared2.set_route_gen(1, 1500 * MS);

            // Populate wet RNN/DFN3 state with distinguishable 1 kHz tone at 2000..2070 ms.
            for step in 0..8_u64 {
                let ts = (2000 + step * 10) * MS;
                io2.capture(
                    &[BufferRef {
                        data: &tone,
                        channels: 1,
                    }],
                    ts,
                );
                let _ = proc2.read(ts + 10 * MS, Some(0)).unwrap();
                if let Denoiser::Dfn3(worker) = proc2.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }

            // Monotonic reconnect at ready_ns = 2080 ms; even if a 2075 ms pre-ready frame
            // was still queued, it must be rejected and 2080+ ms starts a clean wet epoch.
            let mid_ready_ns = 2080 * MS;
            reconnect2.notify(0, mid_ready_ns);
            io2.capture(
                &[BufferRef {
                    data: &tone,
                    channels: 1,
                }],
                2075 * MS,
            );
            let (_, pre_stamps) = proc2.read(2085 * MS, Some(0)).unwrap();
            assert!(
                !crate::transport::live_epoch(
                    pre_stamps.captured_ns,
                    pre_stamps.state_epoch_ns,
                    mid_ready_ns,
                    2085 * MS
                ),
                "{kind:?}: queued pre-ready frame (2075 ms) must be rejected"
            );
            if let Denoiser::Dfn3(worker) = proc2.pipeline.processor() {
                worker.wait_offline().unwrap();
            }

            // First 8 post-reconnect frames are silence -> zero leakage from pre-reconnect tone.
            for step in 0..8_u64 {
                let ts = (2080 + step * 10) * MS;
                io2.capture(
                    &[BufferRef {
                        data: &silence,
                        channels: 1,
                    }],
                    ts,
                );
                let now_ns = ts + 10 * MS;
                let (frame, _) = proc2.read(now_ns, Some(0)).unwrap();
                let peak = frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
                assert!(
                    peak < 1e-6,
                    "{kind:?} leaked pre-reconnect tone at step {step}: peak={peak}"
                );
                if let Denoiser::Dfn3(worker) = proc2.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }

            // Next 10 post-reconnect frames carry post_tone -> accepted and audible.
            let mut post_peak = 0.0_f32;
            let mut post_accepted = 0_usize;
            for step in 8..18_u64 {
                let ts = (2080 + step * 10) * MS;
                io2.capture(
                    &[BufferRef {
                        data: &post_tone,
                        channels: 1,
                    }],
                    ts,
                );
                let now_ns = ts + 10 * MS;
                let (frame, stamps) = proc2.read(now_ns, Some(0)).unwrap();
                if crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    mid_ready_ns,
                    now_ns,
                ) {
                    post_accepted += 1;
                    post_peak =
                        post_peak.max(frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max));
                }
                if let Denoiser::Dfn3(worker) = proc2.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }
            assert!(
                post_accepted >= 8 && post_peak > 0.05,
                "{kind:?}: post-reconnect audio must pass cleanly (accepted={post_accepted}, peak={post_peak})"
            );
        }
    }

    #[test]
    fn dfn3_realtime_reconnect_with_multiple_pre_ready_frames_has_zero_missed_deadlines() {
        let (mut io, reader, shared) = capture_channel();
        let reconnect = Arc::new(ReconnectSignal::default());
        let mut processed = Processed::with_reconnect(
            reader,
            Settings::default(),
            DenoiserConfig {
                kind: crate::denoise::DenoiserKind::Dfn3,
                mix: 1.0,
                ..Default::default()
            },
            Arc::clone(&reconnect),
        )
        .unwrap();
        shared.set_route_gen(1, 500 * MS);

        let mut pre_tone = [0.0_f32; BLOCK];
        let mut post_tone = [0.0_f32; BLOCK];
        for i in 0..BLOCK {
            pre_tone[i] =
                0.5 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / RATE as f32).sin();
            post_tone[i] =
                0.4 * (2.0 * std::f32::consts::PI * 250.0 * i as f32 / RATE as f32).sin();
        }
        let silence = [0.0_f32; BLOCK];

        // Stream 6 pre-ready frames at real-time 10 ms pacing.
        for step in 0..6_u64 {
            let ts = (1000 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &pre_tone,
                    channels: 1,
                }],
                ts,
            );
            let _ = processed.read(ts + 10 * MS, Some(0)).unwrap();
            thread::sleep(Duration::from_millis(10));
        }

        // Slot 0 reconnects at ready_ns = 1120 ms while 6 more pre-ready frames (1060..1110 ms)
        // still drain from capture. Standing readiness floor must NOT trigger a reset storm.
        let ready_ns = 1120 * MS;
        reconnect.notify(0, ready_ns);
        for step in 6..12_u64 {
            let ts = (1000 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &pre_tone,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (_, stamps) = processed.read(now_ns, Some(0)).unwrap();
            assert!(
                !crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns
                ),
                "pre-ready frame at {ts} must be rejected"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // First 6 post-ready frames are silence (zero leakage), then 10 frames of post_tone.
        let mut accepted = 0_usize;
        let mut post_peak = 0.0_f32;
        for step in 0..16_u64 {
            let ts = (1120 + step * 10) * MS;
            let data = if step < 6 { &silence } else { &post_tone };
            io.capture(&[BufferRef { data, channels: 1 }], ts);
            let now_ns = ts + 10 * MS;
            let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
            let peak = frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
            if step < 6 {
                assert!(peak < 1e-6, "pre-ready tone leaked at step {step}: {peak}");
            }
            if crate::transport::live_epoch(
                stamps.captured_ns,
                stamps.state_epoch_ns,
                ready_ns,
                now_ns,
            ) {
                accepted += 1;
                post_peak = post_peak.max(peak);
            }
            thread::sleep(Duration::from_millis(10));
        }

        let health = processed.pipeline.processor().health();
        assert_eq!(
            health.missed_deadlines, 0,
            "standing readiness floor must avoid reset storm and keep missed_deadlines == 0"
        );
        assert!(!health.faulted);
        assert!(
            accepted >= 8 && post_peak > 0.05,
            "post-ready audio must be delivered cleanly (accepted={accepted}, peak={post_peak})"
        );
    }

    #[test]
    fn standing_readiness_floor_recovers_after_sub_ready_backward_jump_without_second_notify() {
        for kind in [
            crate::denoise::DenoiserKind::Rnnoise,
            crate::denoise::DenoiserKind::Dfn3,
        ] {
            let (mut io, reader, shared) = capture_channel();
            let reconnect = Arc::new(ReconnectSignal::default());
            let mut processed = Processed::with_reconnect(
                reader,
                Settings::default(),
                DenoiserConfig {
                    kind,
                    mix: 1.0,
                    ..Default::default()
                },
                Arc::clone(&reconnect),
            )
            .unwrap();
            shared.set_route_gen(1, 500 * MS);

            let mut tone = [0.0_f32; BLOCK];
            for (i, sample) in tone.iter_mut().enumerate() {
                *sample = 0.4 * (2.0 * std::f32::consts::PI * 300.0 * i as f32 / RATE as f32).sin();
            }
            let ready_ns = 1050 * MS;
            reconnect.notify(0, ready_ns);

            // Cross ready_ns once and confirm live delivery.
            let mut initial_live = 0_usize;
            for step in 0..8_u64 {
                let ts = (1050 + step * 10) * MS;
                io.capture(
                    &[BufferRef {
                        data: &tone,
                        channels: 1,
                    }],
                    ts,
                );
                let now_ns = ts + 10 * MS;
                let (_, stamps) = processed.read(now_ns, Some(0)).unwrap();
                if crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns,
                ) {
                    initial_live += 1;
                }
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }
            assert!(
                initial_live >= 2,
                "{kind:?}: initial post-ready stream must deliver"
            );

            // Inject a backward jump below ready_ns (950 ms), seeding epoch_oldest_ns = 950 ms < ready_ns.
            io.capture(
                &[BufferRef {
                    data: &tone,
                    channels: 1,
                }],
                950 * MS,
            );
            let (_, sub_stamps) = processed.read(960 * MS, Some(0)).unwrap();
            assert!(
                sub_stamps.state_epoch_ns <= 950 * MS,
                "{kind:?}: backward jump must seed state_epoch_ns <= 950 ms (got {})",
                sub_stamps.state_epoch_ns
            );
            assert!(
                !crate::transport::live_epoch(
                    sub_stamps.captured_ns,
                    sub_stamps.state_epoch_ns,
                    ready_ns,
                    960 * MS
                ),
                "{kind:?}: sub-ready backward jump frame must be rejected"
            );
            if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                worker.wait_offline().unwrap();
            }

            // Resume frames >= ready_ns WITHOUT a second reconnect notification.
            // The standing readiness floor must reset once on crossing ready_ns and resume delivery.
            let mut recovered_live = 0_usize;
            let mut recovered_peak = 0.0_f32;
            for step in 0..10_u64 {
                let ts = (1130 + step * 10) * MS;
                io.capture(
                    &[BufferRef {
                        data: &tone,
                        channels: 1,
                    }],
                    ts,
                );
                let now_ns = ts + 10 * MS;
                let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
                if crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns,
                ) {
                    recovered_live += 1;
                    recovered_peak = recovered_peak
                        .max(frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max));
                }
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }
            assert!(
                recovered_live >= 4 && recovered_peak > 0.05,
                "{kind:?}: must recover automatically without a second notify (live={recovered_live}, peak={recovered_peak})"
            );
        }
    }

    #[test]
    fn standby_remote_becoming_ready_does_not_reset_active_target() {
        for kind in [
            crate::denoise::DenoiserKind::Rnnoise,
            crate::denoise::DenoiserKind::Dfn3,
        ] {
            let (mut io, reader, shared) = capture_channel();
            let reconnect = Arc::new(ReconnectSignal::default());
            let mut processed = Processed::with_reconnect(
                reader,
                Settings::default(),
                DenoiserConfig {
                    kind,
                    mix: 1.0,
                    ..Default::default()
                },
                Arc::clone(&reconnect),
            )
            .unwrap();
            shared.set_route_gen(1, 500 * MS);

            let mut tone = [0.0_f32; BLOCK];
            for (i, sample) in tone.iter_mut().enumerate() {
                *sample = 0.4 * (2.0 * std::f32::consts::PI * 350.0 * i as f32 / RATE as f32).sin();
            }

            let mut prev_fifo_len = 0_usize;
            let mut peaks_after_standby = Vec::new();
            for step in 0..14_u64 {
                let ts = (1000 + step * 10) * MS;
                // Midway through streaming to active target slot 0, standby slot 1 becomes Ready.
                if step == 7 {
                    reconnect.notify(1, ts);
                }
                io.capture(
                    &[BufferRef {
                        data: &tone,
                        channels: 1,
                    }],
                    ts,
                );
                let (frame, _) = processed.read(ts + 10 * MS, Some(0)).unwrap();
                assert!(
                    processed.ts_fifo.len >= prev_fifo_len,
                    "{kind:?} step {step}: standby slot 1 ready spuriously reset active slot 0 fifo"
                );
                prev_fifo_len = processed.ts_fifo.len;
                assert_eq!(
                    processed.ts_fifo.epoch_oldest_ns(),
                    Some(1000 * MS),
                    "{kind:?} step {step}: standby slot 1 ready spuriously cleared active epoch"
                );
                if step >= 7 {
                    peaks_after_standby
                        .push(frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max));
                }
                if let Denoiser::Dfn3(worker) = processed.pipeline.processor() {
                    worker.wait_offline().unwrap();
                }
            }
            assert!(
                peaks_after_standby.iter().all(|&p| p > 0.05),
                "{kind:?}: active target audio must remain uninterrupted when standby slot becomes ready: {peaks_after_standby:?}"
            );
        }
    }

    #[test]
    fn dry_hpf_reconnect_crossing_clears_filter_tail_with_zero_leak() {
        let (mut io, reader, shared) = capture_channel();
        let reconnect = Arc::new(ReconnectSignal::default());
        let mut processed = Processed::with_reconnect(
            reader,
            Settings {
                hpf_hz: 80.0,
                ..Settings::default()
            },
            DenoiserConfig {
                kind: crate::denoise::DenoiserKind::Off,
                mix: 1.0,
                ..Default::default()
            },
            Arc::clone(&reconnect),
        )
        .unwrap();
        shared.set_route_gen(1, 500 * MS);

        // Loud low-frequency signal before ready_ns to strongly charge the 80 Hz HPF biquad.
        let mut loud = [0.0_f32; BLOCK];
        for (i, sample) in loud.iter_mut().enumerate() {
            *sample = 0.8 * (2.0 * std::f32::consts::PI * 60.0 * i as f32 / RATE as f32).sin();
        }
        let silence = [0.0_f32; BLOCK];
        let ready_ns = 1060 * MS;
        reconnect.notify(0, ready_ns);

        // Feed 6 pre-ready loud hops (1000..1050 ms).
        for step in 0..6_u64 {
            let ts = (1000 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &loud,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (_, stamps) = processed.read(now_ns, Some(0)).unwrap();
            assert!(
                !crate::transport::live(stamps.captured_ns, ready_ns, now_ns),
                "pre-ready frame at {ts} must be rejected"
            );
        }

        // Feed post-ready silence (1060..1110 ms): the standing readiness floor must reset
        // the pipeline once on crossing ready_ns so the HPF biquad tail is exact 0.0.
        let mut accepted = 0_usize;
        for step in 0..6_u64 {
            let ts = (1060 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &silence,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
            let live_ok = crate::transport::live(stamps.captured_ns, ready_ns, now_ns);
            let epoch_ok = crate::transport::live_epoch(
                stamps.captured_ns,
                stamps.state_epoch_ns,
                ready_ns,
                now_ns,
            );
            assert_eq!(live_ok, epoch_ok);
            if live_ok {
                accepted += 1;
                for (idx, &sample) in frame.pcm.iter().enumerate() {
                    assert_eq!(
                        sample, 0.0,
                        "post-ready HPF tail leaked at step {step} sample {idx}: {sample}"
                    );
                }
            }
        }
        assert!(
            accepted >= 4,
            "post-ready frames must be accepted after crossing readiness floor (accepted={accepted})"
        );
    }

    #[test]
    fn dry_hpf_delayed_ready_notify_rejects_tainted_queued_frames_and_resumes() {
        let (mut io, reader, shared) = capture_channel();
        let reconnect = Arc::new(ReconnectSignal::default());
        let mut processed = Processed::with_reconnect(
            reader,
            Settings {
                hpf_hz: 80.0,
                ..Settings::default()
            },
            DenoiserConfig {
                kind: crate::denoise::DenoiserKind::Off,
                mix: 1.0,
                ..Default::default()
            },
            Arc::clone(&reconnect),
        )
        .unwrap();
        shared.set_route_gen(1, 500 * MS);

        // Loud low-frequency signal before ready_ns to charge the 80 Hz HPF biquad.
        let mut loud = [0.0_f32; BLOCK];
        for (i, sample) in loud.iter_mut().enumerate() {
            *sample = 0.8 * (2.0 * std::f32::consts::PI * 60.0 * i as f32 / RATE as f32).sin();
        }
        let silence = [0.0_f32; BLOCK];
        let ready_ns = 1060 * MS;

        // Phase 1: Queue pre-ready loud audio AND post-ready silence BEFORE ready_floor_ns
        // is published (delayed notify).
        for step in 0..6_u64 {
            let ts = (1000 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &loud,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (_, stamps) = processed.read(now_ns, Some(0)).unwrap();
            assert!(
                !crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns,
                ),
                "pre-ready frame at {ts} must be rejected"
            );
        }

        let mut saw_tainted_post_ready_frame = false;
        let mut saw_nonzero_hpf_tail = false;
        for step in 0..3_u64 {
            let ts = (1060 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &silence,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
            let peak = frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
            if peak > 1e-4 {
                saw_nonzero_hpf_tail = true;
            }
            if stamps.captured_ns >= ready_ns {
                saw_tainted_post_ready_frame = true;
            }
            assert!(
                stamps.state_epoch_ns <= 1000 * MS,
                "tainted queued frame at {ts} must retain pre-ready state_epoch_ns (got {})",
                stamps.state_epoch_ns
            );
            assert!(
                !crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns,
                ),
                "tainted queued frame at {ts} must be rejected by transport::live_epoch"
            );
        }
        assert!(
            saw_tainted_post_ready_frame && saw_nonzero_hpf_tail,
            "test must exercise queued post-ready frames with nonzero HPF tail"
        );

        // Phase 2: Delayed ready_floor_ns notification arrives; next frame crosses the floor,
        // resets the HPF biquad, and resumes clean delivery.
        reconnect.notify(0, ready_ns);
        let mut accepted_silence = 0_usize;
        for step in 0..6_u64 {
            let ts = (1090 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &silence,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
            if crate::transport::live_epoch(
                stamps.captured_ns,
                stamps.state_epoch_ns,
                ready_ns,
                now_ns,
            ) {
                accepted_silence += 1;
                for (idx, &sample) in frame.pcm.iter().enumerate() {
                    assert_eq!(
                        sample, 0.0,
                        "post-reset HPF tail leaked at step {step} sample {idx}: {sample}"
                    );
                }
            }
        }
        assert!(
            accepted_silence >= 4,
            "post-reset silence must be accepted (accepted={accepted_silence})"
        );

        // Verify post-recovery audio flows cleanly after the reset.
        let mut post_tone = [0.0_f32; BLOCK];
        for (i, sample) in post_tone.iter_mut().enumerate() {
            *sample = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / RATE as f32).sin();
        }
        let mut post_peak = 0.0_f32;
        for step in 0..4_u64 {
            let ts = (1150 + step * 10) * MS;
            io.capture(
                &[BufferRef {
                    data: &post_tone,
                    channels: 1,
                }],
                ts,
            );
            let now_ns = ts + 10 * MS;
            let (frame, stamps) = processed.read(now_ns, Some(0)).unwrap();
            assert!(
                crate::transport::live_epoch(
                    stamps.captured_ns,
                    stamps.state_epoch_ns,
                    ready_ns,
                    now_ns,
                ),
                "post-recovery audio at {ts} must be accepted"
            );
            post_peak = post_peak.max(frame.pcm.iter().map(|s| s.abs()).fold(0.0_f32, f32::max));
        }
        assert!(
            post_peak > 0.1,
            "post-recovery audio must resume cleanly (peak={post_peak})"
        );
    }
}
