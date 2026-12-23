//! CoreAudio `AudioServerPlugIn` C ABI structures and constants.
//!
//! Cross-checked against macOS SDK `CoreAudio.framework/Headers/AudioServerPlugIn.h`
//! and `CoreFoundation.framework/Headers/CFPlugInCOM.h`.
#![allow(non_snake_case, non_upper_case_globals)]

use objc2_core_audio::{AudioObjectID, AudioObjectPropertyAddress};
use objc2_core_audio_types::AudioTimeStamp;
use objc2_core_foundation::{CFAllocator, CFDictionary, CFString, CFUUID, CFUUIDBytes};
use std::{ffi::c_void, mem::size_of};

pub type CFAllocatorRef = *const CFAllocator;
pub type CFUUIDRef = *const CFUUID;
pub type CFStringRef = *const CFString;
pub type CFDictionaryRef = *const CFDictionary;
pub type HRESULT = i32;
pub type ULONG = u32;
pub type OSStatus = i32;
pub type Boolean = u8;

pub type AudioServerPlugInDriverRef = *mut *const AudioServerPlugInDriverInterface;
pub type AudioServerPlugInHostRef = *const c_void;

pub const S_OK: HRESULT = 0;
pub const E_NOINTERFACE: HRESULT = 0x8000_0004_u32 as i32;

/// `IUnknownUUID` (`00000000-0000-0000-C000-000000000046`).
pub const IUNKNOWN_UUID: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// `kAudioServerPlugInTypeUUID` (`443ABAB8-E7B3-491A-B985-BEB9187030DB`).
pub const AUDIO_SERVER_PLUGIN_TYPE_UUID: [u8; 16] = [
    0x44, 0x3A, 0xBA, 0xB8, 0xE7, 0xB3, 0x49, 0x1A, 0xB9, 0x85, 0xBE, 0xB9, 0x18, 0x70, 0x30, 0xDB,
];

/// `kAudioServerPlugInDriverInterfaceUUID` (`EEA5773D-CC43-49F1-8E00-8F96E7D23B17`).
pub const AUDIO_SERVER_PLUGIN_DRIVER_INTERFACE_UUID: [u8; 16] = [
    0xEE, 0xA5, 0x77, 0x3D, 0xCC, 0x43, 0x49, 0xF1, 0x8E, 0x00, 0x8F, 0x96, 0xE7, 0xD2, 0x3B, 0x17,
];

pub const fn uuid_bytes_array(b: CFUUIDBytes) -> [u8; 16] {
    [
        b.byte0, b.byte1, b.byte2, b.byte3, b.byte4, b.byte5, b.byte6, b.byte7, b.byte8, b.byte9,
        b.byte10, b.byte11, b.byte12, b.byte13, b.byte14, b.byte15,
    ]
}

pub const fn array_to_uuid_bytes(a: [u8; 16]) -> CFUUIDBytes {
    CFUUIDBytes {
        byte0: a[0],
        byte1: a[1],
        byte2: a[2],
        byte3: a[3],
        byte4: a[4],
        byte5: a[5],
        byte6: a[6],
        byte7: a[7],
        byte8: a[8],
        byte9: a[9],
        byte10: a[10],
        byte11: a[11],
        byte12: a[12],
        byte13: a[13],
        byte14: a[14],
        byte15: a[15],
    }
}

pub const kAudioObjectPlugInObject: AudioObjectID = 1;

pub const kAudioServerPlugInCustomPropertyDataTypeNone: u32 = 0;
pub const kAudioServerPlugInCustomPropertyDataTypeCFString: u32 = u32::from_be_bytes(*b"cfst");
pub const kAudioServerPlugInCustomPropertyDataTypeCFPropertyList: u32 =
    u32::from_be_bytes(*b"plst");

pub const kAudioServerPlugInIOOperationThread: u32 = u32::from_be_bytes(*b"thrd");
pub const kAudioServerPlugInIOOperationCycle: u32 = u32::from_be_bytes(*b"cycl");
pub const kAudioServerPlugInIOOperationReadInput: u32 = u32::from_be_bytes(*b"read");
pub const kAudioServerPlugInIOOperationConvertInput: u32 = u32::from_be_bytes(*b"cinp");
pub const kAudioServerPlugInIOOperationProcessInput: u32 = u32::from_be_bytes(*b"pinp");
pub const kAudioServerPlugInIOOperationProcessOutput: u32 = u32::from_be_bytes(*b"pout");
pub const kAudioServerPlugInIOOperationMixOutput: u32 = u32::from_be_bytes(*b"mixo");
pub const kAudioServerPlugInIOOperationProcessMix: u32 = u32::from_be_bytes(*b"pmix");
pub const kAudioServerPlugInIOOperationConvertMix: u32 = u32::from_be_bytes(*b"cmix");
pub const kAudioServerPlugInIOOperationWriteMix: u32 = u32::from_be_bytes(*b"rite");

