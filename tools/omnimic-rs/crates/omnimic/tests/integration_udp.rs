//! The whole runtime over loopback: one router, and two sinks behind a fake SSH.
//!
//! The fake microphone's sign says which remote it is meant for: positive for `ska`,
//! negative for `vana`. A sink that ever plays the other sign has heard another route.
use omnimic::{
    audio::{
        backend::{
            AudioBackend, BackendError, Clock, DeviceId, DeviceInfo, Direction, FakeBackend,
            MicAuthorization, OpenError, Transport, event,
        },
        capture::{BufferRef, CaptureIo},
        hal::MachClock,
        playback::{BufferMut, PlaybackIo},
        rt::{has_time_constraint, set_time_constraint},
    },
    config::Config,
    control::{request, watch},
    net::{Discover, Interface},
    ops::{Call, Layout, Ops, Reply, Runner, Timing, VERSION},
    proto::{
        crypto::Secret,
        handshake::{CandidateAddr, Class, Message, read_frame, write_frame},
        packet::PCM,
    },
    router::{Options, Router},
    selftest::{self, Outcome, Wiring},
    sink,
    transport::{Launch, Link, Log, REKEY_AFTER_MS},
};
use serde_json::Value;
use socket2::{SockRef, Type};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddrV4},
    os::{fd::BorrowedFd, unix::net::UnixStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How each sink process ended, by alias.
type Results = Arc<Mutex<Vec<(String, io::Result<()>)>>>;

const LEVEL: f32 = 0.4;
/// Audible, yet impossible to confuse with `LEVEL`.
const QUIET: f32 = 0.2;
/// Above any fade or resampler ripple, and far below the signal.
const AUDIBLE: f32 = 0.1;
const PERIOD: Duration = Duration::from_millis(10);

/// The extremes of one render callback.
#[derive(Clone, Copy)]
struct Heard {
    at: Instant,
    min: f32,
    max: f32,
}
/// A device that outlives the backends which open it.
#[derive(Default)]
struct Device {
    /// What the microphone picks up. Changes take effect at the next callback.
    negative: AtomicBool,
    quiet: AtomicBool,
    heard: Mutex<Vec<Heard>>,
    events: AtomicU32,
    playbacks: AtomicUsize,
    /// Finished capture callbacks.
    captures: AtomicUsize,
    /// Milliseconds for which the next playback callback hangs.
    stall: AtomicU32,
}
impl Device {
    fn heard_since(&self, since: Instant) -> Vec<Heard> {
        let heard = self.heard.lock().unwrap();
        heard.iter().filter(|h| h.at >= since).copied().collect()
    }
    fn loudest_since(&self, since: Instant) -> f32 {
        let heard = self.heard_since(since);
        heard.iter().fold(0., |a, h| a.max(h.max).max(-h.min))
    }
    fn last_loud(&self) -> Option<Instant> {
        let heard = self.heard.lock().unwrap();
        let loud = |h: &&Heard| h.max > AUDIBLE || h.min < -AUDIBLE;
        heard.iter().rev().find(loud).map(|h| h.at)
    }
}

/// A stream whose callbacks run on their own thread, as CoreAudio's do.
struct Pump<T> {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Box<T>>,
}
impl<T: Send + 'static> Pump<T> {
    fn start(mut io: Box<T>, mut callback: impl FnMut(&mut T, u64) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            // Real CoreAudio I/O threads run with a Mach real-time policy, which prevents macOS
            // utility-QoS timer coalescing from stretching 10 ms callback sleeps to 40-90 ms.
            let _ = set_time_constraint(PERIOD, Duration::from_millis(2), Duration::from_millis(5));
            let (start, start_ns) = (Instant::now(), MachClock::new().now_ns());
            let mut elapsed = Duration::ZERO;
            while !stopped.load(Ordering::Relaxed) {
                callback(&mut io, start_ns + elapsed.as_nanos() as u64);
                elapsed += PERIOD;
                let target = start + elapsed;
                let now = Instant::now();
                if target > now {
                    thread::sleep(target - now);
                }
            }
            io
        });
        Self { stop, thread }
    }
    fn close(self) -> Box<T> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }
}
struct Backend {
    info: DeviceInfo,
    device: Arc<Device>,
}
impl AudioBackend for Backend {
    type Capture = Pump<CaptureIo>;
    type Playback = Pump<PlaybackIo>;
    fn list_devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        Ok(vec![self.info.clone()])
    }
    fn default_input(&self) -> Result<Option<DeviceId>, BackendError> {
        Ok(Some(self.info.id))
    }
    fn device_by_uid(&self, uid: &str) -> Result<Option<DeviceId>, BackendError> {
        Ok((uid == self.info.uid).then_some(self.info.id))
    }
    fn mic_authorization(&self) -> MicAuthorization {
        MicAuthorization::Authorized
    }
    fn check_format(&self, _: DeviceId, _: Direction) -> Result<(), BackendError> {
        Ok(())
    }
    fn set_nominal_rate(&self, _: DeviceId, _: f64) -> Result<(), BackendError> {
        Ok(())
    }
    fn open_capture(
        &mut self,
        _: DeviceId,
        io: Box<CaptureIo>,
    ) -> Result<Self::Capture, OpenError<CaptureIo>> {
        let device = Arc::clone(&self.device);
        let mut noise = 1_u32;
        Ok(Pump::start(io, move |io, host_ns| {
            let negative = device.negative.load(Ordering::SeqCst);
            let quiet = device.quiet.load(Ordering::SeqCst);
            let level = if quiet { QUIET } else { LEVEL };
            // Noise on top keeps the frozen-input watchdog satisfied.
            let samples: [f32; 480] = std::array::from_fn(|_| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                let level = level + 0.05 * (noise as f32 / u32::MAX as f32 - 0.5);
                if negative { -level } else { level }
            });
            let buffer = BufferRef {
                data: &samples,
                channels: 1,
            };
            io.capture(&[buffer], host_ns);
            device.captures.fetch_add(1, Ordering::SeqCst);
        }))
    }
    fn close_capture(&mut self, stream: Self::Capture) -> Box<CaptureIo> {
        stream.close()
    }
    fn open_playback(
        &mut self,
        _: DeviceId,
        io: Box<PlaybackIo>,
    ) -> Result<Self::Playback, OpenError<PlaybackIo>> {
        self.device.playbacks.fetch_add(1, Ordering::SeqCst);
        let device = Arc::clone(&self.device);
        Ok(Pump::start(io, move |io, _| {
            let stall = device.stall.swap(0, Ordering::SeqCst);
            if stall > 0 {
                thread::sleep(Duration::from_millis(stall.into()));
            }
            let mut data = [0.; 960];
            io.render(&mut [BufferMut {
                data: &mut data,
                channels: 2,
            }]);
            device.heard.lock().unwrap().push(Heard {
                at: Instant::now(),
                min: data.iter().copied().fold(0., f32::min),
                max: data.iter().copied().fold(0., f32::max),
            });
        }))
    }
    fn close_playback(&mut self, stream: Self::Playback) -> Box<PlaybackIo> {
        stream.close()
    }
    fn take_events(&self) -> u32 {
        self.device.events.swap(0, Ordering::SeqCst)
    }
    fn rebuild_listeners(&mut self) -> Result<(), BackendError> {
        Ok(())
    }
}

