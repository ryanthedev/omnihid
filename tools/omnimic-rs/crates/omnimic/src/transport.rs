//! Studio end of one remote: the SSH control channel and its UDP media path.
use crate::{
    denoise::Realtime,
    losses::{Count, Losses, Peak},
    net::{Discover, Endpoint, Wakeup, candidates, now_ms, now_ns, now_us, refresh_logged, wait},
    proto::{
        crypto::{REKEY_MS, REKEY_SEQ, Secret, Session, Sessions},
        handshake::{CandidateAddr, Class, Message, VERSION, read_frame, write_frame},
        packet::*,
        telemetry::{PLAYING, Send as Flow, Telemetry, playout_alive},
    },
    realtime::Schedule,
    state::Routing,
};
use rtrb::Consumer;
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

pub use crate::net::{Interface, discover};

/// Longer than a sink goes on playing without new audio, so that one which cannot confirm
/// silence has certainly fallen silent.
pub const SILENCE_LEASE_MS: u64 = 500;
const HEARTBEAT_MS: u64 = 20;
const STANDBY_PROBE_MS: u64 = 250;
/// Recovery needs ten LAN replies no more than 250 ms apart.
const RECOVERY_PROBE_MS: u64 = 200;
const BURST: u32 = 3;
const REFRESH_MS: u64 = 2000;
/// Instead, after a packet could not be sent.
const HURRY_MS: u64 = 200;
/// Older audio is not live any more. The sink cannot tell, as it only knows arrival times.
const MAX_AGE_NS: u64 = 250_000_000;
/// Time from capture to sending that needs no explanation besides the delay of processing:
/// 10 ms to fill a frame, about as much for the device's buffer, and some for scheduling.
const PUNCTUAL_NS: u64 = 30_000_000;
/// By then, every other receiver is silent and a route is open.
const ROUTE_SETTLED_MS: u64 = SILENCE_LEASE_MS + 200;
const REKEY_CONFIRM_MS: u64 = 10_000;
const HELLO_TIMEOUT: Duration = Duration::from_secs(20);
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(5);

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For real-time threads, which must not wait for a reader that the scheduler has paused.
fn lock_now<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Per-slot standing readiness floor shared between remote transports and the RT DSP thread.
/// Updated for slot `s` whenever remote `s` transitions to `Ready` at `ready_ns` (`0` = none).
/// Because each slot has its own floor, a standby remote becoming ready never disturbs an
/// unrelated active target or local mic.
#[derive(Default)]
pub struct ReconnectSignal {
    ready_floor_ns: [AtomicU64; 4],
}
impl ReconnectSignal {
    pub fn notify(&self, slot: u8, ready_ns: u64) {
        if let Some(floor) = self.ready_floor_ns.get(slot as usize) {
            floor.store(ready_ns, Ordering::Release);
        }
    }
    pub fn ready_floor(&self, slot: Option<u8>) -> u64 {
        slot.and_then(|s| self.ready_floor_ns.get(s as usize))
            .map_or(0, |a| a.load(Ordering::Acquire))
    }
}

/// One processed 10 ms frame bound to a route.
#[derive(Clone, Copy)]
pub struct Pcm {
    pub route_gen: u32,
    /// When its oldest contributing sample was captured, on the clock of [`now_ns`].
    pub captured_ns: u64,
    /// Lower bound on all audio present in the pipeline's wet state epoch
    /// (`epoch_oldest_ns.min(captured_ns)` when wet denoising is active, or `captured_ns` otherwise).
    pub state_epoch_ns: u64,
    pub timestamp: u64,
    pub samples: [i16; 480],
}

/// The remote's health as last reported over the authenticated path.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoteStatus {
    pub connected: bool,
    pub sink_backend: Option<&'static str>,
    pub route_ip: Option<Ipv4Addr>,
    pub path_kind: Option<&'static str>,
    pub rtt_ms: Option<f64>,
    /// Per path, whichever is in use. `None` unless the sink answered on it recently.
    pub lan_rtt_ms: Option<f64>,
    pub overlay_rtt_ms: Option<f64>,
    pub jitter_ms: f64,
    pub loss_pct: f64,
    pub underruns: u32,
    pub overflows: u32,
    pub late: u32,
    pub reordered: u32,
    pub concealed_samples: u32,
    pub caught_up_samples: u32,
    pub discarded_samples: u32,
    pub depth_ms: f64,
    /// How long audio waits in the sink, including what is still missing.
    pub latency_ms: f64,
    pub target_ms: f64,
    pub playout_alive: bool,
    pub render_alive: bool,
    pub remote_route_gen: u32,
    pub reconnects: u64,
    pub rekeys: u64,
    pub last_error: Option<String>,
}
/// Recent round trips on one path, each measured by an authenticated reply.
#[derive(Debug, Clone, Default)]
pub struct RoundTrips {
    /// All of them so far, so that a reader can tell which of `recent` are new.
    pub count: u64,
    pub recent_us: VecDeque<u64>,
}
impl RoundTrips {
    /// About ten seconds of heartbeats.
    const KEEP: usize = 512;
    fn push(&mut self, us: u64) {
        if self.recent_us.len() == Self::KEEP {
            self.recent_us.pop_front();
        }
        self.recent_us.push_back(us);
        self.count += 1;
    }
}
/// What a sink had written to its device when it was asked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Energy {
    id: u32,
    pub power: f64,
    pub samples: u64,
}
pub struct Remote {
    pub name: String,
    pub slot: u8,
    /// Newest generation for which the sink confirmed that it rendered silence.
    silent_gen: AtomicU32,
    /// Time audio was last committed to this remote. Zero means never.
    last_audio_ms: AtomicU64,
    status: Mutex<RemoteStatus>,
    /// By path: LAN, then overlay.
    round_trips: Mutex<[RoundTrips; 2]>,
    meter_wanted: AtomicU32,
    energy: Mutex<Option<Energy>>,
    pub losses: Arc<Losses>,
}
impl Remote {
    pub fn new(name: String, slot: u8) -> Self {
        Self {
            name,
            slot,
            silent_gen: AtomicU32::new(0),
            last_audio_ms: AtomicU64::new(0),
            status: Mutex::default(),
            round_trips: Mutex::default(),
            meter_wanted: AtomicU32::new(0),
            energy: Mutex::default(),
            losses: Arc::default(),
        }
    }
    /// LAN, then overlay.
    pub fn round_trips(&self) -> [RoundTrips; 2] {
        lock(&self.round_trips).clone()
    }
    /// Ask the sink what its render callback has written to the device so far.
    pub fn energy(&self, timeout: Duration) -> io::Result<Energy> {
        let id = self.meter_wanted.fetch_add(1, Ordering::SeqCst) + 1;
        let until = Instant::now() + timeout;
        while Instant::now() < until {
            if let Some(energy) = lock(&self.energy).filter(|e| e.id == id) {
                return Ok(energy);
            }
            thread::sleep(TICK);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{} did not report its output level", self.name),
        ))
    }
    pub fn status(&self) -> RemoteStatus {
        lock(&self.status).clone()
    }
    /// Whether this remote can no longer play audio from before `generation`.
    pub(crate) fn silenced(&self, generation: u32, now: u64) -> bool {
        let last = self.last_audio_ms.load(Ordering::SeqCst);
        last == 0
            || self.silent_gen.load(Ordering::SeqCst) >= generation
            || now.saturating_sub(last) >= SILENCE_LEASE_MS
    }
    #[cfg(test)]
    pub(crate) fn record_audio_for_test(&self, now_ms: u64) {
        self.last_audio_ms.store(now_ms, Ordering::SeqCst);
    }
    #[cfg(test)]
    pub(crate) fn confirm_silence_for_test(&self, generation: u32) {
        self.silent_gen.fetch_max(generation, Ordering::SeqCst);
    }
}

