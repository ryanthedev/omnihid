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
/// The UID of the virtual microphone that `OmniMic.driver` provides.
pub const OMNIMIC_UID: &str = "OmniMic_UID";

/// How a configured device is identified. The kinds never stand in for each other:
/// device names are not unique, and anyone can name a device like another's UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSelector {
    /// The persistent CoreAudio UID.
    Uid(String),
    /// An exact name, which must match one device only.
    Name(String),
}
impl fmt::Display for DeviceSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uid(uid) => write!(f, "with UID {uid:?}"),
            Self::Name(name) => write!(f, "named {name:?}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    Missing(DeviceSelector),
    Ambiguous(String),
    NoDefaultInput,
    /// A virtual or aggregate input without `allow_virtual_input`.
    SoftwareInput(String),
    /// OmniMic's own output without `allow_virtual_input`.
    SelfCapture(String),
    NoChannels(String),
    Backend(String),
}
impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(d) => write!(f, "no audio device {d}"),
            Self::Ambiguous(d) => write!(f, "several devices are named {d:?}; use a UID"),
            Self::NoDefaultInput => f.write_str("no default input device"),
            Self::SoftwareInput(d) => {
                write!(f, "refusing virtual or aggregate input {d:?}")
            }
            Self::SelfCapture(d) => write!(f, "refusing to capture OmniMic itself: {d:?}"),
            Self::NoChannels(d) => write!(f, "device {d:?} has no channels in this direction"),
            Self::Backend(e) => write!(f, "device lookup failed: {e}"),
        }
    }
}
impl std::error::Error for ResolveError {}