/// Real discovery refuses loopback, so offer it as a LAN and, like the real one, as an
/// overlay only to those who are configured to use it.
fn loopback(lan: Arc<AtomicBool>) -> Discover {
    // SAFETY: the name is NUL-terminated.
    let index = unsafe { libc::if_nametoindex(c"lo0".as_ptr()) };
    assert_ne!(index, 0);
    Arc::new(move |overlay| {
        assert!(!has_time_constraint().unwrap(), "discovery may block");
        let interface = |class| Interface {
            index,
            ip: Ipv4Addr::LOCALHOST,
            prefix_len: 8,
            class,
        };
        let mut found = Vec::new();
        if overlay.contains(&Ipv4Addr::LOCALHOST) {
            found.push(interface(Class::Overlay));
        }
        if lan.load(Ordering::SeqCst) {
            found.push(interface(Class::Lan));
        }
        Ok(found)
    })
}

/// Discovery that blocks for as long as `slow` says, in milliseconds.
fn slowly(discover: Discover, slow: Arc<AtomicU32>) -> Discover {
    Arc::new(move |overlay| {
        let ms = slow.load(Ordering::SeqCst);
        if ms > 0 {
            thread::sleep(Duration::from_millis(ms.into()));
        }
        discover(overlay)
    })
}