/// Tracks Studio's local virtual mic handoff state so remotes and the local producer
/// share the same silence-acknowledgement and `SILENCE_LEASE_MS` lease protocol.
pub struct LocalHandoff {
    exclusive: bool,
    silent_gen: AtomicU32,
    last_audio_ms: AtomicU64,
    pub losses: Arc<Losses>,
}
impl LocalHandoff {
    pub fn new(exclusive: bool) -> Self {
        Self {
            exclusive,
            silent_gen: AtomicU32::new(0),
            last_audio_ms: AtomicU64::new(0),
            losses: Arc::default(),
        }
    }
    pub fn note_audio(&self, now_ms: u64) {
        self.last_audio_ms.store(now_ms, Ordering::SeqCst);
    }
    pub fn mark_silenced(&self, generation: u32) {
        self.silent_gen.fetch_max(generation, Ordering::SeqCst);
    }
    pub fn silenced(&self, generation: u32, now_ms: u64) -> bool {
        if !self.exclusive {
            return true;
        }
        let last = self.last_audio_ms.load(Ordering::SeqCst);
        last == 0
            || self.silent_gen.load(Ordering::SeqCst) >= generation
            || now_ms.saturating_sub(last) >= SILENCE_LEASE_MS
    }
}

/// A running control channel to a sink.
pub struct Link {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Ends the channel so that both halves fail.
    pub close: Box<dyn FnOnce() + Send>,
}
pub type Launch = Arc<dyn Fn(&str) -> io::Result<Link> + Send + Sync>;

/// Arguments for `ssh`. Nothing secret may appear here.
pub fn ssh_args(alias: &str, remote_bin: &str) -> Vec<String> {
    [
        "-T",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oServerAliveInterval=5",
        "-oServerAliveCountMax=2",
        "-oControlPath=none",
        alias,
        "exec",
        remote_bin,
        "sink",
        "--udp",
    ]
    .map(String::from)
    .into()
}
pub fn ssh(remote_bin: String, log: Log) -> Launch {
    Arc::new(move |alias| {
        let mut child = Command::new("/usr/bin/ssh")
            .args(ssh_args(alias, &remote_bin))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let missing = || io::Error::other("ssh pipe is missing");
        let writer = child.stdin.take().ok_or_else(missing)?;
        let reader = child.stdout.take().ok_or_else(missing)?;
        let errors = child.stderr.take().ok_or_else(missing)?;
        let (log, alias) = (Arc::clone(&log), alias.to_owned());
        thread::spawn(move || {
            for line in BufReader::new(errors).lines().map_while(Result::ok) {
                let line: String = line.chars().take(300).collect();
                log(&format!("{alias}: {line}"));
            }
        });
        Ok(Link {
            reader: Box::new(reader),
            writer: Box::new(writer),
            close: Box::new(move || {
                // Both fail only if ssh has already exited.
                let _ = child.kill();
                let _ = child.wait();
            }),
        })
    })
}

/// Everything a remote's threads need for as long as the router runs.
pub struct Transport {
    pub alias: String,
    pub remote: Arc<Remote>,
    /// Every remote, to confirm the previous one is silent.
    pub remotes: Vec<Arc<Remote>>,
    /// Studio's local virtual mic handoff state.
    pub local_handoff: Arc<LocalHandoff>,
    pub routing: Arc<Routing>,
    pub reconnect: Arc<ReconnectSignal>,
    pub launch: Launch,
    pub discover: Discover,
    /// All configured overlay addresses, and the one that belongs to this remote.
    pub overlay: Vec<Ipv4Addr>,
    pub remote_overlay: Option<Ipv4Addr>,
    pub prefer_lan: bool,
    pub rekey_after_ms: u64,
    /// Delay of the processing before this.
    pub latency_ns: u64,
    /// For the thread that sends and receives audio.
    pub schedule: Arc<Schedule>,
    pub log: Log,
    pub stop: Arc<AtomicBool>,
}
/// Leaves a minute to install the new key before the old one is refused.
pub const REKEY_AFTER_MS: u64 = REKEY_MS - 60_000;
const REKEY_AFTER_SEQ: u32 = REKEY_SEQ - 100_000;

fn protocol(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}
fn wire(error: Error) -> io::Error {
    io::Error::other(format!("media session failed: {error:?}"))
}
fn new_secret() -> io::Result<(u64, Secret)> {
    let random = |e: getrandom::Error| io::Error::other(e.to_string());
    let mut id = [0; 8];
    getrandom::getrandom(&mut id).map_err(random)?;
    Ok((u64::from_ne_bytes(id), Secret::random().map_err(random)?))
}

