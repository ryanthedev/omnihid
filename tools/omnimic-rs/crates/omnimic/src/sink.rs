//! Remote end: authenticated UDP audio in, BlackHole out.
use crate::{
    audio::{
        backend::{AudioBackend, Clock, Direction, MicAuthorization, PullSource, event},
        capture::capture_channel,
        hal::MachClock,
        playback::{PlaybackIo, PlaybackShared, open_sink},
        rt::{Qos, set_qos},
        supervisor::{CaptureConfig, DeviceSelector, State, Supervisor, resolve_output},
    },
    dsp::{BLOCK, FrameFlags, resample::Resampler},
    net::{
        Discover, Endpoint, Waker, Wakeup, candidates, now_ms, now_us, refresh, source_for, wait,
        waker,
    },
    proto::{
        crypto::{Session, Sessions},
        handshake::{CandidateAddr, Class, Message, read_frame, write_frame},
        jitter::{self, JitterBuffer},
        packet::*,
        telemetry::PLAYING,
    },
};
use rtrb::{Consumer, Producer, RingBuffer};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

pub const DEVICE: &str = "BlackHole 2ch";
/// Silence that ends playout, in samples: 250 ms.
const EXPIRY: usize = 12_000;
const ACK_MS: u64 = 20;
const REFRESH_MS: u64 = 2000;
/// The Studio sends at least four packets a second. Losing them all means that this
/// connection is dead even if SSH has not noticed, and must release the device.
const ORPHAN_MS: u64 = 15_000;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const CONFIG_WAIT: Duration = Duration::from_secs(30);
const RENDER_WAIT: Duration = Duration::from_secs(10);
const STALL: Duration = Duration::from_millis(1000);
const RING: usize = 64;

pub struct Options {
    pub lock_path: PathBuf,
    pub device: String,
    pub discover: Discover,
    /// Overlay addresses from this machine's own configuration, if it has one.
    pub overlay: Vec<Ipv4Addr>,
}

struct Packet {
    route_gen: u32,
    timestamp: u64,
    arrival_us: u64,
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
    depth: AtomicU64,
    target: AtomicU64,
    jitter_us: AtomicU64,
    underruns: AtomicU64,
    overflows: AtomicU64,
    late: AtomicU64,
    reordered: AtomicU64,
    concealed: AtomicU64,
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

/// The render callback's source. It never allocates, locks, logs or does I/O.
struct Playout {
    packets: Consumer<Packet>,
    shared: Arc<Shared>,
    clock: MachClock,
    buffer: JitterBuffer,
    resampler: Resampler,
    fence: Option<u64>,
    block: [f32; BLOCK],
    used: usize,
    /// What `block` contains, reported once it has been played.
    rendering: (u32, u32),
    playing_samples: u64,
    idle: usize,
}
impl Playout {
    fn new(path: u8, packets: Consumer<Packet>, shared: Arc<Shared>) -> Self {
        Self {
            packets,
            shared,
            clock: MachClock::new(),
            buffer: JitterBuffer::with_external_drift(path),
            resampler: Resampler::new(),
            fence: None,
            block: [0.; BLOCK],
            used: BLOCK,
            rendering: (0, 0),
            playing_samples: 0,
            idle: 0,
        }
    }
    fn next_block(&mut self) {
        let mut pcm = [0; BLOCK];
        self.buffer.render(&mut pcm);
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
        s.rendered.store(pack(generation, flags), Ordering::Release);
    }
}
impl PullSource for Playout {
    fn pull(&mut self, out: &mut [f32]) {
        let now = self.clock.now_ns() / 1000;
        self.shared.callback_us.store(now, Ordering::Release);
        self.idle = self.idle.saturating_add(out.len());
        let fence = self.shared.fence.load(Ordering::Acquire);
        if self.fence.replace(fence) != Some(fence) {
            let (generation, active) = unpack(fence);
            self.buffer.fence(generation, active != 0);
        }
        while let Ok(p) = self.packets.pop() {
            if self
                .buffer
                .push(p.route_gen, p.timestamp, &p.samples, p.arrival_us)
            {
                self.idle = 0;
            }
        }
        if self.idle >= EXPIRY {
            self.buffer.expire();
        }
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
            if self.used == BLOCK {
                self.finish_block();
            }
        }
    }
}