/// What the Studio and a sink wrote to each other over one SSH connection.
#[derive(Clone, Default)]
struct Wire {
    studio: Arc<Mutex<Vec<u8>>>,
    sink: Arc<Mutex<Vec<u8>>>,
}
impl Wire {
    /// The addresses of the sockets that the writer of these messages offered last.
    fn offered(messages: &Mutex<Vec<u8>>) -> Vec<CandidateAddr> {
        let messages = messages.lock().unwrap().clone();
        let mut reader = &messages[..];
        let mut offered = Vec::new();
        while let Ok(message) = read_frame(&mut reader) {
            if let Message::Hello { candidates, .. }
            | Message::Config { candidates, .. }
            | Message::CandidatesUpdate { candidates } = message
            {
                offered = candidates;
            }
        }
        offered
    }
}
/// Copies everything that passes through.
struct Tap<T> {
    inner: T,
    copy: Arc<Mutex<Vec<u8>>>,
}
impl<T: Read> Read for Tap<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buffer)?;
        self.copy.lock().unwrap().extend(&buffer[..n]);
        Ok(n)
    }
}
impl<T: Write> Write for Tap<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buffer)?;
        self.copy.lock().unwrap().extend(&buffer[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct Rig {
    router: Option<Router>,
    dir: tempfile::TempDir,
    sinks: BTreeMap<&'static str, Arc<Device>>,
    mic: Arc<Device>,
    lan: Arc<AtomicBool>,
    /// How long discovery blocks on every Mac, in milliseconds.
    slow: Arc<AtomicU32>,
    /// While set, new SSH connections hang.
    offline: Arc<AtomicBool>,
    results: Results,
    logs: Arc<Mutex<Vec<String>>>,
    wires: Arc<Mutex<Vec<Wire>>>,
}
impl Rig {
    fn start(rekey_after_ms: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sinks: BTreeMap<_, _> = ["ska", "vana"].map(|n| (n, Arc::default())).into();
        let mic = Arc::<Device>::default();
        let lan = Arc::new(AtomicBool::new(true));
        let offline = Arc::new(AtomicBool::new(false));
        let slow = Arc::new(AtomicU32::new(0));
        let results = Arc::new(Mutex::new(Vec::new()));
        let logs = Arc::new(Mutex::new(Vec::new()));
        let wires = Arc::new(Mutex::new(Vec::new()));

        let localhost = Ipv4Addr::LOCALHOST.into();
        let mut config = Config {
            log_path: dir.path().join("slots.log").to_str().unwrap().into(),
            ..Config::default()
        };
        config.network.overlay_ips = ["ska", "vana"].map(|n| (n.into(), localhost)).into();
        let options = Options {
            dir: dir.path().join("studio"),
            config,
            test_tone: None,
            launch: fake_ssh(
                dir.path().into(),
                sinks.clone(),
                Arc::clone(&offline),
                Arc::clone(&slow),
                Arc::clone(&results),
                Arc::clone(&wires),
            ),
            discover: slowly(loopback(Arc::clone(&lan)), Arc::clone(&slow)),
            rekey_after_ms,
        };
        let backend = Backend {
            info: FakeBackend::device(1, "Fake Mic", Transport::Usb),
            device: Arc::clone(&mic),
        };
        let log: Log = {
            let logs = Arc::clone(&logs);
            Arc::new(move |line| {
                assert!(!has_time_constraint().unwrap(), "logging may block");
                logs.lock().unwrap().push(line.into());
            })
        };
        std::fs::write(dir.path().join("slots.log"), "booting into slot 0\n").unwrap();
        let router = Router::start(options, move || Ok(backend), log).unwrap();
        Self {
            router: Some(router),
            dir,
            sinks,
            mic,
            lan,
            slow,
            offline,
            results,
            logs,
            wires,
        }
    }
    fn command(&self, command: &str) -> Value {
        let reply = request(&self.dir.path().join("studio/control.sock"), command).unwrap();
        assert!(reply.get("error").is_none(), "{reply}");
        reply
    }
    /// Poll `status` until it satisfies `done`.
    fn until(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = self.command("status");
            if done(&status) {
                return status;
            }
            let logs = self.logs.lock().unwrap().clone();
            assert!(
                Instant::now() < deadline,
                "timed out: {what}\n{status:#}\n{logs:#?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn until_playing(&self, name: &str) -> Value {
        self.until(&format!("{name} plays"), |s| {
            s["remotes"][name]["playout_alive"] == true
        })
    }
    fn slot_log(&self, line: &str) {
        let path = self.dir.path().join("slots.log");
        let mut log = OpenOptions::new().append(true).open(path).unwrap();
        writeln!(log, "{line}").unwrap();
    }
    /// Switch slots as the firmware does. The microphone changes its mark while nothing is
    /// routed, so each mark is captured only before or only after the switch.
    fn switch(&self, from: u8, to: u8) {
        self.slot_log(&format!("switching slot {from} -> {to}"));
        self.until("the route closes", |s| {
            s["slot_state"]["state"] == "switching"
        });
        self.mic.negative.store(to == 2, Ordering::SeqCst);
        let changed = self.mic.captures.load(Ordering::SeqCst);
        // The callback in progress may still use the old mark, but the one after it cannot.
        while self.mic.captures.load(Ordering::SeqCst) < changed + 2 {
            thread::sleep(Duration::from_millis(1));
        }
        self.slot_log(&format!("slot {to} switch complete in 55 ms"));
    }
    /// The old sink fell silent before the new one made its first sound after `since`.
    fn assert_handover(&self, old: &str, new: &str, since: Instant) {
        thread::sleep(Duration::from_millis(150));
        let first = self.sinks[new]
            .heard_since(since)
            .into_iter()
            .find(|h| h.max > AUDIBLE || h.min < -AUDIBLE)
            .expect("the new sink is audible");
        let last = self.sinks[old].last_loud().unwrap();
        assert!(last < first.at, "both sinks played at once");
    }
    /// Neither sink ever played audio that was meant for the other.
    fn assert_no_bleed(&self) {
        for (name, sign) in [("ska", 1.), ("vana", -1.)] {
            for heard in self.sinks[name].heard.lock().unwrap().iter() {
                let wrong = (heard.min * sign).min(heard.max * sign);
                assert!(wrong > -AUDIBLE, "{name} played another route: {wrong}");
            }
        }
    }
    /// Stop everything. Each sink that was still running must have ended without error.
    fn finish(mut self, failures: usize) {
        drop(self.router.take());
        let running: usize = self
            .sinks
            .values()
            .map(|d| d.playbacks.load(Ordering::SeqCst))
            .sum();
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.results.lock().unwrap().len() < running {
            assert!(Instant::now() < deadline, "a sink outlived its SSH channel");
            thread::sleep(Duration::from_millis(5));
        }
        let results = self.results.lock().unwrap();
        let failed = results.iter().filter(|(_, r)| r.is_err()).count();
        assert_eq!(failed, failures, "{results:?}");
    }
}
/// Run `omnimic sink` on a thread, with a socket pair in place of SSH.
fn fake_ssh(
    dir: PathBuf,
    sinks: BTreeMap<&'static str, Arc<Device>>,
    offline: Arc<AtomicBool>,
    slow: Arc<AtomicU32>,
    results: Results,
    wires: Arc<Mutex<Vec<Wire>>>,
) -> Launch {
    Arc::new(move |alias| {
        while offline.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        let (studio, remote) = UnixStream::pair()?;
        let backend = Backend {
            info: FakeBackend::device(7, sink::DEVICE, Transport::Virtual),
            device: Arc::clone(&sinks[alias]),
        };
        let options = sink::Options {
            lock_path: dir.join(format!("{alias}.lock")),
            device: sink::DEVICE.into(),
            discover: slowly(loopback(Arc::new(AtomicBool::new(true))), Arc::clone(&slow)),
            overlay: Vec::new(),
        };
        let (input, output) = (remote.try_clone()?, remote.try_clone()?);
        let (alias, results) = (alias.to_owned(), Arc::clone(&results));
        thread::spawn(move || {
            let result = sink::serve(backend, input, output, options);
            results.lock().unwrap().push((alias, result));
            // The process exits here, which closes its pipes.
            let _ = remote.shutdown(Shutdown::Both);
        });
        let wire = Wire::default();
        wires.lock().unwrap().push(wire.clone());
        Ok(Link {
            reader: Box::new(Tap {
                inner: studio.try_clone()?,
                copy: wire.sink,
            }),
            writer: Box::new(Tap {
                inner: studio.try_clone()?,
                copy: wire.studio,
            }),
            close: Box::new(move || {
                let _ = studio.shutdown(Shutdown::Both);
            }),
        })
    })
}

#[test]
fn audio_follows_the_slot_without_bleeding() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until("both sinks connect", |s| {
        s["connected"].as_array().unwrap().len() == 2
    });
    rig.until_playing("ska");
    thread::sleep(Duration::from_millis(1500));

    // Telemetry describes the live stream.
    let status = rig.command("status");
    let (ska, vana) = (&status["remotes"]["ska"], &status["remotes"]["vana"]);
    assert_eq!(status["capturing"], true);
    assert_eq!(status["effective_target"], 0);
    assert_eq!(status["capture"]["input_device"], "Fake Mic");
    assert_eq!(status["capture"]["frozen_resets"], 0);
    let level = |key: &str| status["capture"][key].as_f64().unwrap();
    // 0.4 is -7.96 dBFS, and the noise peaks at 0.425.
    assert!((level("rms_dbfs") + 7.96).abs() < 0.5, "{status:#}");
    assert!((level("peak_dbfs") + 7.43).abs() < 0.5, "{status:#}");
    assert_eq!(ska["playout_alive"], true, "{status:#}");
    assert_eq!(ska["remote_route_gen"], status["route_gen"]);
    assert_eq!(ska["path_kind"], "lan");
    assert_eq!(ska["route_ip"], "127.0.0.1");
    let rtt = ska["rtt_ms"].as_f64().unwrap();
    assert!(rtt > 0. && rtt < 50., "{rtt}");
    assert!(ska["loss_pct"].as_f64().unwrap() < 5., "{status:#}");
    assert!(ska["jitter_ms"].as_f64().unwrap() < 20., "{status:#}");
    for key in ["underruns", "overflows"] {
        assert!(ska[key].is_u64(), "{status:#}");
    }
    assert_eq!(vana["playout_alive"], false);
    assert_eq!(vana["render_alive"], true);

    // The samples themselves arrive intact.
    let recent = Instant::now() - Duration::from_millis(300);
    let heard = rig.sinks["ska"].heard_since(recent);
    let intact = |h: &&Heard| h.max > 0.38 && h.max < 0.44;
    assert!(heard.iter().filter(intact).count() * 10 >= heard.len() * 8);

    let mut previous = "ska";
    for (from, to) in [(0, 2), (2, 0), (0, 2), (2, 0)] {
        let next = if to == 0 { "ska" } else { "vana" };
        let before = rig.command("status")["route_gen"].as_u64().unwrap();
        let switched = Instant::now();
        rig.switch(from, to);
        let status = rig.until_playing(next);
        assert!(status["route_gen"].as_u64().unwrap() > before);
        rig.assert_handover(previous, next, switched);
        previous = next;
    }
    rig.assert_no_bleed();

    // A lock moves the route at once, with no silent gap in between to help.
    for (command, old, new) in [("lock vana", "ska", "vana"), ("unlock", "vana", "ska")] {
        let locked = Instant::now();
        rig.command(command);
        rig.until_playing(new);
        rig.assert_handover(old, new, locked);
    }
    rig.finish(0);
}

#[test]
fn mute_silences_and_a_crashed_sink_returns_muted() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until_playing("ska");
    let playing = rig.command("status")["route_gen"].as_u64().unwrap();

    let muted = rig.command("mute");
    assert_eq!(muted["muted"], true);
    assert_eq!(muted["route_gen"], playing + 1);
    assert!(muted["effective_target"].is_null());
    // The sink confirms that it rendered silence for exactly this generation.
    rig.until("the sink confirms silence", |s| {
        let ska = &s["remotes"]["ska"];
        ska["remote_route_gen"] == playing + 1 && ska["playout_alive"] == false
    });
    let confirmed = Instant::now();
    thread::sleep(Duration::from_millis(300));
    assert!(rig.sinks["ska"].loudest_since(confirmed) < 1e-3);

    // The sink's audio service dies, and with it the process.
    let ska = &rig.sinks["ska"];
    ska.events.store(event::SERVICE_RESTARTED, Ordering::SeqCst);
    let status = rig.until("ska reconnects", |s| {
        let ska = &s["remotes"]["ska"];
        ska["reconnects"] == 1 && ska["connected"] == true && ska["render_alive"] == true
    });
    assert_eq!(ska.playbacks.load(Ordering::SeqCst), 2);
    assert_eq!(status["muted"], true);
    assert_eq!(status["remotes"]["vana"]["reconnects"], 0);
    assert!(status["remotes"]["ska"]["last_error"].is_string());
    thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.command("status")["muted"], true);
    assert!(ska.loudest_since(confirmed) < 1e-3, "played while muted");

    let unmuted = Instant::now();
    assert_eq!(rig.command("unmute")["muted"], false);
    rig.until_playing("ska");
    thread::sleep(Duration::from_millis(150));
    assert!(ska.loudest_since(unmuted) > 0.35);
    assert_eq!(rig.sinks["vana"].last_loud(), None);
    rig.assert_no_bleed();
    rig.finish(1);
}

