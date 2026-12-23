//! Device discovery, format checks and the CoreAudio [`AudioBackend`].
use super::{
    ioproc::HalStream,
    object::{
        Listener, Notifier, SYSTEM, address, get, get_blob, get_ids, get_status, get_string,
        global, has, set, set_string, translate_uid,
    },
};
use crate::{
    backend::{
        AudioBackend, BackendError, DeviceId, DeviceInfo, Direction, MicAuthorization, OpenError,
        RingDriverStatus, Transport,
    },
    capture::CaptureIo,
    playback::PlaybackIo,
    tcc,
};
use objc2_core_audio::*;
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, kAudioFormatFlagIsBigEndian,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM,
};
use std::{
    mem::offset_of,
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};

const RATE: f64 = 48_000.;
const RATE_CHANGE_TIMEOUT: Duration = Duration::from_secs(1);

fn is_rate(actual: f64, wanted: f64) -> bool {
    (actual - wanted).abs() < 0.5
}

#[allow(deprecated, non_upper_case_globals)] // Deprecated type, but devices still report it.
fn transport(code: u32) -> Transport {
    match code {
        kAudioDeviceTransportTypeUnknown => Transport::Unknown,
        kAudioDeviceTransportTypeBuiltIn => Transport::BuiltIn,
        kAudioDeviceTransportTypeUSB => Transport::Usb,
        kAudioDeviceTransportTypeBluetooth | kAudioDeviceTransportTypeBluetoothLE => {
            Transport::Bluetooth
        }
        kAudioDeviceTransportTypeVirtual => Transport::Virtual,
        kAudioDeviceTransportTypeAggregate | kAudioDeviceTransportTypeAutoAggregate => {
            Transport::Aggregate
        }
        code => Transport::Other(code),
    }
}

fn scope(direction: Direction) -> u32 {
    match direction {
        Direction::Input => kAudioObjectPropertyScopeInput,
        Direction::Output => kAudioObjectPropertyScopeOutput,
    }
}

fn channels(id: DeviceId, direction: Direction) -> Result<u32, BackendError> {
    let address = address(kAudioDevicePropertyStreamConfiguration, scope(direction));
    let (data, size) = get_blob(id, address)?;
    let entries = offset_of!(AudioBufferList, mBuffers);
    let list = data.as_ptr().cast::<AudioBufferList>();
    // SAFETY: `get_blob` returns at least 16 aligned, initialized bytes.
    let count = unsafe { (*list).mNumberBuffers } as usize;
    let fits = size.saturating_sub(entries) / size_of::<AudioBuffer>();
    Ok((0..count.min(fits))
        // SAFETY: entry `i` lies within the `size` bytes the HAL wrote.
        .map(|i| unsafe {
            (*data
                .as_ptr()
                .cast::<u8>()
                .add(entries)
                .cast::<AudioBuffer>()
                .add(i))
            .mNumberChannels
        })
        .sum())
}

fn describe(id: DeviceId) -> Result<DeviceInfo, BackendError> {
    let kind = global(kAudioDevicePropertyTransportType);
    Ok(DeviceInfo {
        id,
        uid: get_string(id, global(kAudioDevicePropertyDeviceUID))?,
        name: get_string(id, global(kAudioObjectPropertyName))?,
        transport: if has(id, kind) {
            transport(get(id, kind)?)
        } else {
            Transport::Unknown
        },
        input_channels: channels(id, Direction::Input)?,
        output_channels: channels(id, Direction::Output)?,
        sample_rate: get(id, global(kAudioDevicePropertyNominalSampleRate))?,
    })
}

fn is_native_packed_f32(format: &AudioStreamBasicDescription) -> bool {
    let flags = format.mFormatFlags;
    let interleaved = if flags & kAudioFormatFlagIsNonInterleaved == 0 {
        format.mChannelsPerFrame
    } else {
        1
    };
    let big_endian = flags & kAudioFormatFlagIsBigEndian != 0;
    format.mFormatID == kAudioFormatLinearPCM
        && flags & kAudioFormatFlagIsFloat != 0
        && flags & kAudioFormatFlagIsPacked != 0
        && big_endian == cfg!(target_endian = "big")
        && format.mBitsPerChannel == 32
        && format.mFramesPerPacket == 1
        && interleaved > 0
        && interleaved.checked_mul(4) == Some(format.mBytesPerFrame)
}