fn failed(error: BackendError) -> ResolveError {
    ResolveError::Backend(error.to_string())
}
fn find<B: AudioBackend>(backend: &B, wanted: &DeviceSelector) -> Result<DeviceInfo, ResolveError> {
    let missing = || ResolveError::Missing(wanted.clone());
    match wanted {
        DeviceSelector::Uid(uid) => {
            let id = backend.device_by_uid(uid).map_err(failed)?;
            let id = id.ok_or_else(missing)?;
            let devices = backend.list_devices().map_err(failed)?;
            let mut devices = devices.into_iter();
            devices.find(|d| d.id == id && d.uid == *uid)
        }
        DeviceSelector::Name(name) => {
            let mut devices = backend.list_devices().map_err(failed)?;
            devices.retain(|d| d.name == *name);
            if devices.len() > 1 {
                return Err(ResolveError::Ambiguous(name.clone()));
            }
            devices.pop()
        }
    }
    .ok_or_else(missing)
}
pub fn resolve_output<B: AudioBackend>(
    backend: &B,
    wanted: &DeviceSelector,
) -> Result<DeviceInfo, ResolveError> {
    let device = find(backend, wanted)?;
    if device.output_channels == 0 {
        return Err(ResolveError::NoChannels(device.name));
    }
    Ok(device)
}
/// Whether this is the virtual microphone that OmniMic plays into, or is named like it.
/// This holds whatever transport the device reports. macOS can make it the default input
/// when the real microphone is unplugged, and capturing it would feed OmniMic to itself.
pub fn is_omnimic_device(device: &DeviceInfo) -> bool {
    device.uid == OMNIMIC_UID || device.name.to_lowercase().contains("omnimic")
}
/// Look up an input by UID to find out whether it is there, such as OmniMic's own device.
/// Unlike [`resolve_input`] this does not say that the device may be captured.
pub fn resolve_input_by_uid<B: AudioBackend>(
    backend: &B,
    uid: &str,
) -> Result<DeviceInfo, ResolveError> {
    let device = find(backend, &DeviceSelector::Uid(uid.into()))?;
    if device.input_channels == 0 {
        return Err(ResolveError::NoChannels(device.name));
    }
    Ok(device)
}
/// The input to capture. Without `allow_virtual_input` this is never OmniMic's own device,
/// however it was selected.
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
    } else if is_omnimic_device(&device) && !config.allow_virtual_input {
        Err(ResolveError::SelfCapture(device.name))
    } else if device.transport.is_software() && !config.allow_virtual_input {
        Err(ResolveError::SoftwareInput(device.name))
    } else {
        Ok(device)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CaptureConfig {
    /// `None` follows the system default.
    pub input: Option<DeviceSelector>,
    /// Permit virtual and aggregate inputs, and OmniMic's own device. Only for tests of
    /// the sink, never for the microphone.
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
    authorization: Option<MicAuthorization>,
    watch: Watch,
    running_since: u64,
    sleep_offset: u64,
    failures: u32,
    /// UID of the last device that froze, and its freezes since it was last healthy.
    frozen: Option<(String, u32)>,
    rate_attempted: Option<DeviceId>,
    /// The audio service restarted and the backend's listeners are not yet rebuilt.
    listeners_lost: bool,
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
            authorization: None,
            watch: Watch::default(),
            running_since: 0,
            sleep_offset,
            failures: 0,
            frozen: None,
            rate_attempted: None,
            listeners_lost: false,
        }
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn stats(&self) -> &Stats {
        &self.stats
    }
    /// Microphone access when it was last needed. `None` before that.
    pub fn authorization(&self) -> Option<MicAuthorization> {
        self.authorization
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
        // Remember this whatever the state, because draining the bit forgets it.
        self.listeners_lost |= events & event::SERVICE_RESTARTED != 0;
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
            let streak = self.frozen_streak().saturating_add(1);
            self.frozen = self.device.as_ref().map(|d| (d.uid.clone(), streak));
        }
        self.state = State::Fault(fault);
    }
    fn fail(&mut self, error: BackendError) {
        let fault = match error {
            BackendError::Lost => Fault::Lost,
            BackendError::Rate(_) => Fault::RateMismatch,
            BackendError::Format | BackendError::Os(_) | BackendError::Status(_) => Fault::Refused,
        };
        self.fault(fault, error);
    }
    /// How often the current device froze since it was last healthy.
    fn frozen_streak(&self) -> u32 {
        match (&self.frozen, &self.device) {
            (Some((uid, streak)), Some(device)) if *uid == device.uid => *streak,
            _ => 0,
        }
    }
    fn backoff(&self, fault: Fault) -> u64 {
        // The first two frozen rungs (reopen, then rate bounce) retry at once.
        let step = match fault {
            Fault::Frozen if self.frozen_streak() <= 2 => return 0,
            Fault::Frozen => self.frozen_streak() - 2,
            Fault::Lost | Fault::Stalled => self.failures,
            Fault::Refused | Fault::RateMismatch | Fault::TccDenied => self.failures + 3,
        };
        ((100 * MS) << step.saturating_sub(1).min(6)).min(5 * SEC)
    }
    fn resolve(&mut self) {
        // Rebuild before looking, so that any later change raises an event.
        if self.listeners_lost {
            if let Err(error) = self.backend.rebuild_listeners() {
                let reason = format!("cannot register audio listeners: {error}");
                return self.fault(Fault::Lost, reason);
            }
            self.listeners_lost = false;
        }
        if let Some(device) = self.permitted_input() {
            self.device = Some(device);
            self.state = State::Starting;
        }
    }
    /// The input to open according to the current devices, default and authorization.
    /// Faults when there is none.
    fn permitted_input(&mut self) -> Option<DeviceInfo> {
        let authorization = self.backend.mic_authorization();
        self.authorization = Some(authorization);
        if authorization != MicAuthorization::Authorized {
            let reason = format!("microphone authorization is {authorization:?}");
            self.fault(Fault::TccDenied, reason);
            return None;
        }
        match resolve_input(&self.backend, &self.config) {
            Ok(device) => Some(device),
            Err(error) => {
                self.device = None;
                let fault = match error {
                    ResolveError::Missing(_)
                    | ResolveError::NoDefaultInput
                    | ResolveError::Backend(_) => Fault::Lost,
                    ResolveError::Ambiguous(_)
                    | ResolveError::SoftwareInput(_)
                    | ResolveError::SelfCapture(_)
                    | ResolveError::NoChannels(_) => Fault::Refused,
                };
                self.fault(fault, error);
                None
            }
        }
    }
    /// Whether `device` is still the permitted input. Returns false after a transition.
    fn still_permitted(&mut self, device: &DeviceInfo) -> bool {
        let Some(found) = self.permitted_input() else {
            return false;
        };
        let same =
            found.id == device.id && found.uid == device.uid && found.transport == device.transport;
        if !same {
            self.state = State::Resolving;
        }
        same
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
        let Some(device) = self.device.clone().filter(|_| !self.listeners_lost) else {
            self.state = State::Resolving;
            return;
        };
        let id = device.id;
        // Anything may have changed since the last tick, and again while `prepare`
        // waited for a rate change.
        if !self.still_permitted(&device) {
            return;
        }
        if let Err(error) = self.prepare(id) {
            return self.fail(error);
        }
        if !self.still_permitted(&device) {
            return;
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
        let mut may_set_rate = self.rate_attempted != Some(id);
        if self.frozen_streak() >= 2 {
            // Changing the rate makes the USB driver rebuild its stream.
            match self.backend.set_nominal_rate(id, 44_100.) {
                Ok(()) => self.backend.set_nominal_rate(id, RATE_HZ)?,
                Err(error) => {
                    // Fixed-rate devices reject this. Report it, and let the format
                    // check decide whether the device can still be reopened. A slow
                    // device may have changed after all, and then needs restoring.
                    self.stats.last_error = Some(format!("rate bounce failed: {error}"));
                    may_set_rate = true;
                }
            }
        }
        match self.backend.check_format(id, Direction::Input) {
            Err(BackendError::Rate(_)) if may_set_rate => {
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
            if self.frozen_streak() > 0 {
                self.frozen = None;
            }
            self.rate_attempted = None;
        }
    }
}
impl<B: AudioBackend, C: Clock> Drop for Supervisor<B, C> {
    fn drop(&mut self) {
        self.close();
    }
}