impl Transport {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    /// Keep the remote connected until the router stops.
    pub fn run(self, mut audio: Consumer<Pcm>, wakeup: Wakeup) {
        let mut backoff = Duration::from_millis(250);
        while !self.stopped() {
            let started = Instant::now();
            let result = self.connection(&mut audio, &wakeup);
            if self.stopped() {
                break;
            }
            let reason = result.map_or_else(|e| e.to_string(), |()| "sink closed".into());
            (self.log)(&format!("{} disconnected: {reason}", self.remote.name));
            {
                let mut status = lock(&self.remote.status);
                *status = RemoteStatus {
                    reconnects: status.reconnects + 1,
                    rekeys: status.rekeys,
                    last_error: Some(reason),
                    ..RemoteStatus::default()
                };
            }
            if started.elapsed() > Duration::from_secs(10) {
                backoff = Duration::from_millis(250);
            }
            let until = Instant::now() + backoff;
            while !self.stopped() && Instant::now() < until {
                thread::sleep(Duration::from_millis(20));
            }
            backoff = (backoff * 2).min(Duration::from_secs(5));
        }
    }
    fn connection(&self, audio: &mut Consumer<Pcm>, wakeup: &Wakeup) -> io::Result<()> {
        let Link {
            mut reader,
            mut writer,
            close,
        } = (self.launch)(&self.alias)?;
        let (incoming, inbox) = mpsc::channel();
        let (outbox, outgoing) = mpsc::channel::<Message>();
        let read = thread::spawn(move || {
            while let Ok(message) = read_frame(&mut reader) {
                if incoming.send(message).is_err() {
                    break;
                }
            }
        });
        // SSH can stall, so the media thread never writes to it directly.
        let write = thread::spawn(move || {
            for message in outgoing {
                if write_frame(&mut writer, &message).is_err() {
                    break;
                }
            }
        });
        let result = self.converse(&inbox, outbox, audio, wakeup);
        close();
        // Closing makes both halves fail, so neither thread outlives its connection.
        let ended = read.join().is_ok() & write.join().is_ok();
        assert!(ended, "control thread panicked");
        result
    }
    /// Wait for a message, giving up on EOF, on timeout and when the router stops.
    fn expect(&self, inbox: &Receiver<Message>, timeout: Duration) -> io::Result<Message> {
        let until = Instant::now() + timeout;
        while !self.stopped() && Instant::now() < until {
            match inbox.recv_timeout(Duration::from_millis(50)) {
                Ok(message) => return Ok(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(protocol("SSH closed during the handshake"));
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "sink handshake timed out",
        ))
    }
    fn converse(
        &self,
        inbox: &Receiver<Message>,
        outbox: Sender<Message>,
        audio: &mut Consumer<Pcm>,
        wakeup: &Wakeup,
    ) -> io::Result<()> {
        let Message::Hello {
            version,
            codecs,
            candidates: mut theirs,
        } = self.expect(inbox, HELLO_TIMEOUT)?
        else {
            return Err(protocol("sink did not send a Hello"));
        };
        if version != VERSION {
            let what = format!(
                "sink speaks version {version}, but this router speaks {VERSION}: run omnimic deploy"
            );
            return Err(protocol(&what));
        }
        if !codecs.contains(&PCM) {
            return Err(protocol("sink does not support PCM"));
        }
        let mut endpoints = Vec::new();
        refresh_logged(&mut endpoints, &self.discover, &self.overlay, &*self.log)?;
        let (session_id, secret) = new_secret()?;
        let session = Session::new(&secret, session_id, true, now_ms());
        let route = self.routing.load();
        // A silenced generation can never play, so do not silence one meant for this sink.
        let mine = route.effective_target == Some(self.remote.slot);
        let hello = Message::Config {
            session_id,
            secret_b64: secret,
            codec: PCM,
            route_gen: route.route_gen - u32::from(mine),
            active: false,
            candidates: candidates(&endpoints),
            sink_overlay: self.remote_overlay,
        };
        let closed = |_| protocol("SSH closed during the handshake");
        outbox.send(hello).map_err(closed)?;
        let ready_by = Instant::now() + READY_TIMEOUT;
        let device = loop {
            let left = ready_by.saturating_duration_since(Instant::now());
            match self.expect(inbox, left)? {
                Message::CandidatesUpdate { candidates } => theirs = candidates,
                Message::Ready {
                    device_uid,
                    render_callbacks: 1..,
                } => break device_uid,
                _ => return Err(protocol("sink did not become ready")),
            }
        };
        // Whatever the ring still holds was captured for a connection that is gone.
        let ready_ns = now_ns();
        self.reconnect.notify(self.remote.slot, ready_ns);
        let sink_backend = if device == omnimic_ring::OMNIMIC_UID {
            "shm_driver"
        } else {
            "hal_playback"
        };
        (self.log)(&format!(
            "{} ready on {device} ({sink_backend})",
            self.remote.name
        ));

        let (forward, orders) = mpsc::channel();
        let (ended, wishes) = (AtomicBool::new(false), Wishes::default());
        let (asking, mut asked) = (outbox.clone(), 0);
        let mut media = Media::new(
            self,
            &wishes,
            endpoints.clone(),
            theirs,
            (session_id, session),
            outbox,
            ready_ns,
            sink_backend,
        );
        let mut refreshed = now_ms();
        thread::scope(|scope| {
            let (ended, wishes) = (&ended, &wishes);
            let media = scope.spawn(move || {
                let result = media.run(audio, wakeup, &orders, ended);
                // Until the next connection, nobody takes audio.
                self.remote.losses.set_open(false);
                ended.store(true, Ordering::Relaxed);
                result
            });
            let result = loop {
                if self.stopped() || ended.load(Ordering::Relaxed) {
                    break Ok(());
                }
                let id = self.remote.meter_wanted.load(Ordering::SeqCst);
                if id != asked {
                    asked = id;
                    if asking.send(Message::MeterRequest { id }).is_err() {
                        break Err(protocol("SSH stopped accepting control messages"));
                    }
                }
                // The media thread only disappears after setting `ended`.
                let order = |order| drop(forward.send(order));
                let now = now_ms();
                let hurry = wishes.refresh.load(Ordering::Relaxed);
                if now - refreshed >= if hurry { HURRY_MS } else { REFRESH_MS } {
                    refreshed = now;
                    wishes.refresh.store(false, Ordering::Relaxed);
                    match refresh_logged(&mut endpoints, &self.discover, &self.overlay, &*self.log)
                    {
                        Ok(true) => {
                            order(Order::Endpoints(endpoints.clone()));
                            let candidates = candidates(&endpoints);
                            if asking
                                .send(Message::CandidatesUpdate { candidates })
                                .is_err()
                            {
                                break Err(protocol("SSH stopped accepting control messages"));
                            }
                        }
                        Ok(false) => {}
                        Err(e) => break Err(e),
                    }
                }
                if wishes.key.swap(false, Ordering::Relaxed) {
                    let (session_id, secret_b64) = match new_secret() {
                        Ok(new) => new,
                        Err(e) => break Err(e),
                    };
                    // First to the media thread, which must recognize the sink's answers.
                    let session = Session::new(&secret_b64, session_id, true, now);
                    order(Order::Key(session_id, session));
                    let rekey = Message::Rekey {
                        session_id,
                        secret_b64,
                    };
                    if asking.send(rekey).is_err() {
                        break Err(protocol("SSH stopped accepting control messages"));
                    }
                }
                match inbox.recv_timeout(Duration::from_millis(50)) {
                    Ok(Message::CandidatesUpdate { candidates }) => {
                        order(Order::Candidates(candidates));
                    }
                    Ok(Message::Meter { id, power, samples }) => {
                        *lock(&self.remote.energy) = Some(Energy { id, power, samples });
                    }
                    Ok(_) => break Err(protocol("unexpected control message")),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break Ok(()),
                }
            };
            ended.store(true, Ordering::Relaxed);
            media.join().expect("media thread panicked").and(result)
        })
    }
}

/// What the control thread hands to the media thread.
enum Order {
    /// Where the sink can be reached.
    Candidates(Vec<CandidateAddr>),
    /// Our own sockets.
    Endpoints(Vec<Arc<Endpoint>>),
    Key(u64, Session),
}
/// What the media thread leaves to the control thread, because it may block or take long.
#[derive(Default)]
struct Wishes {
    /// Look at the interfaces again soon.
    refresh: AtomicBool,
    /// Make a new key.
    key: AtomicBool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pair {
    endpoint: usize,
    peer: SocketAddrV4,
}
/// Usable (local socket, remote address) pairs. LAN peers must share a subnet with one of
/// our LAN interfaces. The only overlay peer is the configured one.
fn pair(
    endpoints: &[Arc<Endpoint>],
    theirs: &[CandidateAddr],
    remote_overlay: Option<Ipv4Addr>,
    prefer_lan: bool,
) -> (Vec<Pair>, Option<Pair>) {
    let (mut lan, mut overlay) = (Vec::new(), None);
    for (endpoint, ours) in endpoints.iter().enumerate() {
        for their in theirs.iter().filter(|c| c.port != 0) {
            let IpAddr::V4(ip) = their.ip else { continue };
            let found = Pair {
                endpoint,
                peer: SocketAddrV4::new(ip, their.port),
            };
            match (ours.interface.class, their.class) {
                (Class::Lan, Class::Lan) if ours.interface.contains(ip) => lan.push(found),
                (Class::Overlay, Class::Overlay) if remote_overlay == Some(ip) => {
                    overlay = Some(found);
                }
                _ => {}
            }
        }
    }
    if !prefer_lan && overlay.is_some() {
        lan.clear();
    }
    (lan, overlay)
}

/// Whether audio belongs to the connection that began at `ready_ns` and is recent.
pub(crate) fn live(captured_ns: u64, ready_ns: u64, now_ns: u64) -> bool {
    captured_ns >= ready_ns && now_ns.saturating_sub(captured_ns) < MAX_AGE_NS
}

/// Whether audio (including any wet denoiser state epoch) belongs to the connection
/// that began at `ready_ns` and the frame itself is recent.
pub(crate) fn live_epoch(
    captured_ns: u64,
    state_epoch_ns: u64,
    ready_ns: u64,
    now_ns: u64,
) -> bool {
    state_epoch_ns >= ready_ns && live(captured_ns, ready_ns, now_ns)
}

#[derive(Clone, Copy, Default)]
struct Sent {
    seq: u32,
    flags: u8,
    path: u8,
    at_us: u64,
    challenge: u64,
}
const OUTSTANDING: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Silent,
    /// This remote is next, once every other one is known to be silent.
    Waiting,
    Active,
}

/// The dedicated UDP media and probe loop. It is real-time, so it never does anything that
/// may block.
struct Media<'a> {
    shared: &'a Transport,
    wishes: &'a Wishes,
    control: Sender<Message>,
    endpoints: Vec<Arc<Endpoint>>,
    theirs: Vec<CandidateAddr>,
    lan: Vec<Pair>,
    lan_index: usize,
    overlay: Option<Pair>,
    sessions: Sessions,
    session_id: u64,
    session_since: u64,
    next_seq: u32,
    /// Offered to the sink, which confirms by using it.
    pending: Option<(u64, Session, u64)>,
    key_wanted: bool,
    /// Keys changed since the status was last published.
    rekeys: u64,
    /// Round trips by path that are not in `Remote::round_trips` yet.
    trips: Vec<(usize, u64)>,
    paths: Telemetry,
    flow: Flow,
    sent: Box<[Sent]>,
    /// When the sink became ready. Earlier audio is not for this connection.
    ready_ns: u64,
    sink_backend: &'static str,
    generation: Option<u32>,
    phase: Phase,
    burst: (u32, u32, u64),
    probed: [u64; 2],
    heartbeat: u64,
    ack: Option<(u64, u32, AckPayload)>,
    /// The sink's counters have been added up to here.
    counted: AckPayload,
    /// Lost packets counted so far, or that belong to an earlier route.
    lost: u32,
    /// Generation and time of the last frame sent.
    last_sent: Option<(u32, u64)>,
    /// When the current generation began.
    routed: u64,
    srtt_us: [Option<f64>; 2],
    /// When each path last answered.
    answered: [u64; 2],
    loss_base: (u64, u32, u32),
    loss_pct: f64,
}
fn slot(path: u8) -> usize {
    usize::from(path == OVERLAY)
}
impl<'a> Media<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        shared: &'a Transport,
        wishes: &'a Wishes,
        endpoints: Vec<Arc<Endpoint>>,
        theirs: Vec<CandidateAddr>,
        (session_id, session): (u64, Session),
        control: Sender<Message>,
        ready_ns: u64,
        sink_backend: &'static str,
    ) -> Self {
        let now = now_ms();
        let mut media = Self {
            shared,
            wishes,
            control,
            endpoints,
            theirs,
            lan: Vec::new(),
            lan_index: 0,
            overlay: None,
            sessions: Sessions::new(session),
            session_id,
            session_since: now,
            next_seq: 0,
            pending: None,
            key_wanted: false,
            rekeys: 0,
            trips: Vec::with_capacity(64),
            paths: Telemetry::new(now),
            flow: Flow::Lan,
            sent: vec![Sent::default(); OUTSTANDING].into(),
            ready_ns,
            sink_backend,
            generation: None,
            phase: Phase::Silent,
            burst: (0, 0, 0),
            probed: [0; 2],
            heartbeat: 0,
            ack: None,
            counted: AckPayload::default(),
            lost: 0,
            last_sent: None,
            routed: now,
            srtt_us: [None; 2],
            answered: [0; 2],
            loss_base: (now, 0, 0),
            loss_pct: 0.,
        };
        media.pair();
        media
    }
    fn pair(&mut self) {
        let shared = self.shared;
        (self.lan, self.overlay) = pair(
            &self.endpoints,
            &self.theirs,
            shared.remote_overlay,
            shared.prefer_lan,
        );
        self.lan_index = 0;
    }
    fn route(&self, path: u8) -> Option<Pair> {
        if path == LAN {
            self.lan.get(self.lan_index).copied()
        } else {
            self.overlay
        }
    }
    fn run(
        &mut self,
        audio: &mut Consumer<Pcm>,
        wakeup: &Wakeup,
        orders: &Receiver<Order>,
        ended: &AtomicBool,
    ) -> io::Result<()> {
        self.shared.schedule.enter();
        while !ended.load(Ordering::Relaxed) {
            wait(&self.endpoints, wakeup, TICK)?;
            while let Ok(order) = orders.try_recv() {
                self.obey(order);
            }
            self.receive()?;
            let now = now_ms();
            self.sessions.expire(now);
            self.follow_route(now)?;
            self.flow = self.paths.tick(now);
            while let Ok(pcm) = audio.pop() {
                self.audio(&pcm)?;
            }
            self.probe(now)?;
            self.rekey(now)?;
            self.publish(now);
        }
        Ok(())
    }
    fn obey(&mut self, order: Order) {
        match order {
            Order::Candidates(theirs) => {
                self.theirs = theirs;
                self.pair();
            }
            Order::Endpoints(endpoints) => {
                self.endpoints = endpoints;
                self.pair();
            }
            Order::Key(id, session) => {
                self.key_wanted = false;
                self.pending = Some((id, session, now_ms()));
            }
        }
    }
    fn tell(&self, message: Message) -> io::Result<()> {
        let closed = |_| protocol("SSH stopped accepting control messages");
        self.control.send(message).map_err(closed)
    }
    /// Seal and send one packet, and tell whether it left. An unreachable path is left to
    /// path selection.
    fn send(&mut self, flags: u8, path: u8, generation: u32, body: Body<'_>) -> io::Result<bool> {
        let Some(route) = self.route(path) else {
            return Ok(false);
        };
        let mut packet = [0; AUDIO_SIZE];
        let (size, timestamp, challenge) = match body {
            Body::Empty => (0, 0, 0),
            Body::Challenge => {
                let mut challenge = [0; 8];
                getrandom::getrandom(&mut challenge)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                packet[HEADER..HEADER + 8].copy_from_slice(&challenge);
                (8, 0, u64::from_be_bytes(challenge))
            }
            Body::Pcm(pcm) => {
                let (bytes, _) = packet[HEADER..].as_chunks_mut::<2>();
                for (bytes, sample) in bytes.iter_mut().zip(&pcm.samples) {
                    *bytes = sample.to_le_bytes();
                }
                (960, pcm.timestamp, 0)
            }
        };
        let header = Header {
            flags,
            codec: if flags == AUDIO { PCM } else { CONTROL },
            path_id: path,
            session_id: 0,
            route_gen: generation,
            seq: 0,
            timestamp_samples: timestamp,
        };
        let packet = &mut packet[..HEADER + size + TAG];
        let session = self.sessions.current();
        let header = session.seal(header, packet, now_ms()).map_err(wire)?;
        self.next_seq = header.seq + 1;
        self.sent[header.seq as usize % OUTSTANDING] = Sent {
            seq: header.seq,
            flags,
            path,
            at_us: now_us(),
            challenge,
        };
        let endpoint = &self.endpoints[route.endpoint];
        if endpoint.socket.send_to(packet, route.peer).is_err() {
            // The interface may have changed.
            self.wishes.refresh.store(true, Ordering::Relaxed);
            // Probing a path that is down fails all the time and loses no audio.
            if flags == AUDIO {
                self.shared.remote.losses.add(Count::SendErrors, 1);
            }
            return Ok(false);
        }
        Ok(true)
    }
    /// Send on the path or paths selected for live traffic.
    fn broadcast(&mut self, flags: u8, generation: u32, body: Body<'_>) -> io::Result<bool> {
        let mut left = false;
        if self.flow != Flow::Overlay {
            left |= self.send(flags, LAN, generation, body)?;
        }
        if self.flow != Flow::Lan {
            left |= self.send(flags, OVERLAY, generation, body)?;
        }
        Ok(left)
    }
    /// Fence the sink on every route change, and open it only when it is this remote's turn
    /// and no other remote can still be playing.
    fn follow_route(&mut self, now: u64) -> io::Result<()> {
        let shared = self.shared;
        let route = shared.routing.load();
        let generation = route.route_gen;
        if self.generation.replace(generation) != Some(generation) {
            let mine = route.effective_target == Some(shared.remote.slot);
            // A silenced generation never plays again. End the previous one instead when
            // this sink is about to play the new one.
            let quiet = generation - u32::from(mine);
            self.phase = if mine { Phase::Waiting } else { Phase::Silent };
            self.routed = now;
            shared.remote.losses.set_open(false);
            self.burst = (quiet, BURST, now);
            self.tell(Message::RouteFence {
                route_gen: quiet,
                active: false,
            })?;
        }
        let (quiet, left, due) = self.burst;
        if left > 0 && now >= due {
            // Spread the copies out, so that one lost moment cannot take all of them.
            self.burst = (quiet, left - 1, now + 5);
            self.send(SILENCE, LAN, quiet, Body::Empty)?;
            self.send(SILENCE, OVERLAY, quiet, Body::Empty)?;
        }
        if self.phase == Phase::Waiting
            && shared
                .remotes
                .iter()
                .filter(|r| r.slot != shared.remote.slot)
                .all(|r| r.silenced(generation, now))
            && shared.local_handoff.silenced(generation, now)
        {
            self.phase = Phase::Active;
            shared.remote.losses.set_open(true);
            self.tell(Message::RouteFence {
                route_gen: generation,
                active: true,
            })?;
        }
        Ok(())
    }
    fn audio(&mut self, pcm: &Pcm) -> io::Result<()> {
        let losses = &self.shared.remote.losses;
        if self.phase != Phase::Active || self.generation != Some(pcm.route_gen) {
            if self.generation == Some(pcm.route_gen)
                && now_ms().saturating_sub(self.routed) >= ROUTE_SETTLED_MS
            {
                losses.add(Count::RouteDrops, 1);
            }
            return Ok(());
        }
        let now = now_ns();
        if !live_epoch(pcm.captured_ns, pcm.state_epoch_ns, self.ready_ns, now) {
            // Audio from before this connection is never sent, and is no loss.
            if pcm.captured_ns >= self.ready_ns {
                losses.add(Count::StaleDrops, 1);
            }
            return Ok(());
        }
        // Commit before the final route check. Whoever takes over after a later route
        // change is then certain to see this and wait.
        let remote = &self.shared.remote;
        remote.last_audio_ms.store(now_ms(), Ordering::SeqCst);
        if self.shared.routing.load().route_gen != pcm.route_gen {
            return Ok(());
        }
        let left = self.broadcast(AUDIO, pcm.route_gen, Body::Pcm(pcm))?;
        let losses = &self.shared.remote.losses;
        if !left {
            losses.add(Count::Unsent, 1);
            return Ok(());
        }
        let now = now_ns();
        let expected = self.shared.latency_ns + PUNCTUAL_NS;
        let lateness = now.saturating_sub(pcm.captured_ns).saturating_sub(expected);
        if lateness > 0 {
            losses.add(Count::LateSends, 1);
            losses.peak(Peak::Lateness, lateness / 1000);
        }
        if let Some((generation, at)) = self.last_sent.replace((pcm.route_gen, now))
            && generation == pcm.route_gen
        {
            losses.peak(Peak::SendGap, now.saturating_sub(at) / 1000);
        }
        Ok(())
    }
    fn probe(&mut self, now: u64) -> io::Result<()> {
        let generation = self.generation.unwrap_or(0);
        // Path selection needs steady replies even when there is no audio to acknowledge.
        if self.phase != Phase::Active && now - self.heartbeat >= HEARTBEAT_MS {
            self.heartbeat = now;
            self.broadcast(HEARTBEAT, generation, Body::Challenge)?;
        }
        if self.flow != Flow::Lan && now - self.probed[0] >= RECOVERY_PROBE_MS {
            self.probed[0] = now;
            if !self.lan.is_empty() && !self.paths.lan.qualified(now.saturating_sub(250)) {
                self.lan_index = (self.lan_index + 1) % self.lan.len();
            }
            self.send(PROBE, LAN, generation, Body::Challenge)?;
        }
        if now - self.probed[1] >= STANDBY_PROBE_MS {
            self.probed[1] = now;
            self.send(PROBE, OVERLAY, generation, Body::Challenge)?;
        }
        Ok(())
    }
    fn rekey(&mut self, now: u64) -> io::Result<()> {
        if let Some((_, _, since)) = &self.pending {
            if now - since > REKEY_CONFIRM_MS {
                return Err(protocol("sink did not confirm the new key"));
            }
        } else if !self.key_wanted
            && (now - self.session_since >= self.shared.rekey_after_ms
                || self.next_seq >= REKEY_AFTER_SEQ)
        {
            self.key_wanted = true;
            self.wishes.key.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
    fn receive(&mut self) -> io::Result<()> {
        let mut buffer = [0; 2048];
        for index in 0..self.endpoints.len() {
            // Any receive error, including an ICMP report, only means nothing to read.
            while let Ok((size, _)) = self.endpoints[index].socket.recv_from(&mut buffer) {
                let packet = &mut buffer[..size];
                let now = now_ms();
                let Ok(header) = Header::parse(packet) else {
                    continue;
                };
                let confirmed = match &mut self.pending {
                    Some((id, session, _)) if *id == header.session_id => {
                        if session.open(packet).is_err() {
                            continue;
                        }
                        true
                    }
                    _ => {
                        if self.sessions.open(packet, now).is_err() {
                            continue;
                        }
                        false
                    }
                };
                if confirmed && let Some((id, session, _)) = self.pending.take() {
                    self.session_id = id;
                    self.sessions.rotate(session, now).map_err(wire)?;
                    self.session_since = now;
                    self.next_seq = 0;
                    self.sent.fill(Sent::default());
                    self.ack = None;
                    self.rekeys += 1;
                }
                let class = self.endpoints[index].interface.class;
                let path = if class == Class::Lan { LAN } else { OVERLAY };
                // The old session's sequence numbers say nothing about the current one.
                if header.flags != ACK
                    || header.path_id != path
                    || header.session_id != self.session_id
                {
                    continue;
                }
                let payload = &packet[HEADER..HEADER + ACK_SIZE];
                let payload = AckPayload::decode(payload).map_err(wire)?;
                self.acknowledge(path, header.seq, payload, now);
            }
        }
        Ok(())
    }
    fn acknowledge(&mut self, path: u8, seq: u32, ack: AckPayload, now: u64) {
        let sent = &mut self.sent[ack.echo_seq as usize % OUTSTANDING];
        if sent.at_us != 0
            && sent.seq == ack.echo_seq
            && sent.path == path
            && sent.challenge == ack.echo_challenge
        {
            let rtt_us = now_us().saturating_sub(sent.at_us);
            let recovery = sent.flags == PROBE && path == LAN;
            // Each packet proves the path only once.
            sent.at_us = 0;
            if recovery {
                self.paths.lan_probe(now, rtt_us / 1000);
            } else {
                self.paths.ack(path, now, rtt_us / 1000);
            }
            let sample = rtt_us as f64;
            let average = self.srtt_us[slot(path)].get_or_insert(sample);
            *average += (sample - *average) / 8.;
            self.answered[slot(path)] = now;
            self.trips.push((slot(path), rtt_us));
        }
        // Both paths carry acknowledgements, and older ones may arrive last.
        if self.ack.is_some_and(|(_, last, _)| seq <= last) {
            return;
        }
        self.ack = Some((now, seq, ack));
        self.count(ack);
        if ack.state_flags & PLAYING == 0 {
            let silent = &self.shared.remote.silent_gen;
            silent.fetch_max(ack.rendered_gen, Ordering::SeqCst);
        }
        let (since, received, lost) = self.loss_base;
        if now - since >= 1000 {
            let lost = ack.lost.saturating_sub(lost);
            let total = lost.saturating_add(ack.received.saturating_sub(received));
            self.loss_pct = if total == 0 {
                0.
            } else {
                100. * f64::from(lost) / f64::from(total)
            };
            self.loss_base = (now, ack.received, ack.lost);
        }
    }
    /// Add what the sink counted while it played the current route. Around a route change it
    /// may run dry or play nothing, as it should.
    fn count(&mut self, ack: AckPayload) {
        let old = std::mem::replace(&mut self.counted, ack);
        let current = |a: &AckPayload| self.generation == Some(a.rendered_gen);
        if self.phase != Phase::Active || !current(&ack) || !current(&old) {
            self.lost = self.lost.max(ack.lost);
            return;
        }
        let losses = &self.shared.remote.losses;
        for (count, new, old) in [
            (Count::Underruns, ack.underruns, old.underruns),
            (
                Count::ConcealedSamples,
                ack.concealed_samples,
                old.concealed_samples,
            ),
            (
                Count::CaughtUpSamples,
                ack.caught_up_samples,
                old.caught_up_samples,
            ),
            (
                Count::DiscardedSamples,
                ack.discarded_samples,
                old.discarded_samples,
            ),
            (Count::Overflows, ack.overflows, old.overflows),
            (Count::Late, ack.late, old.late),
        ] {
            losses.add(count, new.saturating_sub(old).into());
        }
        // Reordered packets are missing only for a moment.
        let lost = ack.lost.min(old.lost);
        losses.add(Count::Lost, lost.saturating_sub(self.lost).into());
        self.lost = self.lost.max(lost);
        losses.peak(Peak::ArrivalGap, ack.arrival_gap_us.into());
        losses.peak(Peak::SinkPause, ack.sink_pause_us.into());
    }
    /// Whoever reads these holds the locks only briefly, but this thread never waits: the
    /// next round publishes what this one could not.
    fn publish(&mut self, now: u64) {
        if let Some(mut trips) = lock_now(&self.shared.remote.round_trips) {
            for (path, us) in self.trips.drain(..) {
                trips[path].push(us);
            }
        }
        let live = |path| self.route(path);
        let (path_kind, route) = match self.flow {
            Flow::Lan => ("lan", live(LAN)),
            Flow::Overlay => ("overlay", live(OVERLAY)),
            Flow::Both => match (live(LAN), live(OVERLAY)) {
                (Some(route), Some(_)) => ("both", Some(route)),
                (Some(route), None) => ("lan", Some(route)),
                (None, route) => ("overlay", route),
            },
        };
        let (path, stats) = if path_kind == "overlay" {
            (OVERLAY, &self.paths.overlay)
        } else {
            (LAN, &self.paths.lan)
        };
        // Name a route only while the sink answers on it.
        let route = route
            .filter(|_| stats.qualified(now) || self.ack.is_some_and(|(at, ..)| now - at < 250));
        let ack = self.ack.filter(|(at, ..)| now - at < 250);
        let (_, _, last) = self.ack.unwrap_or_default();
        let ms = |samples: u32| f64::from(samples) / 48.;
        // The standby path answers four times a second.
        let rtt = |path| {
            self.srtt_us[slot(path)]
                .filter(|_| now - self.answered[slot(path)] < 1000)
                .map(|us| us / 1000.)
        };
        let Some(mut status) = lock_now(&self.shared.remote.status) else {
            return;
        };
        *status = RemoteStatus {
            connected: true,
            sink_backend: Some(self.sink_backend),
            route_ip: route.map(|r| *r.peer.ip()),
            path_kind: route.map(|_| path_kind),
            rtt_ms: route.and(self.srtt_us[slot(path)]).map(|us| us / 1000.),
            lan_rtt_ms: rtt(LAN),
            overlay_rtt_ms: rtt(OVERLAY),
            jitter_ms: f64::from(last.jitter_us) / 1000.,
            loss_pct: self.loss_pct,
            underruns: last.underruns,
            overflows: last.overflows,
            late: last.late,
            reordered: last.reordered,
            concealed_samples: last.concealed_samples,
            caught_up_samples: last.caught_up_samples,
            discarded_samples: last.discarded_samples,
            depth_ms: ms(last.depth_samples),
            latency_ms: ms(last.latency_samples),
            target_ms: ms(last.target_samples),
            playout_alive: self.phase == Phase::Active
                && ack.is_some_and(|(_, _, a)| playout_alive(&a, self.generation.unwrap_or(0))),
            render_alive: ack.is_some_and(|(_, _, a)| a.callback_age_us < 60_000),
            remote_route_gen: last.rendered_gen,
            reconnects: status.reconnects,
            rekeys: status.rekeys + std::mem::take(&mut self.rekeys),
            last_error: status.last_error.take(),
        };
    }
}
#[derive(Clone, Copy)]
enum Body<'a> {
    Empty,
    Challenge,
    Pcm(&'a Pcm),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Interface;

    #[test]
    fn ssh_is_strict_and_carries_no_secret() {
        assert_eq!(
            ssh_args("ska", "~/.local/bin/omnimic").join(" "),
            "-T -oBatchMode=yes -oStrictHostKeyChecking=yes -oServerAliveInterval=5 \
             -oServerAliveCountMax=2 -oControlPath=none ska exec ~/.local/bin/omnimic sink --udp"
        );
    }
    #[test]
    fn peers_must_match_a_subnet_or_the_configured_overlay() {
        let ours = Endpoint::bind(Interface {
            index: 1,
            ip: Ipv4Addr::LOCALHOST,
            prefix_len: 8,
            class: Class::Lan,
        })
        .unwrap();
        let mut tunnel = Endpoint::bind(ours.interface.clone()).unwrap();
        tunnel.interface.class = Class::Overlay;
        let endpoints = [ours, tunnel].map(Arc::new);
        let their = |ip, class| CandidateAddr {
            ip: IpAddr::V4(ip),
            prefix_len: 24,
            port: 9,
            if_index: 4,
            class,
        };
        let near = Ipv4Addr::new(127, 0, 0, 9);
        let far = Ipv4Addr::new(10, 0, 0, 9);
        let theirs = [
            their(far, Class::Lan),
            their(near, Class::Lan),
            their(near, Class::Overlay),
            their(far, Class::Overlay),
        ];
        let ips = |(lan, overlay): (Vec<Pair>, Option<Pair>)| {
            let lan: Vec<_> = lan.iter().map(|p| *p.peer.ip()).collect();
            (lan, overlay.map(|p| (p.endpoint, *p.peer.ip())))
        };
        assert_eq!(
            ips(pair(&endpoints, &theirs, None, true)),
            (vec![near], None)
        );
        let overlay = Some((1, far));
        assert_eq!(
            ips(pair(&endpoints, &theirs, Some(far), true)),
            (vec![near], overlay)
        );
        assert_eq!(
            ips(pair(&endpoints, &theirs, Some(far), false)),
            (vec![], overlay)
        );
    }
    #[test]
    fn only_audio_captured_since_ready_is_live() {
        let ready = 10 * MAX_AGE_NS;
        assert!(live(ready, ready, ready));
        assert!(!live(ready - 1, ready, ready));
        // The media thread stalled for so long that its queue went stale.
        assert!(live(ready, ready, ready + MAX_AGE_NS - 1));
        assert!(!live(ready, ready, ready + MAX_AGE_NS));
    }
    fn transport(hello: Vec<u8>) -> Transport {
        let remote = Arc::new(Remote::new("a".into(), 0));
        Transport {
            alias: "a".into(),
            remote: Arc::clone(&remote),
            remotes: vec![remote],
            local_handoff: Arc::new(LocalHandoff::new(false)),
            routing: Arc::new(Routing::new(false)),
            reconnect: Arc::default(),
            launch: Arc::new(move |_| {
                Ok(Link {
                    reader: Box::new(io::Cursor::new(hello.clone())),
                    writer: Box::new(io::sink()),
                    close: Box::new(|| ()),
                })
            }),
            discover: Arc::new(|_| Ok(vec![])),
            overlay: vec![],
            remote_overlay: None,
            prefer_lan: true,
            rekey_after_ms: REKEY_AFTER_MS,
            latency_ns: 40_000_000,
            schedule: Arc::new(Schedule::media(&(Arc::new(|_: &str| ()) as Log))),
            log: Arc::new(|_| ()),
            stop: Arc::default(),
        }
    }
    #[test]
    fn a_sink_of_another_build_is_refused_with_advice() {
        let mut hello = vec![];
        let old = Message::Hello {
            version: VERSION - 1,
            codecs: vec![PCM],
            candidates: vec![],
        };
        write_frame(&mut hello, &old).unwrap();
        let (_ring, mut audio) = rtrb::RingBuffer::new(1);
        let (_waker, wakeup) = crate::net::waker().unwrap();
        let error = transport(hello).connection(&mut audio, &wakeup);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("run omnimic deploy"), "{error}");
    }
    #[test]
    fn every_frame_that_is_late_or_lost_is_counted() {
        // SAFETY: the name is NUL-terminated.
        let index = unsafe { libc::if_nametoindex(c"lo0".as_ptr()) };
        let endpoint = Arc::new(
            Endpoint::bind(crate::net::Interface {
                index,
                ip: Ipv4Addr::LOCALHOST,
                prefix_len: 8,
                class: Class::Lan,
            })
            .unwrap(),
        );
        let shared = transport(vec![]);
        shared.routing.publish(Some(0), None, false, true);
        let (wishes, start) = (Wishes::default(), now_ns() - 1_000_000_000);
        let mut media = Media::new(
            &shared,
            &wishes,
            vec![Arc::clone(&endpoint)],
            vec![],
            (1, Session::new(&Secret::new([1; 32]), 1, true, now_ms())),
            mpsc::channel().0,
            start,
            "test",
        );
        let losses = &shared.remote.losses;
        let generation = shared.routing.load().route_gen;
        let pcm = |age_ms: u64| {
            let captured_ns = now_ns() - age_ms * 1_000_000;
            Pcm {
                route_gen: generation,
                captured_ns,
                state_epoch_ns: captured_ns,
                timestamp: 0,
                samples: [0; 480],
            }
        };
        media.generation = Some(generation);
        media.phase = Phase::Waiting;
        // Waiting for the previous receiver is normal at first, but not forever.
        media.audio(&pcm(50)).unwrap();
        assert_eq!(losses.totals(), Default::default());
        media.routed -= ROUTE_SETTLED_MS;
        media.audio(&pcm(50)).unwrap();
        assert_eq!(losses.totals().count(Count::RouteDrops), 1);

        media.phase = Phase::Active;
        media.audio(&pcm(50)).unwrap();
        assert_eq!(losses.totals().count(Count::Unsent), 1);
        media.lan = vec![Pair {
            endpoint: 0,
            peer: SocketAddrV4::new(Ipv4Addr::LOCALHOST, endpoint.candidate().port),
        }];
        media.audio(&pcm(50)).unwrap();
        assert_eq!(losses.totals().count(Count::LateSends), 0);
        media.audio(&pcm(170)).unwrap();
        let totals = losses.totals();
        assert_eq!(totals.count(Count::LateSends), 1);
        assert!((100_000..200_000).contains(&totals.peak_us(Peak::Lateness)));
        media.audio(&pcm(250)).unwrap();
        assert_eq!(losses.totals().count(Count::StaleDrops), 1);
        // From before the connection.
        media.audio(&pcm(2000)).unwrap();
        assert_eq!(losses.totals().count(Count::StaleDrops), 1);
        // The kernel refuses to broadcast from this socket.
        media.lan = vec![Pair {
            endpoint: 0,
            peer: SocketAddrV4::new(Ipv4Addr::BROADCAST, 9),
        }];
        media.audio(&pcm(50)).unwrap();
        media.send(PROBE, LAN, generation, Body::Challenge).unwrap();
        let totals = losses.totals();
        assert_eq!(
            [Count::SendErrors, Count::Unsent].map(|c| totals.count(c)),
            [1, 2]
        );

        // The sink's counters matter only from one report on this route to the next.
        let mut report = |rendered_gen, underruns, lost| {
            media.count(AckPayload {
                rendered_gen,
                underruns,
                lost,
                ..AckPayload::default()
            });
            let totals = losses.totals();
            (totals.count(Count::Underruns), totals.count(Count::Lost))
        };
        assert_eq!(report(generation - 1, 5, 5), (0, 0));
        assert_eq!(report(generation, 6, 6), (0, 0));
        assert_eq!(report(generation, 8, 9), (2, 0));
        // Two of the three missing packets were only reordered.
        assert_eq!(report(generation, 8, 7), (2, 1));
        assert_eq!(report(generation, 9, 7), (3, 1));
        assert_eq!(report(generation + 1, 50, 7), (3, 1));

        for n in [100, 100 + 48 * 7] {
            media.count(AckPayload {
                rendered_gen: generation,
                concealed_samples: n,
                caught_up_samples: 2 * n,
                discarded_samples: 3 * n,
                ..AckPayload::default()
            });
        }
        let json = losses.totals().remote_json();
        assert_eq!(
            ["concealed_ms", "caught_up_ms", "discarded_ms"].map(|key| json[key].clone()),
            [7, 14, 21]
        );
    }
    #[test]
    fn silence_is_confirmed_or_certain() {
        let remote = Remote::new("a".into(), 0);
        assert!(remote.silenced(5, 1000));
        remote.last_audio_ms.store(1000, Ordering::SeqCst);
        assert!(!remote.silenced(5, 1000 + SILENCE_LEASE_MS - 1));
        assert!(remote.silenced(5, 1000 + SILENCE_LEASE_MS));
        remote.silent_gen.store(4, Ordering::SeqCst);
        assert!(!remote.silenced(5, 1001));
        remote.silent_gen.store(5, Ordering::SeqCst);
        assert!(remote.silenced(5, 1001));
    }
}