/// The router keeps capturing for a remote that is away. None of that may play later.
#[test]
fn a_reconnected_sink_hears_nothing_from_before() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until_playing("ska");
    let ska = &rig.sinks["ska"];
    rig.offline.store(true, Ordering::SeqCst);
    ska.events.store(event::SERVICE_RESTARTED, Ordering::SeqCst);
    rig.until("ska disconnects", |s| {
        s["remotes"]["ska"]["connected"] == false
    });
    // Long enough to fill every queue with the old level, and then to end it.
    thread::sleep(Duration::from_millis(400));
    rig.mic.quiet.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(100));

    let back = Instant::now();
    rig.offline.store(false, Ordering::SeqCst);
    let status = rig.until_playing("ska");
    assert_eq!(status["remotes"]["ska"]["reconnects"], 1);
    // What could not be queued meanwhile is known, but is no fault.
    let dropouts = &status["remotes"]["ska"]["dropouts"];
    assert!(dropouts["offline_drops"].as_u64() > Some(0), "{dropouts}");
    assert_eq!(dropouts["ring_drops"], 0, "{dropouts}");
    thread::sleep(Duration::from_millis(300));
    let loudest = ska.loudest_since(back);
    assert!(
        (loudest - QUIET).abs() < 0.05,
        "played old audio: {loudest}"
    );
    rig.finish(1);
}

