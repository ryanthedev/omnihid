//! Typed access to `AudioObject` properties and listeners.
use crate::backend::{BackendError, RingDriverStatus, event};
use objc2_core_audio::*;
use objc2_core_audio_types::AudioStreamBasicDescription;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, ConcreteType,
};
use std::{
    ffi::c_void,
    mem::{MaybeUninit, size_of},
    ptr::{NonNull, null},
    sync::atomic::{AtomicU32, Ordering},
    thread::Thread,
};

/// `kAudioObjectSystemObject`, which the bindings type as a C `int`.
pub(super) const SYSTEM: AudioObjectID = kAudioObjectSystemObject.unsigned_abs();

#[allow(non_upper_case_globals)] // CoreAudio constant names
pub(super) fn check(status: i32) -> Result<(), BackendError> {
    match status {
        0 => Ok(()),
        kAudioHardwareBadObjectError | kAudioHardwareBadDeviceError => Err(BackendError::Lost),
        code => Err(BackendError::Os(code)),
    }
}

pub(super) fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}
pub(super) fn global(selector: u32) -> AudioObjectPropertyAddress {
    address(selector, kAudioObjectPropertyScopeGlobal)
}

/// Types the HAL fills in as plain bytes.
///
/// # Safety
/// Every bit pattern must be a valid value.
pub(super) unsafe trait Pod: Copy {}
// SAFETY: these are integers, floats, or C structs made only of them.
unsafe impl Pod for u32 {}
// SAFETY: as above.
unsafe impl Pod for f64 {}
// SAFETY: as above.
unsafe impl Pod for AudioStreamBasicDescription {}

fn data_size<T>() -> u32 {
    u32::try_from(size_of::<T>()).expect("property types are small")
}

pub(super) fn has(id: AudioObjectID, mut address: AudioObjectPropertyAddress) -> bool {
    // SAFETY: `address` outlives the call.
    unsafe { AudioObjectHasProperty(id, NonNull::from(&mut address)) }
}