/// Counts unique frames and holes, and rejects the second copy of a duplicated frame.
#[derive(Default)]
struct Arrivals {
    generation: Option<u32>,
    first: u64,
    high: u64,
    seen: u64,
    count: u64,
    /// Totals of earlier generations.
    received: u64,
    lost: u64,
}
impl Arrivals {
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
                seen: 1,
                count: 1,
                received: self.received + self.count,
                lost: self.lost + self.holes(),
            };
            return true;
        }
        if n > self.high {
            let step = u32::try_from(n - self.high).unwrap_or(u32::MAX);
            self.seen = self.seen.checked_shl(step).unwrap_or(0) | 1;
            self.high = n;
        } else {
            let age = self.high - n;
            if age >= 64 || self.seen & (1 << age) != 0 {
                return false;
            }
            self.seen |= 1 << age;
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

/// The dedicated UDP thread. It is the only producer for the render callback.
struct Receiving<W> {
    endpoints: Vec<Endpoint>,
    discover: Discover,
    overlay: Vec<Ipv4Addr>,
    sessions: Sessions,
    packets: Producer<Packet>,
    shared: Arc<Shared>,
    arrivals: Arrivals,
    peers: [Option<Peer>; 2],
    dropped: u64,
    heard: u64,
    refreshed: u64,
    control: W,
}
impl<W: Write> Receiving<W> {
    fn run(
        mut self,
        inbox: &Receiver<Message>,
        wakeup: &Wakeup,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        set_qos(Qos::UserInitiated)?;
        while !stop.load(Ordering::Relaxed) {
            wait(&self.endpoints, wakeup, Duration::from_millis(ACK_MS / 2))?;
            loop {
                match inbox.try_recv() {
                    Ok(message) => self.command(message)?,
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
            if now - self.refreshed >= REFRESH_MS {
                self.refreshed = now;
                if refresh(&mut self.endpoints, &self.discover, &self.overlay)? {
                    // Socket positions may have moved. The next packet restores its path.
                    self.peers = [None; 2];
                    let candidates = candidates(&self.endpoints);
                    write_frame(&mut self.control, &Message::CandidatesUpdate { candidates })?;
                }
            }
        }
        Ok(())
    }
    fn command(&mut self, message: Message) -> io::Result<()> {
        match message {
            Message::RouteFence { route_gen, active } => self.shared.raise(route_gen, active),
            Message::Rekey {
                session_id,
                secret_b64,
            } => {
                let now = now_ms();
                let session = Session::new(&secret_b64, session_id, false, now);
                self.sessions
                    .rotate(session, now)
                    .map_err(|_| invalid("Rekey reused a session"))?;
                // Echoes name sequence numbers of the old session.
                for peer in self.peers.iter_mut().flatten() {
                    peer.echo_seq = NO_ECHO;
                    peer.echo_challenge = 0;
                }
            }
            // Replies go to the authenticated source address, so only the interfaces
            // needed to reach a new overlay matter.
            Message::CandidatesUpdate { candidates } => {
                if learn_overlay(&mut self.overlay, &candidates, &self.endpoints) {
                    self.refreshed = 0;
                }
            }
            _ => return Err(invalid("unexpected control message")),
        }
        Ok(())
    }
    fn receive(&mut self) -> io::Result<()> {
        let mut buffer = [0; 2048];
        for endpoint in 0..self.endpoints.len() {
            // Any receive error, including an ICMP report, only means nothing to read.
            while let Ok((size, address)) = self.endpoints[endpoint].socket.recv_from(&mut buffer) {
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
                        self.audio(&header, body);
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
        Ok(())
    }
    fn audio(&mut self, header: &Header, body: &[u8]) {
        if !self
            .arrivals
            .accept(header.route_gen, header.timestamp_samples)
        {
            return;
        }
        let mut samples = [0; jitter::FRAME];
        for (sample, bytes) in samples.iter_mut().zip(body.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*bytes);
        }
        let packet = Packet {
            route_gen: header.route_gen,
            timestamp: header.timestamp_samples,
            arrival_us: now_us(),
            samples,
        };
        if self.packets.push(packet).is_err() {
            self.dropped += 1;
        }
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
        let (received, lost) = self.arrivals.totals();
        let callback = s.callback_us.load(Ordering::Acquire);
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
            overflows: wire32(s.overflows.load(Ordering::Relaxed) + self.dropped),
            concealed_samples: get(&s.concealed),
            callback_age_us: wire32(now_us().saturating_sub(callback)),
        };
        let mut packet = [0; HEADER + 72 + TAG];
        packet[HEADER..HEADER + 72].copy_from_slice(&payload.encode());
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

/// Find our own overlay address: the one that routes to the Studio's overlay address. The
/// Studio still accepts it only if it equals the address configured for this machine.
fn learn_overlay(
    overlay: &mut Vec<Ipv4Addr>,
    studio: &[CandidateAddr],
    endpoints: &[Endpoint],
) -> bool {
    let before = overlay.len();
    for candidate in studio.iter().filter(|c| c.class == Class::Overlay) {
        if let IpAddr::V4(peer) = candidate.ip
            && let Ok(ours) = source_for(peer)
            && !ours.is_loopback()
            && !overlay.contains(&ours)
            && !endpoints.iter().any(|e| e.interface.ip == ours)
        {
            overlay.push(ours);
        }
    }
    overlay.len() != before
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

/// Serve one Studio connection over `input` and `output`. Returns `Ok` when it closes.
pub fn serve<B: AudioBackend>(
    mut backend: B,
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
    let device =
        resolve_output(&backend, &DeviceSelector::Name(device)).map_err(io::Error::other)?;
    let mut endpoints = Vec::new();
    refresh(&mut endpoints, &discover, &overlay)?;
    write_frame(
        &mut output,
        &Message::Hello {
            version: 1,
            codecs: vec![PCM],
            candidates: candidates(&endpoints),
        },
    )?;
    let (incoming, inbox) = mpsc::channel();
    let (waker, wakeup): (Waker, Wakeup) = waker()?;
    // Not joined: it ends with the input, and may still be reading when we fail.
    thread::spawn(move || {
        while let Ok(message) = read_frame(&mut input) {
            if incoming.send(message).is_err() {
                break;
            }
            waker.wake();
        }
        drop(incoming);
        waker.wake();
    });
    let (session_id, secret, route_gen, studio) = match inbox.recv_timeout(CONFIG_WAIT) {
        Ok(Message::Config {
            session_id,
            secret_b64,
            codec: PCM,
            route_gen,
            // Audio may only start with a fence, after this sink reports ready.
            active: false,
            candidates,
        }) => (session_id, secret_b64, route_gen, candidates),
        Ok(_) => return Err(invalid("expected an inactive PCM Config")),
        Err(RecvTimeoutError::Disconnected) => return Ok(()),
        Err(RecvTimeoutError::Timeout) => {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no Config"));
        }
    };
    let session = Session::new(&secret, session_id, false, now_ms());
    drop(secret);
    if learn_overlay(&mut overlay, &studio, &endpoints)
        && refresh(&mut endpoints, &discover, &overlay)?
    {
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
    let source = Playout::new(path, consumer, Arc::clone(&shared));
    let (io, playback) = PlaybackIo::new(Box::new(source));
    let stream = open_sink(&mut backend, &device.uid, io).map_err(|(e, _)| io::Error::other(e))?;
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
        write_frame(
            &mut output,
            &Message::Ready {
                device_uid: device.uid.clone(),
                render_callbacks: playback.callbacks(),
            },
        )?;
        let now = now_ms();
        let receiving = Receiving {
            endpoints,
            discover,
            overlay,
            sessions: Sessions::new(session),
            packets,
            shared,
            arrivals: Arrivals::default(),
            peers: [None; 2],
            dropped: 0,
            heard: now,
            refreshed: now,
            control: output,
        };
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let stop = &stop;
            let receiver = scope.spawn(move || receiving.run(&inbox, &wakeup, stop));
            let mut health = Ok(());
            let mut watch = (playback.callbacks(), Instant::now());
            while !receiver.is_finished() {
                health = healthy(&backend, device.id, &device.uid, &playback, &mut watch);
                if health.is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            stop.store(true, Ordering::Relaxed);
            health.and(receiver.join().expect("receiver thread panicked"))
        })
    })();
    backend.close_playback(stream);
    result
}
/// Exit on any device trouble. The Studio reconnects, which starts over cleanly.
fn healthy<B: AudioBackend>(
    backend: &B,
    id: u32,
    uid: &str,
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
        backend
            .check_format(id, Direction::Output)
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Describe the output that `omnimic sink` would use.
pub fn check_device<B: AudioBackend>(backend: &B, name: &str) -> Value {
    let found = resolve_output(backend, &DeviceSelector::Name(name.into()));
    let format = found
        .as_ref()
        .ok()
        .map(|d| backend.check_format(d.id, Direction::Output));
    match found {
        Ok(d) => json!({
            "ok": true,
            "name": d.name,
            "uid": d.uid,
            "output_channels": d.output_channels,
            "sample_rate": d.sample_rate,
            // Opening the sink corrects a wrong rate.
            "format_error": format.and_then(Result::err).map(|e| e.to_string()),
        }),
        Err(e) => json!({"ok": false, "name": name, "error": e.to_string()}),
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
pub fn probe_input<B: AudioBackend>(backend: B, name: &str, duration: Duration) -> Value {
    let authorization = authorization_name(backend.mic_authorization());
    let (io, mut reader, shared) = capture_channel();
    let config = CaptureConfig {
        input: Some(DeviceSelector::Name(name.into())),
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
        "device": name,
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

    fn playout() -> (Producer<Packet>, Playout, Arc<Shared>) {
        let (producer, consumer) = RingBuffer::new(RING);
        let shared = Arc::new(Shared::default());
        let playout = Playout::new(LAN, consumer, Arc::clone(&shared));
        (producer, playout, shared)
    }
    fn packet(route_gen: u32, n: u64, value: i16) -> Packet {
        Packet {
            route_gen,
            timestamp: n * 480,
            arrival_us: n * 10_000,
            samples: [value; 480],
        }
    }
    /// Callbacks of an awkward size, as real devices use.
    fn play(playout: &mut Playout, callbacks: usize) -> Vec<f32> {
        let mut heard = vec![];
        for _ in 0..callbacks {
            let mut out = [0.; 512];
            playout.pull(&mut out);
            heard.extend(out);
        }
        heard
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
    #[test]
    fn starved_media_expires_and_can_resume() {
        let (mut ring, mut playout, shared) = playout();
        shared.raise(2, true);
        for n in 0..5 {
            ring.push(packet(2, n, 8192)).ok().unwrap();
        }
        play(&mut playout, 30);
        assert_eq!(playout.buffer.state(), jitter::State::Silent);
        assert_eq!(playout.buffer.depth_samples(), 0);
        let underruns = playout.buffer.underruns;
        play(&mut playout, 30);
        assert_eq!(playout.buffer.underruns, underruns);
        for n in 100..105 {
            ring.push(packet(2, n, 8192)).ok().unwrap();
        }
        let heard = play(&mut playout, 4);
        assert!(heard.iter().any(|x| (x - 0.25).abs() < 1e-3));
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
    }
    #[test]
    fn lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/sink.lock");
        let held = acquire(&path).unwrap();
        let file = File::open(&path).unwrap();
        assert!(matches!(file.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        assert!(file.try_lock().is_ok());
    }
}