#[test]
fn losing_the_slot_log_silences_the_automatic_route() {
    let rig = Rig::start(REKEY_AFTER_MS);
    let before = rig.until_playing("ska")["route_gen"].as_u64().unwrap();
    let path = rig.dir.path().join("slots.log");
    std::fs::remove_file(&path).unwrap();
    // The sink itself confirms silence for the fence.
    let status = rig.until("ska is silenced", |s| {
        let ska = &s["remotes"]["ska"];
        ska["remote_route_gen"].as_u64() > Some(before) && ska["playout_alive"] == false
    });
    let silenced = Instant::now();
    assert!(status["effective_target"].is_null(), "{status:#}");
    assert!(status["slot_log_error"].is_string(), "{status:#}");

    // The log returns without saying which slot is active.
    std::fs::write(&path, "free heap=42\n").unwrap();
    rig.until("the log is found", |s| s["slot_log_error"].is_null());
    thread::sleep(Duration::from_millis(300));
    assert!(rig.command("status")["effective_target"].is_null());
    assert!(rig.sinks["ska"].loudest_since(silenced) < 1e-3);

    rig.slot_log("BLE connected=1 slot=0");
    rig.until_playing("ska");
    rig.finish(0);
}

/// The owner talks on `ska` while the keyboard goes to another Mac and the board restarts.
#[test]
fn a_pinned_remote_misses_no_frame_while_the_keyboard_moves() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until_playing("ska");
    // The buffer has settled, and the first counters have arrived.
    thread::sleep(Duration::from_millis(1500));
    let before = rig.command("status");
    let start = Instant::now();
    assert_eq!(rig.command("lock ska")["route_gen"], before["route_gen"]);

    rig.switch(0, 1);
    rig.until("the keyboard has moved", |s| s["slot"] == 1);
    rig.slot_log("rst:0xc (RTC_SW_CPU_RST),boot:0x8 (SPI_FAST_FLASH_BOOT)");
    rig.until("the board restarts", |s| {
        s["slot_state"]["state"] == "rebooting"
    });
    thread::sleep(Duration::from_millis(400));
    rig.slot_log("booting into slot 1");
    rig.until("the board is back", |s| s["slot"] == 1);
    let path = rig.dir.path().join("slots.log");
    std::fs::remove_file(&path).unwrap();
    rig.until("the slot log is lost", |s| s["slot_log_error"].is_string());
    thread::sleep(Duration::from_millis(400));
    std::fs::write(&path, "booting into slot 1\n").unwrap();
    rig.until("the slot log is back", |s| s["slot"] == 1);
    thread::sleep(Duration::from_millis(400));

    let heard = rig.sinks["ska"].heard_since(start);
    let after = rig.command("status");
    let missing = heard.iter().filter(|h| h.max < 0.3).count();
    assert!(heard.len() > 120, "{}", heard.len());
    assert_eq!(missing, 0, "of {}: {after:#}", heard.len());
    assert_eq!(after["route_gen"], before["route_gen"]);
    for lost in [
        "underruns",
        "concealed_ms",
        "lost",
        "route_drops",
        "stale_drops",
        "ring_drops",
        "unsent",
    ] {
        let of = |s: &Value| s["remotes"]["ska"]["dropouts"][lost].clone();
        assert_eq!(of(&after), of(&before), "{lost}: {after:#}");
    }

    // The keyboard is on the Studio, so nobody hears anything once the route follows it.
    rig.slot_log("I (4711) omnihid: OMNIMIC cmd=follow");
    rig.until("ska is released", |s| {
        s["locked"].is_null() && s["remotes"]["ska"]["playout_alive"] == false
    });
    rig.slot_log("I (4712) omnihid: OMNIMIC cmd=pin slot=0");
    rig.until_playing("ska");
    let logs = rig.logs.lock().unwrap().join("\n");
    for (n, what) in [
        (1, "pinned to ska (slot 0), by control"),
        (2, "following the keyboard, by keyboard"),
        (3, "pinned to ska (slot 0), by keyboard"),
    ] {
        let line = format!("microphone change {n}: {what}");
        assert!(logs.contains(&line), "{logs}");
    }
    rig.assert_no_bleed();
    rig.finish(0);
}