/// Read a fixed-size property, with an optional pointer-sized qualifier.
fn read<T>(
    id: AudioObjectID,
    mut address: AudioObjectPropertyAddress,
    qualifier: Option<&*const CFString>,
) -> Result<MaybeUninit<T>, BackendError> {
    let mut value = MaybeUninit::<T>::zeroed();
    let mut size = data_size::<T>();
    let (qualifier_size, qualifier) = qualifier.map_or((0, null()), |q| {
        (
            data_size::<*const CFString>(),
            std::ptr::from_ref(q).cast::<c_void>(),
        )
    });
    // SAFETY: every pointer outlives the call and the sizes match the pointees.
    check(unsafe {
        AudioObjectGetPropertyData(
            id,
            NonNull::from(&mut address),
            qualifier_size,
            qualifier,
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    })?;
    if size == data_size::<T>() {
        Ok(value)
    } else {
        Err(BackendError::Os(kAudioHardwareBadPropertySizeError))
    }
}

pub(super) fn get<T: Pod>(
    id: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<T, BackendError> {
    // SAFETY: fully written by the HAL, and `Pod` admits any bit pattern.
    read(id, address, None).map(|v| unsafe { v.assume_init() })
}

pub(super) fn get_string(
    id: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<String, BackendError> {
    // SAFETY: a nullable pointer; the zeroed initial value is `None`.
    let raw = read::<Option<NonNull<CFString>>>(id, address, None)
        .map(|v| unsafe { v.assume_init() })?
        .ok_or(BackendError::Os(kAudioHardwareUnspecifiedError))?;
    // SAFETY: the HAL returns CFString properties with a +1 retain for the caller.
    Ok(unsafe { CFRetained::from_raw(raw) }.to_string())
}

pub(super) fn set_string(
    id: AudioObjectID,
    mut address: AudioObjectPropertyAddress,
    value: &str,
) -> Result<(), BackendError> {
    let value = CFString::from_str(value);
    let mut data: *const CFString = &raw const *value;
    // SAFETY: every pointer outlives the call. The property's data is the string reference,
    // which the HAL retains if it keeps it.
    check(unsafe {
        AudioObjectSetPropertyData(
            id,
            NonNull::from(&mut address),
            0,
            null(),
            data_size::<*const CFString>(),
            NonNull::from(&mut data).cast(),
        )
    })
}

/// Custom CoreAudio property selector for `OmniMic.driver`'s status dictionary (`'omst'`).
pub(super) const PROP_STATUS_SELECTOR: u32 = u32::from_be_bytes(*b"omst");

/// Read a property list, of any type.
///
/// # Safety
/// The addressed property on `id` must return an owned (+1 retained) Core Foundation
/// object pointer.
unsafe fn get_plist(
    id: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<CFRetained<CFType>, BackendError> {
    // SAFETY: a nullable pointer; the zeroed initial value is `None`.
    let raw = read::<Option<NonNull<CFType>>>(id, address, None)
        .map(|v| unsafe { v.assume_init() })?
        .ok_or(BackendError::Os(kAudioHardwareUnspecifiedError))?;
    // SAFETY: caller guarantees the HAL returns a +1 retained CFType for this property.
    Ok(unsafe { CFRetained::from_raw(raw) })
}
pub(super) fn get_status(
    id: AudioObjectID,
    selector: u32,
) -> Result<RingDriverStatus, BackendError> {
    if selector != PROP_STATUS_SELECTOR {
        return Err(BackendError::Os(kAudioHardwareUnknownPropertyError));
    }
    if get_string(id, global(kAudioDevicePropertyDeviceUID))? != crate::supervisor::OMNIMIC_UID {
        return Err(BackendError::Os(kAudioHardwareUnknownPropertyError));
    }
    // SAFETY: `id` is `OmniMic.driver` (`OmniMic_UID`), whose global `'omst'` property
    // returns an owned (+1 retained) CFPropertyList/CFDictionary.
    let plist = unsafe { get_plist(id, global(PROP_STATUS_SELECTOR))? };
    parse_status(&plist)
}
/// Every entry is required, so that a driver that does not match is noticed.
fn parse_status(plist: &CFType) -> Result<RingDriverStatus, BackendError> {
    let status: &CFDictionary = plist
        .downcast_ref()
        .ok_or(BackendError::Status("dictionary"))?;
    // SAFETY: the keys and values of a property list are CF objects.
    let status = unsafe { status.cast_unchecked::<CFType, CFType>() };
    fn entry<T: ConcreteType>(
        status: &CFDictionary<CFType, CFType>,
        key: &'static str,
    ) -> Result<CFRetained<T>, BackendError> {
        status
            .get(&CFString::from_str(key))
            .and_then(|value| value.downcast::<T>().ok())
            .ok_or(BackendError::Status(key))
    }
    let count = |key| {
        let number = entry::<CFNumber>(status, key)?.as_i64();
        let number = number.and_then(|n| u64::try_from(n).ok());
        number.ok_or(BackendError::Status(key))
    };
    let small = |key| u32::try_from(count(key)?).map_err(|_| BackendError::Status(key));
    let flag = |key| Ok(entry::<CFBoolean>(status, key)?.as_bool());
    Ok(RingDriverStatus {
        session_id: count("session_id")?,
        closes: count("closes")?,
        reopens: count("reopens")?,
        version: small("version")?,
        poisoned: flag("poisoned")?,
        client_count: small("client_count")?,
        attached: flag("attached")?,
    })
}

/// Translate a persistent UID. Returns `None` when no such device is present.
pub(super) fn translate_uid(uid: &str) -> Result<Option<AudioObjectID>, BackendError> {
    let uid = CFString::from_str(uid);
    let qualifier: *const CFString = &raw const *uid;
    let address = global(kAudioHardwarePropertyTranslateUIDToDevice);
    let id = read::<u32>(SYSTEM, address, Some(&qualifier))?;
    // SAFETY: fully written by the HAL.
    let id = unsafe { id.assume_init() };
    Ok((id != kAudioObjectUnknown).then_some(id))
}

/// Read a variable-size property into 8-byte aligned storage.
pub(super) fn get_blob(
    id: AudioObjectID,
    mut address: AudioObjectPropertyAddress,
) -> Result<(Vec<u64>, usize), BackendError> {
    let mut size = 0;
    // SAFETY: both pointers outlive the call.
    check(unsafe {
        AudioObjectGetPropertyDataSize(
            id,
            NonNull::from(&mut address),
            0,
            null(),
            NonNull::from(&mut size),
        )
    })?;
    let mut data = vec![0_u64; (size as usize).div_ceil(8).max(2)];
    // SAFETY: `data` holds at least `size` writable bytes.
    check(unsafe {
        AudioObjectGetPropertyData(
            id,
            NonNull::from(&mut address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(data.as_mut_slice()).cast(),
        )
    })?;
    Ok((data, size as usize))
}

pub(super) fn get_ids(
    id: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<Vec<AudioObjectID>, BackendError> {
    let (data, size) = get_blob(id, address)?;
    Ok(data
        .iter()
        .flat_map(|word| {
            let bytes = word.to_ne_bytes();
            let [a, b, c, d, e, f, g, h] = bytes;
            [
                u32::from_ne_bytes([a, b, c, d]),
                u32::from_ne_bytes([e, f, g, h]),
            ]
        })
        .take(size / size_of::<AudioObjectID>())
        .collect())
}

pub(super) fn set<T: Pod>(
    id: AudioObjectID,
    mut address: AudioObjectPropertyAddress,
    mut value: T,
) -> Result<(), BackendError> {
    // SAFETY: every pointer outlives the call and the size matches `value`.
    check(unsafe {
        AudioObjectSetPropertyData(
            id,
            NonNull::from(&mut address),
            0,
            null(),
            data_size::<T>(),
            NonNull::from(&mut value).cast(),
        )
    })
}

/// Written by listeners and drained by the supervisor thread.
pub(super) struct Notifier {
    pub events: AtomicU32,
    pub owner: Thread,
}

pub(super) fn event_bit(selector: u32) -> u32 {
    #[allow(non_upper_case_globals)] // CoreAudio constant names
    match selector {
        kAudioHardwarePropertyDevices => event::DEVICES,
        kAudioHardwarePropertyDefaultInputDevice => event::DEFAULT_INPUT,
        kAudioHardwarePropertyServiceRestarted => event::SERVICE_RESTARTED,
        kAudioDevicePropertyDeviceIsAlive => event::DEVICE_ALIVE,
        kAudioDevicePropertyNominalSampleRate => event::NOMINAL_RATE,
        kAudioDevicePropertyStreamConfiguration => event::STREAM_CONFIG,
        kAudioDeviceProcessorOverload => event::OVERLOAD,
        _ => 0,
    }
}

unsafe extern "C-unwind" fn on_change(
    _: AudioObjectID,
    count: u32,
    addresses: NonNull<AudioObjectPropertyAddress>,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the `&'static Notifier` given at registration.
    let notifier = unsafe { &*client.cast::<Notifier>().cast_const() };
    // SAFETY: the HAL passes `count` valid addresses.
    let changed = unsafe { std::slice::from_raw_parts(addresses.as_ptr(), count as usize) };
    let bits = changed
        .iter()
        .fold(0, |bits, a| bits | event_bit(a.mSelector));
    if bits != 0 {
        notifier.events.fetch_or(bits, Ordering::Release);
        notifier.owner.unpark();
    }
    0
}

/// One listener registration, removed on drop.
pub(super) struct Listener {
    id: AudioObjectID,
    address: AudioObjectPropertyAddress,
    /// `'static` because the HAL may still deliver a queued notification after
    /// removal returns.
    notifier: &'static Notifier,
}
impl Listener {
    pub fn new(
        id: AudioObjectID,
        mut address: AudioObjectPropertyAddress,
        notifier: &'static Notifier,
    ) -> Result<Self, BackendError> {
        // SAFETY: `on_change` only reads `notifier`, which lives forever.
        check(unsafe {
            AudioObjectAddPropertyListener(
                id,
                NonNull::from(&mut address),
                Some(on_change),
                std::ptr::from_ref(notifier).cast_mut().cast(),
            )
        })?;
        Ok(Self {
            id,
            address,
            notifier,
        })
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: matches the arguments used at registration. Failure means the
        // object is gone, and its listeners with it.
        unsafe {
            AudioObjectRemovePropertyListener(
                self.id,
                NonNull::from(&mut self.address),
                Some(on_change),
                std::ptr::from_ref(self.notifier).cast_mut().cast(),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_only_sets_bits_and_unparks() {
        let notifier = Notifier {
            events: AtomicU32::new(0),
            owner: std::thread::current(),
        };
        let mut changed = [
            global(kAudioHardwarePropertyDevices),
            global(kAudioDeviceProcessorOverload),
            global(kAudioObjectPropertyName),
        ];
        let client = std::ptr::from_ref(&notifier).cast_mut().cast();
        // SAFETY: the arguments describe live locals.
        let status = unsafe { on_change(SYSTEM, 3, NonNull::from(&mut changed[0]), client) };
        assert_eq!(status, 0);
        // Returns at once because the token was made available.
        std::thread::park();
        assert_eq!(
            notifier.events.load(Ordering::Acquire),
            event::DEVICES | event::OVERLOAD
        );
    }
    fn status_with(change: Option<(&'static str, Option<&CFType>)>) -> CFRetained<CFDictionary> {
        let number = CFNumber::new_i64;
        let (session, closes, reopens) = (number(i64::MAX), number(2), number(3));
        let (version, clients) = (CFNumber::new_i32(1), CFNumber::new_i32(4));
        let mut entries: Vec<(&str, &CFType)> = vec![
            ("session_id", &session),
            ("closes", &closes),
            ("reopens", &reopens),
            ("version", &version),
            ("poisoned", CFBoolean::new(false)),
            ("client_count", &clients),
            ("attached", CFBoolean::new(true)),
        ];
        if let Some((key, value)) = change {
            entries.retain(|(k, _)| *k != key);
            entries.extend(value.map(|v| (key, v)));
        }
        let keys: Vec<_> = entries.iter().map(|(k, _)| CFString::from_str(k)).collect();
        let keys: Vec<&CFString> = keys.iter().map(|k| &**k).collect();
        let values: Vec<&CFType> = entries.iter().map(|(_, v)| *v).collect();
        let status = CFDictionary::from_slices(&keys, &values);
        // SAFETY: only forgets the types of the entries.
        unsafe { CFRetained::cast_unchecked(status) }
    }
    #[test]
    fn driver_status_is_parsed() {
        let expected = RingDriverStatus {
            session_id: i64::MAX.unsigned_abs(),
            closes: 2,
            reopens: 3,
            version: 1,
            poisoned: false,
            client_count: 4,
            attached: true,
        };
        assert_eq!(parse_status(&status_with(None)), Ok(expected));
        let more = CFNumber::new_i32(0);
        let status = status_with(Some(("added_later", Some(&more))));
        assert_eq!(parse_status(&status), Ok(expected));
    }
    #[test]
    fn incomplete_driver_status_is_an_error() {
        let text = CFString::from_str("1");
        let negative = CFNumber::new_i32(-1);
        for key in [
            "session_id",
            "closes",
            "reopens",
            "version",
            "poisoned",
            "client_count",
            "attached",
        ] {
            let bad: [Option<&CFType>; 3] = [None, Some(&text), Some(&negative)];
            for value in bad {
                let status = status_with(Some((key, value)));
                assert_eq!(parse_status(&status), Err(BackendError::Status(key)));
            }
        }
        let large = CFNumber::new_i64(1 << 32);
        let status = status_with(Some(("version", Some(&large))));
        assert_eq!(parse_status(&status), Err(BackendError::Status("version")));
        assert_eq!(parse_status(&text), Err(BackendError::Status("dictionary")));
    }
    #[test]
    fn missing_objects_report_lost() {
        assert_eq!(check(kAudioHardwareBadDeviceError), Err(BackendError::Lost));
        assert_eq!(check(-50), Err(BackendError::Os(-50)));
    }
    #[test]
    fn status_getter_rejects_arbitrary_selectors() {
        for selector in [
            kAudioDevicePropertyNominalSampleRate,
            kAudioDevicePropertyDeviceUID,
            u32::from_be_bytes(*b"omrg"),
        ] {
            assert_eq!(
                get_status(SYSTEM, selector),
                Err(BackendError::Os(kAudioHardwareUnknownPropertyError))
            );
        }
    }
}