/// The CoreAudio backend. Property changes unpark the thread that built it.
pub struct HalBackend {
    notifier: &'static Notifier,
    system: Vec<Listener>,
}
fn system_listeners(notifier: &'static Notifier) -> Result<Vec<Listener>, BackendError> {
    [
        // First, so that a restart while the others register is still reported.
        kAudioHardwarePropertyServiceRestarted,
        kAudioHardwarePropertyDevices,
        kAudioHardwarePropertyDefaultInputDevice,
    ]
    .into_iter()
    .map(|selector| Listener::new(SYSTEM, global(selector), notifier))
    .collect()
}
impl HalBackend {
    /// Call this on the supervisor thread. Each call leaks one small notifier,
    /// because the HAL can deliver a notification after its listener is removed.
    pub fn new() -> Result<Self, BackendError> {
        let notifier: &Notifier = Box::leak(Box::new(Notifier {
            events: AtomicU32::new(0),
            owner: thread::current(),
        }));
        Ok(Self {
            notifier,
            system: system_listeners(notifier)?,
        })
    }
    /// Set a device-wide property that takes a string, such as `'omrg'` of the driver.
    pub fn set_string_property(
        &self,
        id: DeviceId,
        selector: u32,
        value: &str,
    ) -> Result<(), BackendError> {
        set_string(id, global(selector), value)
    }
    /// Read `OmniMic.driver`'s status from its `'omst'` property. Rejects any other selector
    /// or device, and fails if any field is missing.
    pub fn get_status_plist(
        &self,
        id: DeviceId,
        selector: u32,
    ) -> Result<RingDriverStatus, BackendError> {
        get_status(id, selector)
    }
    /// Channels of all streams in one direction. OmniMic's own device has no outputs.
    pub fn device_channels(&self, id: DeviceId, direction: Direction) -> Result<u32, BackendError> {
        channels(id, direction)
    }
    fn device_listeners(
        &self,
        id: DeviceId,
        direction: Direction,
    ) -> Result<Vec<Listener>, BackendError> {
        [
            global(kAudioDevicePropertyDeviceIsAlive),
            global(kAudioDevicePropertyNominalSampleRate),
            address(kAudioDevicePropertyStreamConfiguration, scope(direction)),
            global(kAudioDeviceProcessorOverload),
        ]
        .into_iter()
        .map(|address| Listener::new(id, address, self.notifier))
        .collect()
    }
}
impl AudioBackend for HalBackend {
    type Capture = HalStream<CaptureIo>;
    type Playback = HalStream<PlaybackIo>;

