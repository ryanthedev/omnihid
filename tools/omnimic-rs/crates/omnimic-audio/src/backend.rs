//! Hardware-independent audio ports, plus a deterministic in-memory backend.
use crate::{
    capture::{BufferRef, CaptureIo},
    playback::{BufferMut, PlaybackIo},
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fmt,
    rc::Rc,
};

pub type DeviceId = u32;

/// Bits accumulated by property listeners and drained by [`AudioBackend::take_events`].
pub mod event {
    pub const DEVICES: u32 = 1;
    pub const DEFAULT_INPUT: u32 = 1 << 1;
    pub const SERVICE_RESTARTED: u32 = 1 << 2;
    pub const DEVICE_ALIVE: u32 = 1 << 3;
    pub const NOMINAL_RATE: u32 = 1 << 4;
    pub const STREAM_CONFIG: u32 = 1 << 5;
    pub const OVERLOAD: u32 = 1 << 6;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Unknown,
    BuiltIn,
    Usb,
    Bluetooth,
    Virtual,
    Aggregate,
    Other(u32),
}
impl Transport {
    /// Software devices can loop the sink straight back into capture.
    pub fn is_software(self) -> bool {
        matches!(self, Self::Virtual | Self::Aggregate)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub uid: String,
    pub name: String,
    pub transport: Transport,
    pub input_channels: u32,
    pub output_channels: u32,
    pub sample_rate: f64,
}

/// What `OmniMic.driver` reports about itself in its `'omst'` property: a dictionary whose
/// keys are the names of these fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingDriverStatus {
    /// Session of the ring that was attached last.
    pub session_id: u64,
    pub closes: u64,
    pub reopens: u64,
    pub version: u32,
    /// The driver panicked and only plays silence until it is restarted.
    pub poisoned: bool,
    pub client_count: u32,
    pub attached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicAuthorization {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BackendError {
    /// The device disappeared.
    Lost,
    /// The native stream is not packed Float32 linear PCM.
    Format,
    /// The device does not run at 48 kHz.
    Rate(f64),
    /// An operating-system status code.
    Os(i32),
    /// The driver's status lacks this entry, or it has the wrong type.
    Status(&'static str),
}
impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lost => f.write_str("audio device disappeared"),
            Self::Format => f.write_str("device format is not native packed Float32"),
            Self::Rate(hz) => write!(f, "device runs at {hz} Hz, not 48000 Hz"),
            Self::Os(code) => write!(f, "CoreAudio status {code}"),
            Self::Status(key) => write!(f, "driver status has no valid {key:?}"),
        }
    }
}
impl std::error::Error for BackendError {}

/// Failed opens hand the callback state back so its ring survives the retry.
pub type OpenError<T> = (BackendError, Box<T>);

pub trait AudioBackend {
    /// A running stream. Callers return it through `close_*`.
    type Capture;
    type Playback;
    fn list_devices(&self) -> Result<Vec<DeviceInfo>, BackendError>;
    fn default_input(&self) -> Result<Option<DeviceId>, BackendError>;
    fn device_by_uid(&self, uid: &str) -> Result<Option<DeviceId>, BackendError>;
    fn mic_authorization(&self) -> MicAuthorization;
    /// `Ok` only for 48 kHz native-endian packed Float32. [`BackendError::Rate`] means that
    /// the rate is the only problem.
    fn check_format(&self, id: DeviceId, direction: Direction) -> Result<(), BackendError>;
    /// `Ok` only once the device reports the new rate.
    fn set_nominal_rate(&self, id: DeviceId, hz: f64) -> Result<(), BackendError>;
    fn open_capture(
        &mut self,
        id: DeviceId,
        io: Box<CaptureIo>,
    ) -> Result<Self::Capture, OpenError<CaptureIo>>;
    /// Returns only when the callback can no longer run.
    fn close_capture(&mut self, stream: Self::Capture) -> Box<CaptureIo>;
    fn open_playback(
        &mut self,
        id: DeviceId,
        io: Box<PlaybackIo>,
    ) -> Result<Self::Playback, OpenError<PlaybackIo>>;
    fn close_playback(&mut self, stream: Self::Playback) -> Box<PlaybackIo>;
    /// Atomically drain [`event`] bits.
    fn take_events(&self) -> u32;
    /// Register the system-wide listeners again. An audio service restart discards
    /// them, so call this after every [`event::SERVICE_RESTARTED`] and retry failures.
    /// System events can go unreported until it succeeds.
    fn rebuild_listeners(&mut self) -> Result<(), BackendError>;
}