#[test]
fn a_watcher_hears_when_a_remote_or_the_microphone_goes_away() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until_playing("ska");
    let path = rig.dir.path().join("studio/control.sock");
    let (tell, news) = std::sync::mpsc::channel();
    // It ends with the router.
    let watcher = thread::spawn(move || {
        watch(&path, |status| {
            let _ = tell.send((Instant::now(), status.clone()));
            Ok(())
        })
    });
    let until = |what: &str, done: &dyn Fn(&Value) -> bool| {
        loop {
            let (at, status) = news.recv_timeout(Duration::from_secs(10)).expect(what);
            if done(&status) {
                return at;
            }
        }
    };
    until("ska is up", &|s| s["slots"][0]["connected"] == true);

    rig.offline.store(true, Ordering::SeqCst);
    let ska = &rig.sinks["ska"];
    ska.events.store(event::SERVICE_RESTARTED, Ordering::SeqCst);
    let told = until("ska is down", &|s| s["slots"][0]["connected"] == false);
    // Long before a line would have come anyway.
    let known = rig.until("ska disconnects", |s| s["slots"][0]["connected"] == false);
    assert_eq!(known["remotes"]["ska"]["connected"], false);
    assert!(told.elapsed() < Duration::from_secs(1));
    rig.offline.store(false, Ordering::SeqCst);
    until("ska returns", &|s| s["slots"][0]["connected"] == true);

    rig.mic
        .events
        .store(event::SERVICE_RESTARTED, Ordering::SeqCst);
    until("capture stops", &|s| s["capture"]["state"] != "running");
    until("capture returns", &|s| s["capture"]["state"] == "running");
    rig.finish(1);
    let end = watcher.join().unwrap().unwrap_err();
    assert_eq!(end.kind(), io::ErrorKind::UnexpectedEof);
}

