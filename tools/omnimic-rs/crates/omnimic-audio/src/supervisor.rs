//! Capture recovery: resolves, starts, watches and restarts the microphone.
use crate::{
    backend::{
        AudioBackend, BackendError, Clock, DeviceId, DeviceInfo, Direction, MicAuthorization, event,
    },
    capture::{CaptureIo, CaptureShared},
};
use std::{fmt, sync::Arc};

const MS: u64 = 1_000_000;
const SEC: u64 = 1000 * MS;
const RATE_HZ: f64 = 48_000.;
pub const STALL_NS: u64 = 300 * MS;
/// Bluetooth and USB inputs can take seconds to deliver their first callback.
pub const START_NS: u64 = 3 * SEC;
pub const SLEEP_JUMP_NS: u64 = SEC;
const RATE_WINDOW_NS: u64 = 2 * SEC;
const RATE_TOLERANCE: f64 = 0.02;
/// Healthy running time that clears the retry ladders. Longer than any detectable loop.
const HEALTHY_NS: u64 = 30 * SEC;
const HOTPLUG_NS: u64 = 100 * MS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    Missing(String),
    Ambiguous(String),
    NoDefaultInput,
    /// A virtual or aggregate input without `allow_virtual_input`.
    SoftwareInput(String),
    NoChannels(String),
    Backend(String),
}
impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(d) => write!(f, "audio device {d:?} not found"),
            Self::Ambiguous(d) => write!(f, "several devices are named {d:?}; use a UID"),
            Self::NoDefaultInput => f.write_str("no default input device"),
            Self::SoftwareInput(d) => {
                write!(f, "refusing virtual or aggregate input {d:?}")
            }
            Self::NoChannels(d) => write!(f, "device {d:?} has no channels in this direction"),
            Self::Backend(e) => write!(f, "device lookup failed: {e}"),
        }
    }
}
impl std::error::Error for ResolveError {}