pub trait Clock {
    /// Monotonic time that stops during system sleep.
    fn now_ns(&self) -> u64;
    /// Monotonic time that includes system sleep.
    fn continuous_ns(&self) -> u64;
}

/// A real-time-safe mono source called from the render callback.
pub trait PullSource: Send {
    /// Fill all of `out`; write silence for samples that are unavailable.
    fn pull(&mut self, out: &mut [f32]);
}

#[derive(Clone, Default)]
pub struct FakeClock(Rc<(Cell<u64>, Cell<u64>)>);
impl FakeClock {
    pub fn advance_ns(&self, ns: u64) {
        self.0.0.set(self.0.0.get() + ns);
    }
    pub fn sleep_ns(&self, ns: u64) {
        self.0.1.set(self.0.1.get() + ns);
    }
}
impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        self.0.0.get()
    }
    fn continuous_ns(&self) -> u64 {
        self.0.0.get() + self.0.1.get()
    }
}

/// A scripted change that runs during a backend call.
pub type FakeHook = Box<dyn FnOnce(&mut FakeState)>;

/// State scripted by tests. Clones of a backend share it.
pub struct FakeState {
    pub devices: Vec<DeviceInfo>,
    pub default_input: Option<DeviceId>,
    pub authorization: MicAuthorization,
    pub float_format: bool,
    /// Returned by every format check.
    pub format_error: Option<BackendError>,
    /// Whether nominal-rate writes take effect.
    pub rate_settable: bool,
    /// Runs after the next nominal-rate write, which blocks on real hardware.
    pub after_rate_write: Option<FakeHook>,
    pub open_errors: VecDeque<BackendError>,
    pub listener_errors: VecDeque<BackendError>,
    /// Successful listener registrations after the first.
    pub listener_rebuilds: u32,
    listening: bool,
    events: u32,
    pub rate_writes: Vec<(DeviceId, f64)>,
    pub opened: Vec<DeviceId>,
    capture: Option<(DeviceId, Box<CaptureIo>)>,
    playback: Option<(DeviceId, Box<PlaybackIo>)>,
}
#[derive(Clone)]
pub struct FakeBackend(Rc<RefCell<FakeState>>);
impl FakeBackend {
    pub fn new(devices: Vec<DeviceInfo>, default_input: Option<DeviceId>) -> Self {
        Self(Rc::new(RefCell::new(FakeState {
            devices,
            default_input,
            authorization: MicAuthorization::Authorized,
            float_format: true,
            format_error: None,
            rate_settable: true,
            after_rate_write: None,
            open_errors: VecDeque::new(),
            listener_errors: VecDeque::new(),
            listener_rebuilds: 0,
            listening: true,
            events: 0,
            rate_writes: Vec::new(),
            opened: Vec::new(),
            capture: None,
            playback: None,
        })))
    }
    pub fn device(id: DeviceId, uid: &str, transport: Transport) -> DeviceInfo {
        DeviceInfo {
            id,
            uid: uid.into(),
            name: uid.into(),
            transport,
            input_channels: 1,
            output_channels: 2,
            sample_rate: 48_000.,
        }
    }
    pub fn with<T>(&self, edit: impl FnOnce(&mut FakeState) -> T) -> T {
        edit(&mut self.0.borrow_mut())
    }
    /// Deliver [`event`] bits, unless a service restart discarded the listeners.
    pub fn notify(&self, bits: u32) {
        self.with(|s| {
            if s.listening {
                s.events |= bits;
            }
        });
    }
    /// Restart the audio service: one last notification, then no listeners.
    pub fn restart_service(&self) {
        self.notify(event::SERVICE_RESTARTED);
        self.with(|s| s.listening = false);
    }
    /// Run the capture callback body. Returns false when no stream is open.
    pub fn feed(&self, mono: &[f32], host_ns: u64) -> bool {
        self.with(|s| {
            s.capture.as_mut().is_some_and(|(_, io)| {
                io.capture(
                    &[BufferRef {
                        data: mono,
                        channels: 1,
                    }],
                    host_ns,
                );
                true
            })
        })
    }
    /// Run the render callback body. Returns false when no stream is open.
    pub fn render(&self, interleaved: &mut [f32], channels: usize) -> bool {
        self.with(|s| {
            s.playback.as_mut().is_some_and(|(_, io)| {
                io.render(&mut [BufferMut {
                    data: interleaved,
                    channels,
                }]);
                true
            })
        })
    }
}
impl AudioBackend for FakeBackend {
    type Capture = ();
    type Playback = ();
    fn list_devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        Ok(self.0.borrow().devices.clone())
    }
    fn default_input(&self) -> Result<Option<DeviceId>, BackendError> {
        Ok(self.0.borrow().default_input)
    }
    fn device_by_uid(&self, uid: &str) -> Result<Option<DeviceId>, BackendError> {
        let state = self.0.borrow();
        Ok(state.devices.iter().find(|d| d.uid == uid).map(|d| d.id))
    }
    fn mic_authorization(&self) -> MicAuthorization {
        self.0.borrow().authorization
    }
    fn check_format(&self, id: DeviceId, _: Direction) -> Result<(), BackendError> {
        let state = self.0.borrow();
        let device = state.devices.iter().find(|d| d.id == id);
        let device = device.ok_or(BackendError::Lost)?;
        if let Some(error) = state.format_error {
            Err(error)
        } else if !state.float_format {
            Err(BackendError::Format)
        } else if device.sample_rate != 48_000. {
            Err(BackendError::Rate(device.sample_rate))
        } else {
            Ok(())
        }
    }
    fn set_nominal_rate(&self, id: DeviceId, hz: f64) -> Result<(), BackendError> {
        self.with(|s| {
            s.rate_writes.push((id, hz));
            let settable = s.rate_settable;
            let device = s.devices.iter_mut().find(|d| d.id == id);
            let device = device.ok_or(BackendError::Lost)?;
            let result = if settable {
                device.sample_rate = hz;
                Ok(())
            } else {
                Err(BackendError::Rate(device.sample_rate))
            };
            if let Some(hook) = s.after_rate_write.take() {
                hook(s);
            }
            result
        })
    }
    fn open_capture(
        &mut self,
        id: DeviceId,
        io: Box<CaptureIo>,
    ) -> Result<(), OpenError<CaptureIo>> {
        self.with(|s| {
            assert!(s.capture.is_none(), "capture opened twice");
            if let Some(error) = s.open_errors.pop_front() {
                return Err((error, io));
            }
            s.opened.push(id);
            s.capture = Some((id, io));
            Ok(())
        })
    }
    fn close_capture(&mut self, (): ()) -> Box<CaptureIo> {
        self.with(|s| s.capture.take().expect("no capture stream").1)
    }
    fn open_playback(
        &mut self,
        id: DeviceId,
        io: Box<PlaybackIo>,
    ) -> Result<(), OpenError<PlaybackIo>> {
        self.with(|s| {
            assert!(s.playback.is_none(), "playback opened twice");
            if let Some(error) = s.open_errors.pop_front() {
                return Err((error, io));
            }
            s.opened.push(id);
            s.playback = Some((id, io));
            Ok(())
        })
    }
    fn close_playback(&mut self, (): ()) -> Box<PlaybackIo> {
        self.with(|s| s.playback.take().expect("no playback stream").1)
    }
    fn take_events(&self) -> u32 {
        self.with(|s| std::mem::take(&mut s.events))
    }
    fn rebuild_listeners(&mut self) -> Result<(), BackendError> {
        self.with(|s| {
            s.listening = false;
            if let Some(error) = s.listener_errors.pop_front() {
                return Err(error);
            }
            s.listening = true;
            s.listener_rebuilds += 1;
            Ok(())
        })
    }
}
