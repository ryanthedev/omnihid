//! CoreAudio property dispatch for PlugIn (1), Device (2), and Input Stream (3).
#![allow(non_upper_case_globals)]

use crate::{
    Driver,
    bundle::read_producer_uid,
    ffi::{
        AudioServerPlugInCustomPropertyInfo, Boolean, CFDictionaryRef, CFStringRef, OSStatus,
        kAudioDeviceClockAlgorithmRaw, kAudioDevicePropertyClockAlgorithm,
        kAudioDevicePropertyClockIsStable, kAudioDevicePropertyZeroTimeStampPeriod,
        kAudioObjectPlugInObject, kAudioObjectPropertyCustomPropertyInfoList,
        kAudioPlugInPropertyResourceBundle, kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeCFString,
        kAudioServerPlugInCustomPropertyDataTypeNone, kAudioStreamTerminalTypeMicrophone,
    },
    io::PERIOD,
};
use objc2_core_audio::*;
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioValueRange,
    kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use omnimic_ring::{
    OMNIMIC_NAME, OMNIMIC_UID, PROP_RING_SELECTOR, PROP_STATUS_SELECTOR, RATE, RING_VERSION,
    RingReader, TARGET_DELAY,
};
use std::{
    ffi::c_void,
    mem::{offset_of, size_of},
    ptr::null_mut,
    sync::atomic::Ordering,
};

pub const OBJ_PLUGIN: AudioObjectID = kAudioObjectPlugInObject;
pub const OBJ_DEVICE: AudioObjectID = 2;
pub const OBJ_STREAM_INPUT: AudioObjectID = 3;

const MANUFACTURER: &str = "OmniHID";
const MODEL_UID: &str = "OmniMic_ModelUID";