    fn list_devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        get_ids(SYSTEM, global(kAudioHardwarePropertyDevices))?
            .into_iter()
            .map(describe)
            // A device can vanish between listing and describing it.
            .filter(|d| !matches!(d, Err(BackendError::Lost)))
            .collect()
    }
    fn default_input(&self) -> Result<Option<DeviceId>, BackendError> {
        let id = get(SYSTEM, global(kAudioHardwarePropertyDefaultInputDevice))?;
        Ok((id != kAudioObjectUnknown).then_some(id))
    }
    fn device_by_uid(&self, uid: &str) -> Result<Option<DeviceId>, BackendError> {
        translate_uid(uid)
    }
    fn mic_authorization(&self) -> MicAuthorization {
        tcc::authorization_status()
    }
    fn check_format(&self, id: DeviceId, direction: Direction) -> Result<(), BackendError> {
        let mut rate: f64 = get(id, global(kAudioDevicePropertyNominalSampleRate))?;
        let streams = get_ids(id, address(kAudioDevicePropertyStreams, scope(direction)))?;
        if streams.is_empty() {
            return Err(BackendError::Format);
        }
        for stream in streams {
            let format: AudioStreamBasicDescription =
                get(stream, global(kAudioStreamPropertyVirtualFormat))?;
            if !is_native_packed_f32(&format) {
                return Err(BackendError::Format);
            }
            if is_rate(rate, RATE) {
                rate = format.mSampleRate;
            }
        }
        if is_rate(rate, RATE) {
            Ok(())
        } else {
            Err(BackendError::Rate(rate))
        }
    }
    /// Blocks until the device reports the new rate, for at most one second.
    fn set_nominal_rate(&self, id: DeviceId, hz: f64) -> Result<(), BackendError> {
        let address = global(kAudioDevicePropertyNominalSampleRate);
        set(id, address, hz)?;
        let deadline = Instant::now() + RATE_CHANGE_TIMEOUT;
        loop {
            let actual = get(id, address)?;
            if is_rate(actual, hz) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(BackendError::Rate(actual));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn open_capture(
        &mut self,
        id: DeviceId,
        io: Box<CaptureIo>,
    ) -> Result<Self::Capture, OpenError<CaptureIo>> {
        match self.device_listeners(id, Direction::Input) {
            Ok(listeners) => HalStream::open(id, io, listeners, true),
            Err(error) => Err((error, io)),
        }
    }
    fn close_capture(&mut self, stream: Self::Capture) -> Box<CaptureIo> {
        stream.close()
    }
    fn open_playback(
        &mut self,
        id: DeviceId,
        io: Box<PlaybackIo>,
    ) -> Result<Self::Playback, OpenError<PlaybackIo>> {
        match self.device_listeners(id, Direction::Output) {
            Ok(listeners) => HalStream::open(id, io, listeners, true),
            Err(error) => Err((error, io)),
        }
    }
    fn close_playback(&mut self, stream: Self::Playback) -> Box<PlaybackIo> {
        stream.close()
    }
    fn take_events(&self) -> u32 {
        self.notifier.events.swap(0, Ordering::AcqRel)
    }
    fn rebuild_listeners(&mut self) -> Result<(), BackendError> {
        // Remove the old ones first: a registration that survived the restart would
        // match the same proc and client as its replacement, and be removed instead.
        self.system.clear();
        self.system = system_listeners(self.notifier)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(flags: u32, channels: u32, bytes: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            mSampleRate: RATE,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: flags,
            mBytesPerPacket: bytes,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytes,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 32,
            mReserved: 0,
        }
    }
    #[test]
    fn only_native_packed_float_is_accepted() {
        let packed = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
        assert!(is_native_packed_f32(&format(packed, 2, 8)));
        assert!(is_native_packed_f32(&format(
            packed | kAudioFormatFlagIsNonInterleaved,
            2,
            4
        )));
        for bad in [
            format(kAudioFormatFlagIsPacked, 2, 8),
            format(kAudioFormatFlagIsFloat, 2, 8),
            format(packed | kAudioFormatFlagIsBigEndian, 2, 8),
            format(packed, 2, 16),
            format(packed, 0, 0),
        ] {
            assert!(!is_native_packed_f32(&bad), "{bad:?}");
        }
    }
    #[test]
    #[allow(deprecated)] // Deprecated type, but devices still report it.
    fn software_transports_are_recognized() {
        for code in [
            kAudioDeviceTransportTypeVirtual,
            kAudioDeviceTransportTypeAggregate,
            kAudioDeviceTransportTypeAutoAggregate,
        ] {
            assert!(transport(code).is_software());
        }
        assert_eq!(transport(kAudioDeviceTransportTypeUSB), Transport::Usb);
        assert_eq!(
            transport(kAudioDeviceTransportTypePCI),
            Transport::Other(kAudioDeviceTransportTypePCI)
        );
    }

    /// Reads properties only: no stream is started and nothing prompts.
    #[test]
    #[ignore = "queries the machine's real audio hardware"]
    fn real_devices_can_be_described() {
        let backend = HalBackend::new().unwrap();
        let devices = backend.list_devices().unwrap();
        assert!(!devices.is_empty());
        for d in &devices {
            println!(
                "{d:?} in={:?} out={:?}",
                backend.check_format(d.id, Direction::Input),
                backend.check_format(d.id, Direction::Output)
            );
            assert_eq!(backend.device_by_uid(&d.uid).unwrap(), Some(d.id));
            let channels = |direction| backend.device_channels(d.id, direction);
            assert_eq!(channels(Direction::Input), Ok(d.input_channels));
            assert_eq!(channels(Direction::Output), Ok(d.output_channels));
        }
        assert_eq!(backend.device_by_uid("no-such-uid").unwrap(), None);
        println!(
            "default {:?}, mic {:?}",
            backend.default_input(),
            backend.mic_authorization()
        );
    }

    /// Only `OmniMic.driver` has these properties, so nothing is changed.
    #[test]
    #[ignore = "queries the machine's real audio hardware"]
    fn real_devices_reject_the_driver_properties() {
        let backend = HalBackend::new().unwrap();
        let devices = backend.list_devices().unwrap();
        let other = devices.iter().find(|d| d.uid != "OmniMic_UID").unwrap();
        let selector = u32::from_be_bytes(*b"omrg");
        let set = backend.set_string_property(other.id, selector, "/omnimic.x");
        assert!(matches!(set, Err(BackendError::Os(_))), "{set:?}");
        let selector = u32::from_be_bytes(*b"omst");
        let status = backend.get_status_plist(other.id, selector);
        assert!(matches!(status, Err(BackendError::Os(_))), "{status:?}");
    }

    /// Registers listeners only: no stream is started and nothing prompts.
    #[test]
    #[ignore = "queries the machine's real audio hardware"]
    fn real_listeners_can_be_rebuilt() {
        let mut backend = HalBackend::new().unwrap();
        for _ in 0..3 {
            backend.rebuild_listeners().unwrap();
            assert_eq!(backend.system.len(), 3);
        }
    }

    /// Registers a silent render proc on a loopback device without starting it.
    #[test]
    #[ignore = "needs a Virtual device such as BlackHole"]
    fn unused_streams_can_be_disabled() {
        let backend = HalBackend::new().unwrap();
        let devices = backend.list_devices().unwrap();
        let loopback = devices
            .iter()
            .find(|d| d.transport == Transport::Virtual && d.input_channels > 0)
            .expect("no loopback device");
        let listeners = backend
            .device_listeners(loopback.id, Direction::Output)
            .unwrap();
        struct Silent;
        impl super::super::ioproc::Callback for Silent {
            const UNUSED_SCOPE: u32 = kAudioObjectPropertyScopeInput;
            unsafe fn run(&mut self, _: &super::super::ioproc::Cycle) {}
        }
        let stream = HalStream::open(loopback.id, Box::new(Silent), listeners, false);
        stream.map_err(|(error, _)| error).unwrap().close();
    }
}