/// Serve one connection that names the Studio's overlay address, and return every overlay
/// allowlist that the sink used.
fn allowlists(authorized: Option<Ipv4Addr>) -> Vec<Vec<Ipv4Addr>> {
    let dir = tempfile::tempdir().unwrap();
    let (mut studio, remote) = UnixStream::pair().unwrap();
    let used = Arc::new(Mutex::new(Vec::new()));
    let backend = Backend {
        info: FakeBackend::device(7, sink::DEVICE, Transport::Virtual),
        device: Arc::default(),
    };
    let discover = loopback(Arc::new(AtomicBool::new(true)));
    let record = Arc::clone(&used);
    let options = sink::Options {
        lock_path: dir.path().join("sink.lock"),
        device: sink::DEVICE.into(),
        discover: Arc::new(move |overlay| {
            record.lock().unwrap().push(overlay.to_vec());
            discover(overlay)
        }),
        overlay: Vec::new(),
    };
    let (input, output) = (remote.try_clone().unwrap(), remote);
    let sink = thread::spawn(move || sink::serve(backend, input, output, options));
    assert!(matches!(
        read_frame(&mut studio).unwrap(),
        Message::Hello { .. }
    ));
    // Any address works, as every machine with a network has a route to it.
    let candidates = || {
        vec![CandidateAddr {
            ip: Ipv4Addr::new(192, 0, 2, 1).into(),
            prefix_len: 32,
            port: 9,
            if_index: 1,
            class: Class::Overlay,
        }]
    };
    let config = Message::Config {
        session_id: 1,
        secret_b64: Secret::new([1; 32]),
        codec: PCM,
        route_gen: 1,
        active: false,
        candidates: candidates(),
        sink_overlay: authorized,
    };
    write_frame(&mut studio, &config).unwrap();
    while !matches!(read_frame(&mut studio).unwrap(), Message::Ready { .. }) {}
    let update = Message::CandidatesUpdate {
        candidates: candidates(),
    };
    write_frame(&mut studio, &update).unwrap();
    // The sink looks at its interfaces again every two seconds.
    let ready = used.lock().unwrap().len();
    let deadline = Instant::now() + Duration::from_secs(5);
    while used.lock().unwrap().len() < ready + 1 {
        assert!(Instant::now() < deadline, "the sink never looked again");
        thread::sleep(Duration::from_millis(10));
    }
    studio.shutdown(Shutdown::Both).unwrap();
    sink.join().unwrap().unwrap();
    let used = used.lock().unwrap();
    used.clone()
}
#[test]
fn a_sink_binds_only_an_authorized_overlay() {
    // Being able to reach the Studio's overlay through some tunnel authorizes nothing.
    assert!(allowlists(None).iter().all(Vec::is_empty));
    let named = Ipv4Addr::new(100, 64, 0, 9);
    let used = allowlists(Some(named));
    // Before the Studio has spoken, nothing is authorized yet.
    assert!(used[0].is_empty());
    assert!(used[1..].iter().all(|ips| *ips == [named]));
}

/// `IP_TOS` of this process's UDP socket at `port` on the loopback interface.
fn tos(port: u16) -> Option<u32> {
    // SAFETY: takes no arguments.
    let limit = unsafe { libc::getdtablesize() };
    (0..limit).find_map(|fd| {
        // SAFETY: this only asks the kernel about a number that need not be open. The socket
        // that is looked for stays open for as long as the caller's rig.
        let socket = unsafe {
            if libc::fcntl(fd, libc::F_GETFD) < 0 {
                return None;
            }
            BorrowedFd::borrow_raw(fd)
        };
        let socket = SockRef::from(&socket);
        let address = socket.local_addr().ok()?.as_socket_ipv4()?;
        let ours = address == SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        (ours && socket.r#type().ok()? == Type::DGRAM).then(|| socket.tos_v4().unwrap())
    })
}
#[test]
fn both_ends_mark_their_lan_and_overlay_packets_with_dscp_ef() {
    let rig = Rig::start(REKEY_AFTER_MS);
    let connected = || {
        let wires = rig.wires.lock().unwrap();
        let both = |messages| Wire::offered(messages).len() == 2;
        wires.len() == 2 && wires.iter().all(|w| both(&w.studio) && both(&w.sink))
    };
    rig.until("both ends offer a LAN and an overlay socket", |s| {
        s["connected"].as_array().unwrap().len() == 2 && connected()
    });
    let wires = rig.wires.lock().unwrap().clone();
    for (side, messages) in wires
        .iter()
        .flat_map(|w| [("Studio", &w.studio), ("sink", &w.sink)])
    {
        let offered = Wire::offered(messages);
        for class in [Class::Lan, Class::Overlay] {
            let candidate = offered.iter().find(|c| c.class == class);
            let port = candidate.expect("a socket for each network").port;
            assert_eq!(tos(port), Some(0xb8), "{side}, {class:?}");
        }
    }
    let logs = rig.logs.lock().unwrap().clone();
    assert!(!logs.iter().any(|l| l.contains("DSCP")), "{logs:#?}");
    rig.finish(0);
}

#[test]
fn audio_survives_rekeying_and_the_loss_of_the_lan() {
    let rig = Rig::start(400);
    rig.until_playing("ska");
    rig.until("the key changes twice", |s| {
        s["remotes"]["ska"]["rekeys"].as_u64() >= Some(2)
    });
    rig.lan.store(false, Ordering::SeqCst);
    let status = rig.until("audio moves to the overlay", |s| {
        let ska = &s["remotes"]["ska"];
        ska["path_kind"] == "overlay" && ska["playout_alive"] == true
    });
    assert_eq!(status["remotes"]["ska"]["reconnects"], 0, "{status:#}");
    let moved = Instant::now();
    thread::sleep(Duration::from_millis(300));
    assert!(rig.sinks["ska"].loudest_since(moved) > 0.35);

    rig.lan.store(true, Ordering::SeqCst);
    let status = rig.until("audio returns to the LAN", |s| {
        let ska = &s["remotes"]["ska"];
        ska["path_kind"] == "lan" && ska["playout_alive"] == true
    });
    assert_eq!(status["remotes"]["ska"]["reconnects"], 0, "{status:#}");
    // Neither keys nor their encoding belong in the log.
    let logs = rig.logs.lock().unwrap().join("\n");
    assert!(!logs.contains("secret"), "{logs}");
    rig.finish(0);
}

/// Both ends look at their interfaces every two seconds, which may take long on a busy Mac.
#[test]
fn slow_discovery_does_not_interrupt_audio() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until_playing("ska");
    thread::sleep(Duration::from_millis(500));
    rig.slow.store(1000, Ordering::SeqCst);
    let slow = Instant::now();
    thread::sleep(Duration::from_millis(4500));
    rig.slow.store(0, Ordering::SeqCst);
    let heard = rig.sinks["ska"].heard_since(slow);
    let quiet = heard.iter().filter(|h| h.max < AUDIBLE).count();
    assert!(quiet * 20 < heard.len(), "{quiet} of {}", heard.len());
    rig.finish(0);
}