fn failed(error: BackendError) -> ResolveError {
    ResolveError::Backend(error.to_string())
}
/// Match a UID first, then an unambiguous exact name.
fn find<B: AudioBackend>(backend: &B, wanted: &str) -> Result<DeviceInfo, ResolveError> {
    let missing = || ResolveError::Missing(wanted.into());
    let by_uid = backend.device_by_uid(wanted).map_err(failed)?;
    let mut devices = backend.list_devices().map_err(failed)?;
    if let Some(id) = by_uid {
        devices.retain(|d| d.id == id);
    } else {
        devices.retain(|d| d.name == wanted);
    }
    match devices.len() {
        0 | 1 => devices.pop().ok_or_else(missing),
        _ => Err(ResolveError::Ambiguous(wanted.into())),
    }
}
pub fn resolve_output<B: AudioBackend>(
    backend: &B,
    wanted: &str,
) -> Result<DeviceInfo, ResolveError> {
    let device = find(backend, wanted)?;
    if device.output_channels == 0 {
        return Err(ResolveError::NoChannels(device.name));
    }
    Ok(device)
}
pub fn resolve_input<B: AudioBackend>(
    backend: &B,
    config: &CaptureConfig,
) -> Result<DeviceInfo, ResolveError> {
    let device = match &config.input {
        Some(wanted) => find(backend, wanted)?,
        None => {
            let id = backend.default_input().map_err(failed)?;
            let id = id.ok_or(ResolveError::NoDefaultInput)?;
            let mut devices = backend.list_devices().map_err(failed)?;
            devices.retain(|d| d.id == id);
            devices.pop().ok_or(ResolveError::NoDefaultInput)?
        }
    };
    if device.input_channels == 0 {
        Err(ResolveError::NoChannels(device.name))
    } else if device.transport.is_software() && !config.allow_virtual_input {
        Err(ResolveError::SoftwareInput(device.name))
    } else {
        Ok(device)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CaptureConfig {
    /// Device UID or exact name; `None` follows the system default.
    pub input: Option<String>,
    pub allow_virtual_input: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The device or audio service went away, or the system slept.
    Lost,
    Stalled,
    Frozen,
    RateMismatch,
    Refused,
    /// Microphone access is not authorized; macOS would deliver zeros.
    TccDenied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Resolving,
    Starting,
    Running,
    Fault(Fault),
    Backoff { until_ns: u64 },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub starts: u64,
    pub faults: u64,
    pub frozen_resets: u64,
    pub wakes: u64,
    pub overloads: u64,
    pub last_fault: Option<Fault>,
    pub last_error: Option<String>,
}

/// Progress reference for the stall and rate watchdogs.
#[derive(Default)]
struct Watch {
    callbacks: u64,
    changed_ns: u64,
    rate_base: Option<(u64, u64)>,
}

pub struct Supervisor<B: AudioBackend, C: Clock> {
    backend: B,
    clock: C,
    config: CaptureConfig,
    shared: Arc<CaptureShared>,
    io: Option<Box<CaptureIo>>,
    stream: Option<B::Capture>,
    device: Option<DeviceInfo>,
    state: State,
    stats: Stats,
    watch: Watch,
    running_since: u64,
    sleep_offset: u64,
    failures: u32,
    frozen_streak: u32,
    rate_attempted: Option<DeviceId>,
}
impl<B: AudioBackend, C: Clock> Supervisor<B, C> {
    pub fn new(
        backend: B,
        clock: C,
        config: CaptureConfig,
        io: Box<CaptureIo>,
        shared: Arc<CaptureShared>,
    ) -> Self {
        let sleep_offset = clock.continuous_ns().saturating_sub(clock.now_ns());
        Self {
            backend,
            clock,
            config,
            shared,
            io: Some(io),
            stream: None,
            device: None,
            state: State::Resolving,
            stats: Stats::default(),
            watch: Watch::default(),
            running_since: 0,
            sleep_offset,
            failures: 0,
            frozen_streak: 0,
            rate_attempted: None,
        }
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn stats(&self) -> &Stats {
        &self.stats
    }
    /// The device most recently resolved.
    pub fn device(&self) -> Option<&DeviceInfo> {
        self.device.as_ref()
    }
    /// Advance at most one transition. Call on every wake-up and at least every 50 ms.
    pub fn tick(&mut self) -> State {
        let now = self.clock.now_ns();
        let events = self.backend.take_events();
        if events & event::OVERLOAD != 0 {
            self.stats.overloads += 1;
        }
        let offset = self.clock.continuous_ns().saturating_sub(now);
        let woke = offset.saturating_sub(self.sleep_offset) > SLEEP_JUMP_NS;
        self.sleep_offset = offset;
        if woke {
            self.stats.wakes += 1;
            if self.stream.is_some() {
                self.fault(Fault::Lost, "system slept");
                return self.state;
            }
        }
        match self.state {
            State::Resolving => self.resolve(),
            State::Starting => self.start(now, events),
            State::Running => self.watch(now, events),
            State::Fault(fault) => {
                let until_ns = now + self.backoff(fault);
                self.state = State::Backoff { until_ns };
            }
            State::Backoff { until_ns } => {
                let hotplug = event::DEVICES | event::DEFAULT_INPUT | event::SERVICE_RESTARTED;
                if now >= until_ns {
                    self.state = State::Resolving;
                } else if events & hotplug != 0 {
                    let until_ns = until_ns.min(now + HOTPLUG_NS);
                    self.state = State::Backoff { until_ns };
                }
            }
        }
        self.state
    }
    /// Stop capture and return to `Resolving`.
    pub fn stop(&mut self) {
        self.close();
        self.state = State::Resolving;
    }
    fn close(&mut self) {
        self.shared.set_running(false);
        if let Some(stream) = self.stream.take() {
            self.io = Some(self.backend.close_capture(stream));
        }
    }
    fn fault(&mut self, fault: Fault, reason: impl fmt::Display) {
        self.close();
        self.stats.faults += 1;
        self.stats.last_fault = Some(fault);
        self.stats.last_error = Some(reason.to_string());
        self.failures = self.failures.saturating_add(1);
        if fault == Fault::Frozen {
            self.stats.frozen_resets += 1;
            self.frozen_streak = self.frozen_streak.saturating_add(1);
        }
        self.state = State::Fault(fault);
    }
    fn fail(&mut self, error: BackendError) {
        let fault = match error {
            BackendError::Lost => Fault::Lost,
            BackendError::Rate(_) => Fault::RateMismatch,
            BackendError::Format | BackendError::Os(_) => Fault::Refused,
        };
        self.fault(fault, error);
    }
    fn backoff(&self, fault: Fault) -> u64 {
        // The first two frozen rungs (reopen, then rate bounce) retry at once.
        let step = match fault {
            Fault::Frozen if self.frozen_streak <= 2 => return 0,
            Fault::Frozen => self.frozen_streak - 2,
            Fault::Lost | Fault::Stalled => self.failures,
            Fault::Refused | Fault::RateMismatch | Fault::TccDenied => self.failures + 3,
        };
        ((100 * MS) << step.saturating_sub(1).min(6)).min(5 * SEC)
    }
    fn resolve(&mut self) {
        let authorization = self.backend.mic_authorization();
        if authorization != MicAuthorization::Authorized {
            let reason = format!("microphone authorization is {authorization:?}");
            return self.fault(Fault::TccDenied, reason);
        }
        match resolve_input(&self.backend, &self.config) {
            Ok(device) => {
                self.device = Some(device);
                self.state = State::Starting;
            }
            Err(error) => {
                self.device = None;
                let fault = match error {
                    ResolveError::Missing(_)
                    | ResolveError::NoDefaultInput
                    | ResolveError::Backend(_) => Fault::Lost,
                    ResolveError::Ambiguous(_)
                    | ResolveError::SoftwareInput(_)
                    | ResolveError::NoChannels(_) => Fault::Refused,
                };
                self.fault(fault, error);
            }
        }
    }
    fn start(&mut self, now: u64, events: u32) {
        if self.stream.is_some() {
            if self.check_events(events) {
                let callbacks = self.shared.callbacks();
                if callbacks != self.watch.callbacks {
                    self.watch = Watch {
                        callbacks,
                        changed_ns: now,
                        rate_base: None,
                    };
                    self.running_since = now;
                    self.shared.set_running(true);
                    self.state = State::Running;
                } else if now.saturating_sub(self.watch.changed_ns) >= START_NS {
                    self.fault(Fault::Stalled, "no first callback");
                }
            }
            return;
        }
        let Some(id) = self.device.as_ref().map(|d| d.id) else {
            self.state = State::Resolving;
            return;
        };
        if let Err(error) = self.prepare(id) {
            return self.fail(error);
        }
        let Some(mut io) = self.io.take() else {
            return self.fault(Fault::Refused, "capture state is missing");
        };
        io.begin_epoch();
        self.watch.callbacks = self.shared.callbacks();
        match self.backend.open_capture(id, io) {
            Ok(stream) => {
                self.stream = Some(stream);
                self.stats.starts += 1;
                // Opening can block, so time the first callback from its return.
                self.watch.changed_ns = self.clock.now_ns();
            }
            Err((error, io)) => {
                self.io = Some(io);
                self.fail(error);
            }
        }
    }
    fn prepare(&mut self, id: DeviceId) -> Result<(), BackendError> {
        if self.frozen_streak >= 2 {
            // Changing the rate makes the USB driver rebuild its stream.
            // Fixed-rate devices reject this; report it and still reopen them.
            if let Err(error) = self.backend.set_nominal_rate(id, 44_100.) {
                self.stats.last_error = Some(format!("rate bounce failed: {error}"));
            }
            self.backend.set_nominal_rate(id, RATE_HZ)?;
        }
        match self.backend.check_format(id, Direction::Input) {
            Err(BackendError::Rate(_)) if self.rate_attempted != Some(id) => {
                self.rate_attempted = Some(id);
                self.backend.set_nominal_rate(id, RATE_HZ)?;
                self.backend.check_format(id, Direction::Input)
            }
            result => result,
        }
    }
    /// Returns false after a transition.
    fn check_events(&mut self, events: u32) -> bool {
        let Some(device) = self.device.as_ref() else {
            self.fault(Fault::Lost, "no device");
            return false;
        };
        let (id, uid) = (device.id, device.uid.clone());
        if events & event::SERVICE_RESTARTED != 0 {
            self.fault(Fault::Lost, "audio service restarted");
            return false;
        }
        if events & (event::DEVICES | event::DEVICE_ALIVE) != 0 {
            match self.backend.device_by_uid(&uid) {
                Ok(Some(found)) if found == id => {}
                Ok(_) => {
                    self.fault(Fault::Lost, "device removed");
                    return false;
                }
                Err(error) => {
                    self.fail(error);
                    return false;
                }
            }
        }
        if events & event::DEFAULT_INPUT != 0 && self.config.input.is_none() {
            match self.backend.default_input() {
                Ok(Some(found)) if found == id => {}
                Ok(_) => {
                    self.stop();
                    return false;
                }
                Err(error) => {
                    self.fail(error);
                    return false;
                }
            }
        }
        if events & (event::NOMINAL_RATE | event::STREAM_CONFIG) != 0
            && let Err(error) = self.backend.check_format(id, Direction::Input)
        {
            self.fail(error);
            return false;
        }
        true
    }
    fn watch(&mut self, now: u64, events: u32) {
        if !self.check_events(events) {
            return;
        }
        if let Some(period) = self.shared.frozen_period() {
            return self.fault(
                Fault::Frozen,
                format!("input repeats every {period} samples"),
            );
        }
        let callbacks = self.shared.callbacks();
        if callbacks != self.watch.callbacks {
            self.watch.callbacks = callbacks;
            self.watch.changed_ns = now;
        } else if now.saturating_sub(self.watch.changed_ns) >= STALL_NS {
            return self.fault(Fault::Stalled, "callbacks stopped");
        }
        if let Some((frames, host)) = self.shared.stamp() {
            let (first, since) = *self.watch.rate_base.get_or_insert((frames, host));
            let elapsed = host.saturating_sub(since);
            if elapsed >= RATE_WINDOW_NS {
                let measured = (frames - first) as f64 * SEC as f64 / elapsed as f64;
                self.watch.rate_base = Some((frames, host));
                if (measured / RATE_HZ - 1.).abs() > RATE_TOLERANCE {
                    let reason = format!("measured {measured:.0} Hz");
                    return self.fault(Fault::RateMismatch, reason);
                }
            }
        }
        if now.saturating_sub(self.running_since) >= HEALTHY_NS {
            self.failures = 0;
            self.frozen_streak = 0;
            self.rate_attempted = None;
        }
    }
}
impl<B: AudioBackend, C: Clock> Drop for Supervisor<B, C> {
    fn drop(&mut self) {
        self.close();
    }
}