const DEVICE_CUSTOM_PROPERTIES: [AudioServerPlugInCustomPropertyInfo; 2] = [
    AudioServerPlugInCustomPropertyInfo {
        mSelector: PROP_RING_SELECTOR,
        mPropertyDataType: kAudioServerPlugInCustomPropertyDataTypeCFString,
        mQualifierDataType: kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    AudioServerPlugInCustomPropertyInfo {
        mSelector: PROP_STATUS_SELECTOR,
        mPropertyDataType: kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        mQualifierDataType: kAudioServerPlugInCustomPropertyDataTypeNone,
    },
];

pub fn input_asbd() -> AudioStreamBasicDescription {
    let endian_flag = if cfg!(target_endian = "big") {
        kAudioFormatFlagIsBigEndian
    } else {
        0
    };
    AudioStreamBasicDescription {
        mSampleRate: f64::from(RATE),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | endian_flag,
        mBytesPerPacket: 4,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4,
        mChannelsPerFrame: 1,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

fn input_ranged_format() -> AudioStreamRangedDescription {
    AudioStreamRangedDescription {
        mFormat: input_asbd(),
        mSampleRateRange: AudioValueRange {
            mMinimum: f64::from(RATE),
            mMaximum: f64::from(RATE),
        },
    }
}

fn is_main_element(element: u32) -> bool {
    element == kAudioObjectPropertyElementMain || element == kAudioObjectPropertyElementWildcard
}

fn is_global(scope: u32) -> bool {
    scope == kAudioObjectPropertyScopeGlobal || scope == kAudioObjectPropertyScopeWildcard
}

fn is_input(scope: u32) -> bool {
    scope == kAudioObjectPropertyScopeInput
}

fn is_output(scope: u32) -> bool {
    scope == kAudioObjectPropertyScopeOutput
}

fn is_global_or_io(scope: u32) -> bool {
    is_global(scope) || is_input(scope) || is_output(scope)
}

/// Write a Copy value into CoreAudio's output buffer, checking `in_data_size`.
unsafe fn write_value<T: Copy>(
    value: T,
    in_data_size: u32,
    out_data_size: *mut u32,
    out_data: *mut c_void,
) -> OSStatus {
    let needed = size_of::<T>() as u32;
    if in_data_size < needed {
        return kAudioHardwareBadPropertySizeError;
    }
    if out_data.is_null() || out_data_size.is_null() {
        return kAudioHardwareIllegalOperationError;
    }
    // SAFETY: caller provided a buffer of at least `needed` bytes.
    unsafe {
        std::ptr::write_unaligned(out_data.cast::<T>(), value);
        *out_data_size = needed;
    }
    0
}

/// Write a slice of Copy values (up to what fits in `in_data_size`).
unsafe fn write_slice<T: Copy>(
    values: &[T],
    in_data_size: u32,
    out_data_size: *mut u32,
    out_data: *mut c_void,
) -> OSStatus {
    if out_data_size.is_null() {
        return kAudioHardwareIllegalOperationError;
    }
    let elem = size_of::<T>();
    let max_count = (in_data_size as usize).checked_div(elem).unwrap_or(0);
    let count = values.len().min(max_count);
    let bytes = count * elem;
    if bytes > 0 {
        if out_data.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        // SAFETY: `count * elem <= in_data_size`, non-overlapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                values.as_ptr().cast::<u8>(),
                out_data.cast::<u8>(),
                bytes,
            );
        }
    }
    // SAFETY: `out_data_size` is non-null.
    unsafe {
        *out_data_size = bytes as u32;
    }
    0
}

/// Write a +1 retained `CFString` pointer into CoreAudio's output buffer.
unsafe fn write_cf_string(
    s: &str,
    in_data_size: u32,
    out_data_size: *mut u32,
    out_data: *mut c_void,
) -> OSStatus {
    let needed = size_of::<CFStringRef>() as u32;
    if in_data_size < needed {
        return kAudioHardwareBadPropertySizeError;
    }
    if out_data.is_null() || out_data_size.is_null() {
        return kAudioHardwareIllegalOperationError;
    }
    let retained = CFString::from_str(s);
    let raw: CFStringRef = CFRetained::into_raw(retained).as_ptr();
    // SAFETY: `out_data` has at least `size_of::<CFStringRef>()` bytes.
    unsafe {
        std::ptr::write_unaligned(out_data.cast::<CFStringRef>(), raw);
        *out_data_size = needed;
    }
    0
}

fn build_status_dict(driver: &Driver) -> CFRetained<CFDictionary> {
    let rt = &driver.rt;
    let session_id = rt.last_session_id.load(Ordering::Acquire);
    let closes = rt.gate.closes();
    let reopens = rt.gate.reopens();
    let version = u64::from(RING_VERSION);
    let poisoned = rt.is_poisoned();
    let client_count = u64::from(rt.io_client_count.load(Ordering::Acquire));
    let attached = rt.ring.is_attached();

    let k_session = CFString::from_str("session_id");
    let k_closes = CFString::from_str("closes");
    let k_reopens = CFString::from_str("reopens");
    let k_version = CFString::from_str("version");
    let k_poisoned = CFString::from_str("poisoned");
    let k_clients = CFString::from_str("client_count");
    let k_attached = CFString::from_str("attached");

    let v_session = CFNumber::new_i64(session_id.min(i64::MAX as u64) as i64);
    let v_closes = CFNumber::new_i64(closes.min(i64::MAX as u64) as i64);
    let v_reopens = CFNumber::new_i64(reopens.min(i64::MAX as u64) as i64);
    let v_version = CFNumber::new_i64(version as i64);
    let v_poisoned = CFBoolean::new(poisoned);
    let v_clients = CFNumber::new_i64(client_count as i64);
    let v_attached = CFBoolean::new(attached);

    let keys: [&CFString; 7] = [
        &k_session,
        &k_closes,
        &k_reopens,
        &k_version,
        &k_poisoned,
        &k_clients,
        &k_attached,
    ];
    let values: [&CFType; 7] = [
        v_session.as_ref(),
        v_closes.as_ref(),
        v_reopens.as_ref(),
        v_version.as_ref(),
        v_poisoned.as_ref(),
        v_clients.as_ref(),
        v_attached.as_ref(),
    ];

    let dict = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: `CFDictionary<CFString, CFType>` is toll-free equivalent to opaque `CFDictionary`.
    unsafe { CFRetained::cast_unchecked(dict) }
}

pub fn has_property(object_id: AudioObjectID, address: &AudioObjectPropertyAddress) -> bool {
    if !is_main_element(address.mElement) {
        return false;
    }
    let scope = address.mScope;
    match object_id {
        OBJ_PLUGIN => {
            if !is_global(scope) {
                return false;
            }
            matches!(
                address.mSelector,
                kAudioObjectPropertyBaseClass
                    | kAudioObjectPropertyClass
                    | kAudioObjectPropertyOwner
                    | kAudioObjectPropertyManufacturer
                    | kAudioObjectPropertyOwnedObjects
                    | kAudioPlugInPropertyDeviceList
                    | kAudioPlugInPropertyTranslateUIDToDevice
                    | kAudioPlugInPropertyResourceBundle
                    | kAudioObjectPropertyCustomPropertyInfoList
            )
        }
        OBJ_DEVICE => match address.mSelector {
            // Clients such as Zoom query device metadata on the Input scope and skip the
            // device if it answers `kAudioHardwareUnknownPropertyError`.
            kAudioObjectPropertyBaseClass
            | kAudioObjectPropertyClass
            | kAudioObjectPropertyOwner
            | kAudioObjectPropertyName
            | kAudioObjectPropertyManufacturer
            | kAudioDevicePropertyDeviceUID
            | kAudioDevicePropertyModelUID
            | kAudioDevicePropertyTransportType
            | kAudioDevicePropertyRelatedDevices
            | kAudioDevicePropertyClockDomain
            | kAudioDevicePropertyDeviceIsAlive
            | kAudioDevicePropertyDeviceIsRunning
            | kAudioDevicePropertyNominalSampleRate
            | kAudioDevicePropertyAvailableNominalSampleRates
            | kAudioDevicePropertyIsHidden
            | kAudioDevicePropertyZeroTimeStampPeriod
            | kAudioDevicePropertyClockAlgorithm
            | kAudioDevicePropertyClockIsStable
            | kAudioDevicePropertyLatency
            | kAudioDevicePropertySafetyOffset
            | kAudioDevicePropertyStreams
            | kAudioObjectPropertyOwnedObjects
            | kAudioObjectPropertyControlList => is_global_or_io(scope),

            kAudioObjectPropertyCustomPropertyInfoList => is_global(scope),

            PROP_RING_SELECTOR | PROP_STATUS_SELECTOR => {
                scope == kAudioObjectPropertyScopeGlobal
                    && address.mElement == kAudioObjectPropertyElementMain
            }

            kAudioDevicePropertyDeviceCanBeDefaultDevice
            | kAudioDevicePropertyDeviceCanBeDefaultSystemDevice
            | kAudioDevicePropertyStreamConfiguration => is_input(scope) || is_output(scope),

            _ => false,
        },
        OBJ_STREAM_INPUT => match address.mSelector {
            kAudioObjectPropertyBaseClass
            | kAudioObjectPropertyClass
            | kAudioObjectPropertyOwner
            | kAudioStreamPropertyIsActive
            | kAudioStreamPropertyDirection
            | kAudioStreamPropertyTerminalType
            | kAudioStreamPropertyStartingChannel
            | kAudioStreamPropertyLatency
            | kAudioStreamPropertyVirtualFormat
            | kAudioStreamPropertyPhysicalFormat
            | kAudioStreamPropertyAvailableVirtualFormats
            | kAudioStreamPropertyAvailablePhysicalFormats => is_global(scope) || is_input(scope),

            kAudioObjectPropertyCustomPropertyInfoList => is_global(scope),

            _ => false,
        },
        _ => false,
    }
}

pub fn is_property_settable(
    object_id: AudioObjectID,
    address: &AudioObjectPropertyAddress,
) -> Result<Boolean, OSStatus> {
    if !has_property(object_id, address) {
        return Err(kAudioHardwareUnknownPropertyError);
    }
    let settable = object_id == OBJ_DEVICE
        && address.mSelector == PROP_RING_SELECTOR
        && address.mScope == kAudioObjectPropertyScopeGlobal
        && address.mElement == kAudioObjectPropertyElementMain;
    Ok(Boolean::from(settable))
}

pub fn get_property_data_size(
    object_id: AudioObjectID,
    address: &AudioObjectPropertyAddress,
) -> Result<u32, OSStatus> {
    if !has_property(object_id, address) {
        return Err(kAudioHardwareUnknownPropertyError);
    }
    let scope = address.mScope;
    let size = match object_id {
        OBJ_PLUGIN => match address.mSelector {
            kAudioObjectPropertyBaseClass
            | kAudioObjectPropertyClass
            | kAudioObjectPropertyOwner
            | kAudioPlugInPropertyTranslateUIDToDevice => size_of::<u32>(),
            kAudioObjectPropertyOwnedObjects | kAudioPlugInPropertyDeviceList => {
                size_of::<AudioObjectID>()
            }
            kAudioObjectPropertyManufacturer | kAudioPlugInPropertyResourceBundle => {
                size_of::<CFStringRef>()
            }
            kAudioObjectPropertyCustomPropertyInfoList => 0,
            _ => return Err(kAudioHardwareUnknownPropertyError),
        },
        OBJ_DEVICE => match address.mSelector {
            kAudioObjectPropertyBaseClass
            | kAudioObjectPropertyClass
            | kAudioObjectPropertyOwner
            | kAudioDevicePropertyTransportType
            | kAudioDevicePropertyClockDomain
            | kAudioDevicePropertyDeviceIsAlive
            | kAudioDevicePropertyDeviceIsRunning
            | kAudioDevicePropertyDeviceCanBeDefaultDevice
            | kAudioDevicePropertyDeviceCanBeDefaultSystemDevice
            | kAudioDevicePropertyLatency
            | kAudioDevicePropertySafetyOffset
            | kAudioDevicePropertyIsHidden
            | kAudioDevicePropertyZeroTimeStampPeriod
            | kAudioDevicePropertyClockAlgorithm
            | kAudioDevicePropertyClockIsStable => size_of::<u32>(),

            kAudioDevicePropertyRelatedDevices => size_of::<AudioObjectID>(),

            kAudioObjectPropertyName
            | kAudioObjectPropertyManufacturer
            | kAudioDevicePropertyDeviceUID
            | kAudioDevicePropertyModelUID
            | PROP_RING_SELECTOR => size_of::<CFStringRef>(),

            PROP_STATUS_SELECTOR => size_of::<CFDictionaryRef>(),

            kAudioDevicePropertyNominalSampleRate => size_of::<f64>(),
            kAudioDevicePropertyAvailableNominalSampleRates => size_of::<AudioValueRange>(),

            kAudioDevicePropertyStreams | kAudioObjectPropertyOwnedObjects => {
                if is_output(scope) {
                    0
                } else {
                    size_of::<AudioObjectID>()
                }
            }

            kAudioObjectPropertyControlList => 0,

            kAudioDevicePropertyStreamConfiguration => {
                if is_output(scope) {
                    offset_of!(AudioBufferList, mBuffers)
                } else {
                    size_of::<AudioBufferList>()
                }
            }

            kAudioObjectPropertyCustomPropertyInfoList => {
                size_of::<[AudioServerPlugInCustomPropertyInfo; 2]>()
            }

            _ => return Err(kAudioHardwareUnknownPropertyError),
        },
        OBJ_STREAM_INPUT => match address.mSelector {
            kAudioObjectPropertyBaseClass
            | kAudioObjectPropertyClass
            | kAudioObjectPropertyOwner
            | kAudioStreamPropertyIsActive
            | kAudioStreamPropertyDirection
            | kAudioStreamPropertyTerminalType
            | kAudioStreamPropertyStartingChannel
            | kAudioStreamPropertyLatency => size_of::<u32>(),

            kAudioStreamPropertyVirtualFormat | kAudioStreamPropertyPhysicalFormat => {
                size_of::<AudioStreamBasicDescription>()
            }

            kAudioStreamPropertyAvailableVirtualFormats
            | kAudioStreamPropertyAvailablePhysicalFormats => {
                size_of::<AudioStreamRangedDescription>()
            }

            kAudioObjectPropertyCustomPropertyInfoList => 0,

            _ => return Err(kAudioHardwareUnknownPropertyError),
        },
        _ => return Err(kAudioHardwareBadObjectError),
    };
    Ok(size as u32)
}

#[allow(clippy::too_many_arguments)]
pub unsafe fn get_property_data(
    driver: &Driver,
    object_id: AudioObjectID,
    address: &AudioObjectPropertyAddress,
    qualifier_data_size: u32,
    qualifier_data: *const c_void,
    in_data_size: u32,
    out_data_size: *mut u32,
    out_data: *mut c_void,
) -> OSStatus {
    if !has_property(object_id, address) {
        return kAudioHardwareUnknownPropertyError;
    }
    let scope = address.mScope;
    unsafe {
        match object_id {
            OBJ_PLUGIN => match address.mSelector {
                kAudioObjectPropertyBaseClass => {
                    write_value(kAudioObjectClassID, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyClass => {
                    write_value(kAudioPlugInClassID, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyOwner => {
                    write_value(kAudioObjectUnknown, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyManufacturer => {
                    write_cf_string(MANUFACTURER, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyOwnedObjects | kAudioPlugInPropertyDeviceList => {
                    write_slice(&[OBJ_DEVICE], in_data_size, out_data_size, out_data)
                }
                kAudioPlugInPropertyTranslateUIDToDevice => {
                    let result = if qualifier_data.is_null() && qualifier_data_size == 0 {
                        kAudioObjectUnknown
                    } else if qualifier_data_size == size_of::<CFStringRef>() as u32
                        && !qualifier_data.is_null()
                    {
                        let cf_ptr = std::ptr::read_unaligned(qualifier_data.cast::<CFStringRef>());
                        if !cf_ptr.is_null() && (*cf_ptr).to_string() == OMNIMIC_UID {
                            OBJ_DEVICE
                        } else {
                            kAudioObjectUnknown
                        }
                    } else {
                        return kAudioHardwareBadPropertySizeError;
                    };
                    write_value(result, in_data_size, out_data_size, out_data)
                }
                kAudioPlugInPropertyResourceBundle => {
                    write_cf_string("", in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyCustomPropertyInfoList => {
                    write_slice::<AudioServerPlugInCustomPropertyInfo>(
                        &[],
                        in_data_size,
                        out_data_size,
                        out_data,
                    )
                }
                _ => kAudioHardwareUnknownPropertyError,
            },
            OBJ_DEVICE => match address.mSelector {
                kAudioObjectPropertyBaseClass => {
                    write_value(kAudioObjectClassID, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyClass => {
                    write_value(kAudioDeviceClassID, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyOwner => {
                    write_value(OBJ_PLUGIN, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyName => {
                    write_cf_string(OMNIMIC_NAME, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyManufacturer => {
                    write_cf_string(MANUFACTURER, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyDeviceUID => {
                    write_cf_string(OMNIMIC_UID, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyModelUID => {
                    write_cf_string(MODEL_UID, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyTransportType => write_value(
                    kAudioDeviceTransportTypeVirtual,
                    in_data_size,
                    out_data_size,
                    out_data,
                ),
                kAudioDevicePropertyRelatedDevices => {
                    write_slice(&[OBJ_DEVICE], in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyClockDomain => {
                    write_value(0u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyDeviceIsAlive => {
                    write_value(1u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyDeviceIsRunning => {
                    let running = u32::from(driver.rt.io_client_count.load(Ordering::Acquire) > 0);
                    write_value(running, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyDeviceCanBeDefaultDevice => {
                    let can = u32::from(is_input(scope));
                    write_value(can, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyDeviceCanBeDefaultSystemDevice => {
                    write_value(0u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyLatency => {
                    let latency = if is_output(scope) {
                        0u32
                    } else {
                        TARGET_DELAY as u32
                    };
                    write_value(latency, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertySafetyOffset => {
                    write_value(0u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyStreams | kAudioObjectPropertyOwnedObjects => {
                    if is_output(scope) {
                        write_slice::<AudioObjectID>(&[], in_data_size, out_data_size, out_data)
                    } else {
                        write_slice(&[OBJ_STREAM_INPUT], in_data_size, out_data_size, out_data)
                    }
                }
                kAudioObjectPropertyControlList => {
                    write_slice::<AudioObjectID>(&[], in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyNominalSampleRate => {
                    write_value(f64::from(RATE), in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyAvailableNominalSampleRates => {
                    let range = AudioValueRange {
                        mMinimum: f64::from(RATE),
                        mMaximum: f64::from(RATE),
                    };
                    write_slice(&[range], in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyIsHidden => {
                    write_value(0u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyZeroTimeStampPeriod => {
                    write_value(PERIOD as u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyClockAlgorithm => write_value(
                    kAudioDeviceClockAlgorithmRaw,
                    in_data_size,
                    out_data_size,
                    out_data,
                ),
                kAudioDevicePropertyClockIsStable => {
                    write_value(1u32, in_data_size, out_data_size, out_data)
                }
                kAudioDevicePropertyStreamConfiguration => {
                    if is_output(scope) {
                        let header_size = offset_of!(AudioBufferList, mBuffers) as u32;
                        if in_data_size < header_size {
                            return kAudioHardwareBadPropertySizeError;
                        }
                        if out_data.is_null() || out_data_size.is_null() {
                            return kAudioHardwareIllegalOperationError;
                        }
                        std::ptr::write_bytes(out_data.cast::<u8>(), 0, header_size as usize);
                        *out_data_size = header_size;
                        0
                    } else {
                        let abl = AudioBufferList {
                            mNumberBuffers: 1,
                            mBuffers: [AudioBuffer {
                                mNumberChannels: 1,
                                mDataByteSize: 0,
                                mData: null_mut(),
                            }],
                        };
                        write_value(abl, in_data_size, out_data_size, out_data)
                    }
                }
                kAudioObjectPropertyCustomPropertyInfoList => write_slice(
                    &DEVICE_CUSTOM_PROPERTIES,
                    in_data_size,
                    out_data_size,
                    out_data,
                ),
                PROP_RING_SELECTOR => {
                    // Never leak the shm name on get.
                    write_cf_string("", in_data_size, out_data_size, out_data)
                }
                PROP_STATUS_SELECTOR => {
                    let needed = size_of::<CFDictionaryRef>() as u32;
                    if in_data_size < needed {
                        return kAudioHardwareBadPropertySizeError;
                    }
                    if out_data.is_null() || out_data_size.is_null() {
                        return kAudioHardwareIllegalOperationError;
                    }
                    let dict = build_status_dict(driver);
                    let raw: CFDictionaryRef = CFRetained::into_raw(dict).as_ptr();
                    std::ptr::write_unaligned(out_data.cast::<CFDictionaryRef>(), raw);
                    *out_data_size = needed;
                    0
                }
                _ => kAudioHardwareUnknownPropertyError,
            },
            OBJ_STREAM_INPUT => match address.mSelector {
                kAudioObjectPropertyBaseClass => {
                    write_value(kAudioObjectClassID, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyClass => {
                    write_value(kAudioStreamClassID, in_data_size, out_data_size, out_data)
                }
                kAudioObjectPropertyOwner => {
                    write_value(OBJ_DEVICE, in_data_size, out_data_size, out_data)
                }
                kAudioStreamPropertyIsActive => {
                    write_value(1u32, in_data_size, out_data_size, out_data)
                }
                kAudioStreamPropertyDirection => {
                    // 1 = input, 0 = output.
                    write_value(1u32, in_data_size, out_data_size, out_data)
                }
                kAudioStreamPropertyTerminalType => write_value(
                    kAudioStreamTerminalTypeMicrophone,
                    in_data_size,
                    out_data_size,
                    out_data,
                ),
                kAudioStreamPropertyStartingChannel => {
                    write_value(1u32, in_data_size, out_data_size, out_data)
                }
                kAudioStreamPropertyLatency => {
                    write_value(0u32, in_data_size, out_data_size, out_data)
                }
                kAudioStreamPropertyVirtualFormat | kAudioStreamPropertyPhysicalFormat => {
                    write_value(input_asbd(), in_data_size, out_data_size, out_data)
                }
                kAudioStreamPropertyAvailableVirtualFormats
                | kAudioStreamPropertyAvailablePhysicalFormats => write_slice(
                    &[input_ranged_format()],
                    in_data_size,
                    out_data_size,
                    out_data,
                ),
                kAudioObjectPropertyCustomPropertyInfoList => {
                    write_slice::<AudioServerPlugInCustomPropertyInfo>(
                        &[],
                        in_data_size,
                        out_data_size,
                        out_data,
                    )
                }
                _ => kAudioHardwareUnknownPropertyError,
            },
            _ => kAudioHardwareBadObjectError,
        }
    }
}

pub unsafe fn set_property_data(
    driver: &Driver,
    object_id: AudioObjectID,
    address: &AudioObjectPropertyAddress,
    in_data_size: u32,
    in_data: *const c_void,
) -> OSStatus {
    match is_property_settable(object_id, address) {
        Ok(0) => return kAudioHardwareUnsupportedOperationError,
        Err(status) => return status,
        Ok(_) => {}
    }

    if in_data_size != size_of::<CFStringRef>() as u32 {
        return kAudioHardwareBadPropertySizeError;
    }
    if in_data.is_null() {
        return kAudioHardwareIllegalOperationError;
    }

    // SAFETY: caller provided a valid pointer to a `CFStringRef`.
    let cf_ptr = unsafe { std::ptr::read_unaligned(in_data.cast::<CFStringRef>()) };
    if cf_ptr.is_null() {
        return kAudioHardwareIllegalOperationError;
    }
    // SAFETY: `cf_ptr` is a valid non-null `CFString` for the duration of this call.
    let name = unsafe { (*cf_ptr).to_string() };

    attach_ring_by_name(driver, &name)
}

fn is_current_ring_fresh(driver: &Driver) -> bool {
    let io_guard = driver.rt.ring.enter();
    if let Some(current) = io_guard.ring() {
        let now_ns = driver.rt.now_continuous_ns();
        current.is_fresh(now_ns)
    } else {
        false
    }
}

/// Off-IO-thread ring attachment with anti-hijack freshness check, UID validation,
/// `O_RDONLY` mapping, gate close, and IO-epoch retirement of the previous ring.
pub fn attach_ring_by_name(driver: &Driver, name: &str) -> OSStatus {
    let _guard = match driver.swap_mutex.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    // Anti-hijack: fast-reject replacing a currently-attached ring whose heartbeat is still fresh.
    if is_current_ring_fresh(driver) {
        return kAudioHardwareIllegalOperationError;
    }

    let override_uid = driver.producer_uid_override();
    let Some(expected_uid) = read_producer_uid(override_uid) else {
        return kAudioHardwareIllegalOperationError;
    };

    let reader = match RingReader::open_readonly(name, expected_uid) {
        Ok(r) => r,
        Err(_) => return kAudioHardwareIllegalOperationError,
    };

    // Re-validate immediately before committing: the producer can refresh its shared
    // heartbeat while we resolve the UID and map the candidate ring.
    if is_current_ring_fresh(driver) {
        return kAudioHardwareIllegalOperationError;
    }

    driver.rt.gate.close();
    driver
        .rt
        .last_session_id
        .store(reader.session_id(), Ordering::Release);
    let old = driver.rt.ring.swap_and_retire(Some(Box::new(reader)));
    drop(old);
    0
}