/// The log says when a sink dropped out, and which one.
#[test]
fn a_hanging_sink_is_logged_with_its_origin() {
    let rig = Rig::start(REKEY_AFTER_MS);
    rig.until_playing("ska");
    thread::sleep(Duration::from_millis(1000));
    rig.sinks["ska"].stall.store(200, Ordering::SeqCst);
    let status = rig.until("the dropout is reported", |s| {
        s["remotes"]["ska"]["recent_dropouts"]["intervals"] == 1
    });
    let ska = &status["remotes"]["ska"];
    assert!(
        ska["dropouts"]["sink_pause_max_ms"].as_f64() >= Some(200.),
        "{ska}"
    );
    assert_eq!(ska["recent_dropouts"]["sink"], 1, "{ska}");
    assert_eq!(status["remotes"]["vana"]["recent_dropouts"]["intervals"], 0);
    let logs = rig.logs.lock().unwrap().join("\n");
    assert_eq!(logs.matches("dropouts ").count(), 1, "{logs}");
    assert!(logs.contains("dropouts ska from "), "{logs}");
    rig.finish(0);
}

/// Answers for the remotes' binaries. The loopback records what the device last played.
struct Remotes {
    sinks: BTreeMap<&'static str, Arc<Device>>,
    /// What macOS says about the microphone on `vana`.
    vana_access: &'static str,
}
impl Runner for Remotes {
    fn run(&self, call: &Call) -> io::Result<Reply> {
        let [.., alias, command] = &*call.args else {
            panic!("{call:?}")
        };
        let stdout = if command.ends_with("--version") {
            format!("omnimic {VERSION}")
        } else {
            assert!(command.ends_with("sink --probe-input 1"), "{command}");
            let access = match &**alias {
                "vana" => self.vana_access,
                _ => "authorized",
            };
            let recent = Instant::now() - Duration::from_millis(200);
            let heard = f64::from(self.sinks[&**alias].loudest_since(recent));
            let authorized = access == "authorized";
            let peak = if authorized { heard } else { 0. };
            serde_json::json!({
                "ok": authorized,
                "authorization": access,
                "rms": peak / std::f64::consts::SQRT_2,
                "peak": peak,
                "samples": if authorized { 48_000 } else { 0 },
                "error": null,
            })
            .to_string()
        };
        Ok(Reply {
            code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }
}
/// The tone, the router, the sinks and the tier 1 meter are real. Only SSH and the devices
/// are not.
fn run_selftest(vana_access: &'static str) -> (Outcome, String) {
    let dir = tempfile::tempdir().unwrap();
    let sinks: BTreeMap<_, _> = ["ska", "vana"].map(|n| (n, Arc::default())).into();
    let layout = Layout {
        home: dir.path().join("home"),
        uid: 501,
    };
    let wiring = Wiring {
        launch: fake_ssh(
            dir.path().into(),
            sinks.clone(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        ),
        discover: loopback(Arc::new(AtomicBool::new(true))),
    };
    let runner = Remotes { sinks, vana_access };
    let said = Mutex::new(String::new());
    let say = |line: &str| *said.lock().unwrap() += &format!("{line}\n");
    let ops = Ops {
        runner: &runner,
        layout: &layout,
        timing: Timing::default(),
        say: &say,
    };
    let outcome = selftest::selftest(&ops, Config::default(), wiring, Arc::new(|_| {})).unwrap();
    (outcome, said.into_inner().unwrap())
}
#[test]
fn selftest_measures_the_tone_on_exactly_one_remote() {
    let (outcome, said) = run_selftest("authorized");
    assert_eq!(outcome, Outcome::Passed, "{said}");
    // Two tones, two remotes, two tiers, and the DSP contract.
    assert_eq!(said.matches("ok  ").count(), 9, "{said}");
}
#[test]
fn selftest_tells_withheld_recordings_from_bad_routing() {
    let (outcome, said) = run_selftest("denied");
    assert_eq!(outcome, Outcome::TccZeroed, "{said}");
    assert!(said.contains(selftest::TCC_ZEROED), "{said}");
}