pub const kAudioObjectPropertyCustomPropertyInfoList: u32 = u32::from_be_bytes(*b"cust");
pub const kAudioPlugInPropertyResourceBundle: u32 = u32::from_be_bytes(*b"rsrc");
pub const kAudioDevicePropertyZeroTimeStampPeriod: u32 = u32::from_be_bytes(*b"ring");
pub const kAudioDevicePropertyClockAlgorithm: u32 = u32::from_be_bytes(*b"clok");
pub const kAudioDevicePropertyClockIsStable: u32 = u32::from_be_bytes(*b"cstb");
pub const kAudioDeviceClockAlgorithmRaw: u32 = u32::from_be_bytes(*b"raww");
pub const kAudioStreamTerminalTypeMicrophone: u32 = u32::from_be_bytes(*b"micr");

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioServerPlugInCustomPropertyInfo {
    pub mSelector: u32,
    pub mPropertyDataType: u32,
    pub mQualifierDataType: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AudioServerPlugInClientInfo {
    pub mClientID: u32,
    pub mProcessID: libc::pid_t,
    pub mIsNativeEndian: Boolean,
    pub mBundleID: CFStringRef,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AudioServerPlugInIOCycleInfo {
    pub mIOCycleCounter: u64,
    pub mNominalIOBufferFrameSize: u32,
    pub mCurrentTime: AudioTimeStamp,
    pub mInputTime: AudioTimeStamp,
    pub mOutputTime: AudioTimeStamp,
    pub mMainHostTicksPerFrame: f64,
    pub mDeviceHostTicksPerFrame: f64,
}

/// 23-pointer vtable matching `struct AudioServerPlugInDriverInterface` in `AudioServerPlugIn.h`.
#[repr(C)]
pub struct AudioServerPlugInDriverInterface {
    pub _reserved: *mut c_void,
    pub QueryInterface: unsafe extern "C" fn(
        inDriver: *mut c_void,
        inUUID: CFUUIDBytes,
        outInterface: *mut *mut c_void,
    ) -> HRESULT,
    pub AddRef: unsafe extern "C" fn(inDriver: *mut c_void) -> ULONG,
    pub Release: unsafe extern "C" fn(inDriver: *mut c_void) -> ULONG,
    pub Initialize: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inHost: AudioServerPlugInHostRef,
    ) -> OSStatus,
    pub CreateDevice: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDescription: CFDictionaryRef,
        inClientInfo: *const AudioServerPlugInClientInfo,
        outDeviceObjectID: *mut AudioObjectID,
    ) -> OSStatus,
    pub DestroyDevice: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
    ) -> OSStatus,
    pub AddDeviceClient: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientInfo: *const AudioServerPlugInClientInfo,
    ) -> OSStatus,
    pub RemoveDeviceClient: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientInfo: *const AudioServerPlugInClientInfo,
    ) -> OSStatus,
    pub PerformDeviceConfigurationChange: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inChangeAction: u64,
        inChangeInfo: *mut c_void,
    ) -> OSStatus,
    pub AbortDeviceConfigurationChange: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inChangeAction: u64,
        inChangeInfo: *mut c_void,
    ) -> OSStatus,
    pub HasProperty: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inObjectID: AudioObjectID,
        inClientProcessID: libc::pid_t,
        inAddress: *const AudioObjectPropertyAddress,
    ) -> Boolean,
    pub IsPropertySettable: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inObjectID: AudioObjectID,
        inClientProcessID: libc::pid_t,
        inAddress: *const AudioObjectPropertyAddress,
        outIsSettable: *mut Boolean,
    ) -> OSStatus,
    pub GetPropertyDataSize: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inObjectID: AudioObjectID,
        inClientProcessID: libc::pid_t,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const c_void,
        outDataSize: *mut u32,
    ) -> OSStatus,
    pub GetPropertyData: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inObjectID: AudioObjectID,
        inClientProcessID: libc::pid_t,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const c_void,
        inDataSize: u32,
        outDataSize: *mut u32,
        outData: *mut c_void,
    ) -> OSStatus,
    pub SetPropertyData: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inObjectID: AudioObjectID,
        inClientProcessID: libc::pid_t,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const c_void,
        inDataSize: u32,
        inData: *const c_void,
    ) -> OSStatus,
    pub StartIO: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientID: u32,
    ) -> OSStatus,
    pub StopIO: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientID: u32,
    ) -> OSStatus,
    pub GetZeroTimeStamp: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientID: u32,
        outSampleTime: *mut f64,
        outHostTime: *mut u64,
        outSeed: *mut u64,
    ) -> OSStatus,
    pub WillDoIOOperation: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientID: u32,
        inOperationID: u32,
        outWillDo: *mut Boolean,
        outWillDoInPlace: *mut Boolean,
    ) -> OSStatus,
    pub BeginIOOperation: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientID: u32,
        inOperationID: u32,
        inIOBufferFrameSize: u32,
        inIOCycleInfo: *const AudioServerPlugInIOCycleInfo,
    ) -> OSStatus,
    pub DoIOOperation: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inStreamObjectID: AudioObjectID,
        inClientID: u32,
        inOperationID: u32,
        inIOBufferFrameSize: u32,
        inIOCycleInfo: *const AudioServerPlugInIOCycleInfo,
        ioMainBuffer: *mut c_void,
        ioSecondaryBuffer: *mut c_void,
    ) -> OSStatus,
    pub EndIOOperation: unsafe extern "C" fn(
        inDriver: AudioServerPlugInDriverRef,
        inDeviceObjectID: AudioObjectID,
        inClientID: u32,
        inOperationID: u32,
        inIOBufferFrameSize: u32,
        inIOCycleInfo: *const AudioServerPlugInIOCycleInfo,
    ) -> OSStatus,
}

// SAFETY: the vtable contains only static function pointers and a null `_reserved` pointer.
unsafe impl Sync for AudioServerPlugInDriverInterface {}

const _: () = {
    assert!(
        size_of::<AudioServerPlugInDriverInterface>() == 23 * size_of::<*const c_void>(),
        "AudioServerPlugInDriverInterface must have exactly 23 pointers"
    );
};
