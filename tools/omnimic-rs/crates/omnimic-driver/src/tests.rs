use crate::{
    Driver, OmniMic_Create, create_with_clock_for_test,
    ffi::{
        AUDIO_SERVER_PLUGIN_DRIVER_INTERFACE_UUID, AUDIO_SERVER_PLUGIN_TYPE_UUID,
        AudioServerPlugInClientInfo, AudioServerPlugInCustomPropertyInfo,
        AudioServerPlugInDriverRef, AudioServerPlugInIOCycleInfo, Boolean, CFDictionaryRef,
        CFStringRef, E_NOINTERFACE, IUNKNOWN_UUID, S_OK, array_to_uuid_bytes,
        kAudioDeviceClockAlgorithmRaw, kAudioDevicePropertyClockAlgorithm,
        kAudioDevicePropertyClockIsStable, kAudioDevicePropertyZeroTimeStampPeriod,
        kAudioObjectPropertyCustomPropertyInfoList, kAudioPlugInPropertyResourceBundle,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        kAudioServerPlugInCustomPropertyDataTypeCFString,
        kAudioServerPlugInCustomPropertyDataTypeNone, kAudioServerPlugInIOOperationConvertInput,
        kAudioServerPlugInIOOperationMixOutput, kAudioServerPlugInIOOperationProcessInput,
        kAudioServerPlugInIOOperationReadInput, kAudioServerPlugInIOOperationWriteMix,
        kAudioStreamTerminalTypeMicrophone,
    },
    guard_status,
    io::{DriverClock, PERIOD, Timebase},
    properties::{OBJ_DEVICE, OBJ_PLUGIN, OBJ_STREAM_INPUT, input_asbd},
    set_poisoned_for_test,
};
use objc2_core_audio::*;
use objc2_core_audio_types::{
    AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, AudioValueRange,
};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFUUID, ConcreteType,
};
use omnimic_ring::{
    EXPIRY_US, OMNIMIC_NAME, OMNIMIC_UID, PROP_RING_SELECTOR, PROP_STATUS_SELECTOR, RATE,
    RING_VERSION, RingWriter, TARGET_DELAY,
};
use std::{
    ffi::c_void,
    mem::{MaybeUninit, offset_of, size_of},
    ptr::{NonNull, null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

struct FakeClock {
    numer: u32,
    denom: u32,
    abs_ticks: AtomicU64,
    cont_ticks: AtomicU64,
}

impl FakeClock {
    fn new(numer: u32, denom: u32, start_ticks: u64) -> Arc<Self> {
        Arc::new(Self {
            numer,
            denom,
            abs_ticks: AtomicU64::new(start_ticks),
            cont_ticks: AtomicU64::new(start_ticks),
        })
    }

    fn advance(&self, ticks: u64) {
        self.abs_ticks.fetch_add(ticks, Ordering::AcqRel);
        self.cont_ticks.fetch_add(ticks, Ordering::AcqRel);
    }

    fn sleep_ticks(&self, ticks: u64) {
        self.cont_ticks.fetch_add(ticks, Ordering::AcqRel);
    }

    fn now_continuous_ns(&self) -> u64 {
        Timebase::new(self.numer, self.denom).ticks_to_ns(self.cont_ticks.load(Ordering::Acquire))
    }
}

struct SharedFakeClock(Arc<FakeClock>);

impl DriverClock for SharedFakeClock {
    fn timebase(&self) -> (u32, u32) {
        (self.0.numer, self.0.denom)
    }

    fn absolute_ticks(&self) -> u64 {
        self.0.abs_ticks.load(Ordering::Acquire)
    }

    fn continuous_ticks(&self) -> u64 {
        self.0.cont_ticks.load(Ordering::Acquire)
    }
}

struct DriverGuard(AudioServerPlugInDriverRef);

impl DriverGuard {
    fn new_via_factory() -> Self {
        let uuid =
            CFUUID::from_uuid_bytes(None, array_to_uuid_bytes(AUDIO_SERVER_PLUGIN_TYPE_UUID))
                .expect("valid UUID");
        let raw = unsafe { OmniMic_Create(null(), &raw const *uuid) };
        assert!(!raw.is_null(), "OmniMic_Create returned null");
        Self(raw.cast())
    }

    fn new_with_clock(clock: Arc<FakeClock>) -> Self {
        Self(create_with_clock_for_test(Box::new(SharedFakeClock(clock))))
    }

    fn vtable(&self) -> &'static crate::ffi::AudioServerPlugInDriverInterface {
        unsafe { &**self.0 }
    }
}

impl Drop for DriverGuard {
    fn drop(&mut self) {
        unsafe {
            (self.vtable().Release)(self.0.cast());
        }
    }
}

fn addr(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn cycle_info(input_sample: i64, current_sample: i64) -> AudioServerPlugInIOCycleInfo {
    let mut ts_in: AudioTimeStamp = unsafe { MaybeUninit::zeroed().assume_init() };
    ts_in.mSampleTime = input_sample as f64;
    let mut ts_cur: AudioTimeStamp = unsafe { MaybeUninit::zeroed().assume_init() };
    ts_cur.mSampleTime = current_sample as f64;
    let ts_out: AudioTimeStamp = unsafe { MaybeUninit::zeroed().assume_init() };
    AudioServerPlugInIOCycleInfo {
        mIOCycleCounter: 1,
        mNominalIOBufferFrameSize: 480,
        mCurrentTime: ts_cur,
        mInputTime: ts_in,
        mOutputTime: ts_out,
        mMainHostTicksPerFrame: 500.0,
        mDeviceHostTicksPerFrame: 500.0,
    }
}

fn get_cf_string(
    driver: &DriverGuard,
    obj: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> String {
    let mut out_ptr: CFStringRef = null();
    let mut size = size_of::<CFStringRef>() as u32;
    let status = unsafe {
        (driver.vtable().GetPropertyData)(
            driver.0,
            obj,
            0,
            &raw const address,
            0,
            null(),
            size,
            &raw mut size,
            (&raw mut out_ptr).cast(),
        )
    };
    assert_eq!(status, 0);
    assert_eq!(size, size_of::<CFStringRef>() as u32);
    let nn = NonNull::new(out_ptr.cast_mut()).expect("non-null CFString");
    let retained = unsafe { CFRetained::from_raw(nn) };
    retained.to_string()
}

fn set_omrg(driver: &DriverGuard, name: &str) -> i32 {
    let s = CFString::from_str(name);
    let ptr: CFStringRef = &raw const *s;
    let address = addr(PROP_RING_SELECTOR, kAudioObjectPropertyScopeGlobal);
    unsafe {
        (driver.vtable().SetPropertyData)(
            driver.0,
            OBJ_DEVICE,
            0,
            &raw const address,
            0,
            null(),
            size_of::<CFStringRef>() as u32,
            (&raw const ptr).cast(),
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct StatusDict {
    session_id: u64,
    closes: u64,
    reopens: u64,
    version: u32,
    poisoned: bool,
    client_count: u32,
    attached: bool,
}

fn get_omst(driver: &DriverGuard) -> StatusDict {
    let mut out_ptr: CFDictionaryRef = null();
    let mut size = size_of::<CFDictionaryRef>() as u32;
    let address = addr(PROP_STATUS_SELECTOR, kAudioObjectPropertyScopeGlobal);
    let status = unsafe {
        (driver.vtable().GetPropertyData)(
            driver.0,
            OBJ_DEVICE,
            0,
            &raw const address,
            0,
            null(),
            size,
            &raw mut size,
            (&raw mut out_ptr).cast(),
        )
    };
    assert_eq!(status, 0);
    let nn = NonNull::new(out_ptr.cast_mut()).expect("non-null CFDictionary");
    let dict: CFRetained<CFDictionary> = unsafe { CFRetained::from_raw(nn) };
    let typed = unsafe { dict.cast_unchecked::<CFType, CFType>() };

    fn entry<T: ConcreteType>(dict: &CFDictionary<CFType, CFType>, key: &str) -> CFRetained<T> {
        dict.get(&CFString::from_str(key))
            .expect("missing status key")
            .downcast::<T>()
            .expect("wrong status value type")
    }

    let num = |k: &str| entry::<CFNumber>(typed, k).as_i64().expect("i64") as u64;
    let flag = |k: &str| entry::<CFBoolean>(typed, k).as_bool();
    StatusDict {
        session_id: num("session_id"),
        closes: num("closes"),
        reopens: num("reopens"),
        version: num("version") as u32,
        poisoned: flag("poisoned"),
        client_count: num("client_count") as u32,
        attached: flag("attached"),
    }
}

#[test]
fn factory_and_com_iunknown_vtable() {
    // Null and wrong UUID return null.
    assert!(unsafe { OmniMic_Create(null(), null()) }.is_null());
    let wrong_uuid = CFUUID::from_uuid_bytes(None, array_to_uuid_bytes(IUNKNOWN_UUID)).unwrap();
    assert!(unsafe { OmniMic_Create(null(), &raw const *wrong_uuid) }.is_null());

    // Valid kAudioServerPlugInTypeUUID returns pointer-to-pointer AudioServerPlugInDriverRef.
    let driver = DriverGuard::new_via_factory();
    let vt = driver.vtable();

    assert_eq!(unsafe { (vt.Initialize)(driver.0, null()) }, 0);

    // QueryInterface accepts IUnknown and kAudioServerPlugInDriverInterfaceUUID.
    let mut iface: *mut c_void = null_mut();
    assert_eq!(
        unsafe {
            (vt.QueryInterface)(
                driver.0.cast(),
                array_to_uuid_bytes(IUNKNOWN_UUID),
                &raw mut iface,
            )
        },
        S_OK
    );
    assert_eq!(iface, driver.0.cast());
    assert_eq!(unsafe { (vt.Release)(driver.0.cast()) }, 1);

    iface = null_mut();
    assert_eq!(
        unsafe {
            (vt.QueryInterface)(
                driver.0.cast(),
                array_to_uuid_bytes(AUDIO_SERVER_PLUGIN_DRIVER_INTERFACE_UUID),
                &raw mut iface,
            )
        },
        S_OK
    );
    assert_eq!(iface, driver.0.cast());
    assert_eq!(unsafe { (vt.AddRef)(driver.0.cast()) }, 3);
    assert_eq!(unsafe { (vt.Release)(driver.0.cast()) }, 2);
    assert_eq!(unsafe { (vt.Release)(driver.0.cast()) }, 1);

    // Unknown interface rejected.
    iface = driver.0.cast();
    assert_eq!(
        unsafe {
            (vt.QueryInterface)(
                driver.0.cast(),
                array_to_uuid_bytes(AUDIO_SERVER_PLUGIN_TYPE_UUID),
                &raw mut iface,
            )
        },
        E_NOINTERFACE
    );
    assert!(iface.is_null());
}

#[test]
fn exhaustive_property_consistency_and_input_only_spec() {
    let driver = DriverGuard::new_via_factory();
    let vt = driver.vtable();

    let objects = [OBJ_PLUGIN, OBJ_DEVICE, OBJ_STREAM_INPUT, 999];
    let scopes = [
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyScopeOutput,
    ];
    let selectors = [
        kAudioObjectPropertyBaseClass,
        kAudioObjectPropertyClass,
        kAudioObjectPropertyOwner,
        kAudioObjectPropertyName,
        kAudioObjectPropertyManufacturer,
        kAudioObjectPropertyOwnedObjects,
        kAudioObjectPropertyControlList,
        kAudioObjectPropertyCustomPropertyInfoList,
        kAudioPlugInPropertyDeviceList,
        kAudioPlugInPropertyTranslateUIDToDevice,
        kAudioPlugInPropertyResourceBundle,
        kAudioDevicePropertyDeviceUID,
        kAudioDevicePropertyModelUID,
        kAudioDevicePropertyTransportType,
        kAudioDevicePropertyRelatedDevices,
        kAudioDevicePropertyClockDomain,
        kAudioDevicePropertyDeviceIsAlive,
        kAudioDevicePropertyDeviceIsRunning,
        kAudioDevicePropertyDeviceCanBeDefaultDevice,
        kAudioDevicePropertyDeviceCanBeDefaultSystemDevice,
        kAudioDevicePropertyLatency,
        kAudioDevicePropertySafetyOffset,
        kAudioDevicePropertyStreams,
        kAudioDevicePropertyNominalSampleRate,
        kAudioDevicePropertyAvailableNominalSampleRates,
        kAudioDevicePropertyIsHidden,
        kAudioDevicePropertyZeroTimeStampPeriod,
        kAudioDevicePropertyClockAlgorithm,
        kAudioDevicePropertyClockIsStable,
        kAudioDevicePropertyStreamConfiguration,
        kAudioStreamPropertyIsActive,
        kAudioStreamPropertyDirection,
        kAudioStreamPropertyTerminalType,
        kAudioStreamPropertyStartingChannel,
        kAudioStreamPropertyLatency,
        kAudioStreamPropertyVirtualFormat,
        kAudioStreamPropertyPhysicalFormat,
        kAudioStreamPropertyAvailableVirtualFormats,
        kAudioStreamPropertyAvailablePhysicalFormats,
        PROP_RING_SELECTOR,
        PROP_STATUS_SELECTOR,
        u32::from_be_bytes(*b"xxxx"),
    ];

    for obj in objects {
        for scope in scopes {
            for sel in selectors {
                let address = addr(sel, scope);
                let has = unsafe { (vt.HasProperty)(driver.0, obj, 0, &raw const address) } != 0;

                let mut size: u32 = 0xDEAD_BEEF;
                let size_status = unsafe {
                    (vt.GetPropertyDataSize)(
                        driver.0,
                        obj,
                        0,
                        &raw const address,
                        0,
                        null(),
                        &raw mut size,
                    )
                };

                let mut settable: Boolean = 255;
                let settable_status = unsafe {
                    (vt.IsPropertySettable)(driver.0, obj, 0, &raw const address, &raw mut settable)
                };

                if has {
                    assert_eq!(
                        size_status, 0,
                        "HasProperty=true but GetPropertyDataSize failed for obj={obj} scope={scope:#x} sel={sel:#x}"
                    );
                    assert_eq!(settable_status, 0);
                    let expected_settable = obj == OBJ_DEVICE
                        && sel == PROP_RING_SELECTOR
                        && scope == kAudioObjectPropertyScopeGlobal;
                    assert_eq!(settable != 0, expected_settable);

                    let mut buf = vec![0u8; (size as usize).max(16)];
                    let mut out_size = 0u32;
                    let data_status = unsafe {
                        (vt.GetPropertyData)(
                            driver.0,
                            obj,
                            0,
                            &raw const address,
                            0,
                            null(),
                            size,
                            &raw mut out_size,
                            buf.as_mut_ptr().cast(),
                        )
                    };
                    assert_eq!(
                        data_status, 0,
                        "HasProperty=true but GetPropertyData failed for obj={obj} scope={scope:#x} sel={sel:#x}"
                    );
                    assert_eq!(out_size, size);

                    // Release retained CF objects returned by GetPropertyData to avoid leaks.
                    if matches!(
                        sel,
                        kAudioObjectPropertyName
                            | kAudioObjectPropertyManufacturer
                            | kAudioPlugInPropertyResourceBundle
                            | kAudioDevicePropertyDeviceUID
                            | kAudioDevicePropertyModelUID
                            | PROP_RING_SELECTOR
                            | PROP_STATUS_SELECTOR
                    ) {
                        let raw =
                            unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<*mut CFType>()) };
                        if let Some(nn) = NonNull::new(raw) {
                            drop(unsafe { CFRetained::from_raw(nn) });
                        }
                    }
                } else {
                    assert_eq!(size_status, kAudioHardwareUnknownPropertyError);
                    assert_eq!(settable_status, kAudioHardwareUnknownPropertyError);
                    let mut buf = [0u8; 64];
                    let mut out_size = 0u32;
                    let data_status = unsafe {
                        (vt.GetPropertyData)(
                            driver.0,
                            obj,
                            0,
                            &raw const address,
                            0,
                            null(),
                            buf.len() as u32,
                            &raw mut out_size,
                            buf.as_mut_ptr().cast(),
                        )
                    };
                    assert_eq!(data_status, kAudioHardwareUnknownPropertyError);
                }
            }
        }
    }

    // Verify key Device properties.
    assert_eq!(
        get_cf_string(
            &driver,
            OBJ_DEVICE,
            addr(kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal)
        ),
        OMNIMIC_NAME
    );
    assert_eq!(
        get_cf_string(
            &driver,
            OBJ_DEVICE,
            addr(
                kAudioObjectPropertyManufacturer,
                kAudioObjectPropertyScopeGlobal
            )
        ),
        "OmniHID"
    );
    assert_eq!(
        get_cf_string(
            &driver,
            OBJ_DEVICE,
            addr(
                kAudioDevicePropertyDeviceUID,
                kAudioObjectPropertyScopeGlobal
            )
        ),
        OMNIMIC_UID
    );
    assert_eq!(
        get_cf_string(
            &driver,
            OBJ_DEVICE,
            addr(
                kAudioDevicePropertyModelUID,
                kAudioObjectPropertyScopeGlobal
            )
        ),
        "OmniMic_ModelUID"
    );

    let get_u32 = |obj, sel, scope| -> u32 {
        let a = addr(sel, scope);
        let mut v = 0u32;
        let mut sz = size_of::<u32>() as u32;
        assert_eq!(
            unsafe {
                (vt.GetPropertyData)(
                    driver.0,
                    obj,
                    0,
                    &raw const a,
                    0,
                    null(),
                    sz,
                    &raw mut sz,
                    (&raw mut v).cast(),
                )
            },
            0
        );
        v
    };

    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyTransportType,
            kAudioObjectPropertyScopeGlobal
        ),
        kAudioDeviceTransportTypeVirtual
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyClockDomain,
            kAudioObjectPropertyScopeGlobal
        ),
        0
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyZeroTimeStampPeriod,
            kAudioObjectPropertyScopeGlobal
        ),
        PERIOD as u32
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyClockAlgorithm,
            kAudioObjectPropertyScopeGlobal
        ),
        kAudioDeviceClockAlgorithmRaw
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyClockIsStable,
            kAudioObjectPropertyScopeGlobal
        ),
        1
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyLatency,
            kAudioObjectPropertyScopeInput
        ),
        TARGET_DELAY as u32
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyLatency,
            kAudioObjectPropertyScopeOutput
        ),
        0
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertySafetyOffset,
            kAudioObjectPropertyScopeInput
        ),
        0
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertySafetyOffset,
            kAudioObjectPropertyScopeOutput
        ),
        0
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyDeviceCanBeDefaultDevice,
            kAudioObjectPropertyScopeInput
        ),
        1
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyDeviceCanBeDefaultDevice,
            kAudioObjectPropertyScopeOutput
        ),
        0
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyDeviceCanBeDefaultSystemDevice,
            kAudioObjectPropertyScopeInput
        ),
        0
    );
    assert_eq!(
        get_u32(
            OBJ_DEVICE,
            kAudioDevicePropertyDeviceCanBeDefaultSystemDevice,
            kAudioObjectPropertyScopeOutput
        ),
        0
    );

    // Output streams MUST be empty (0 bytes) and Output StreamConfiguration MUST have 0 buffers.
    let mut out_streams_sz = 99u32;
    let out_streams_addr = addr(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput);
    assert_eq!(
        unsafe {
            (vt.GetPropertyDataSize)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const out_streams_addr,
                0,
                null(),
                &raw mut out_streams_sz,
            )
        },
        0
    );
    assert_eq!(out_streams_sz, 0);

    let out_cfg_addr = addr(
        kAudioDevicePropertyStreamConfiguration,
        kAudioObjectPropertyScopeOutput,
    );
    let mut out_cfg_sz = 0u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyDataSize)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const out_cfg_addr,
                0,
                null(),
                &raw mut out_cfg_sz,
            )
        },
        0
    );
    assert_eq!(out_cfg_sz as usize, offset_of!(AudioBufferList, mBuffers));
    let mut out_cfg_buf = [0xFFu8; size_of::<AudioBufferList>()];
    let mut written = 0u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const out_cfg_addr,
                0,
                null(),
                out_cfg_sz,
                &raw mut written,
                out_cfg_buf.as_mut_ptr().cast(),
            )
        },
        0
    );
    let num_out_buffers = u32::from_ne_bytes(out_cfg_buf[0..4].try_into().unwrap());
    assert_eq!(num_out_buffers, 0);

    // Input StreamConfiguration has 1 mono buffer.
    let in_cfg_addr = addr(
        kAudioDevicePropertyStreamConfiguration,
        kAudioObjectPropertyScopeInput,
    );
    let mut in_abl: AudioBufferList = unsafe { MaybeUninit::zeroed().assume_init() };
    let mut in_abl_sz = size_of::<AudioBufferList>() as u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const in_cfg_addr,
                0,
                null(),
                in_abl_sz,
                &raw mut in_abl_sz,
                (&raw mut in_abl).cast(),
            )
        },
        0
    );
    assert_eq!(in_abl.mNumberBuffers, 1);
    assert_eq!(in_abl.mBuffers[0].mNumberChannels, 1);

    // Nominal sample rate & range = 48000.0.
    let rate_addr = addr(
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
    );
    let mut rate = 0.0f64;
    let mut rate_sz = size_of::<f64>() as u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const rate_addr,
                0,
                null(),
                rate_sz,
                &raw mut rate_sz,
                (&raw mut rate).cast(),
            )
        },
        0
    );
    assert_eq!(rate, f64::from(RATE));

    let range_addr = addr(
        kAudioDevicePropertyAvailableNominalSampleRates,
        kAudioObjectPropertyScopeGlobal,
    );
    let mut range = AudioValueRange {
        mMinimum: 0.0,
        mMaximum: 0.0,
    };
    let mut range_sz = size_of::<AudioValueRange>() as u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const range_addr,
                0,
                null(),
                range_sz,
                &raw mut range_sz,
                (&raw mut range).cast(),
            )
        },
        0
    );
    assert_eq!((range.mMinimum, range.mMaximum), (48_000.0, 48_000.0));

    // Custom property info list declares 'omrg' and 'omst'.
    let custom_addr = addr(
        kAudioObjectPropertyCustomPropertyInfoList,
        kAudioObjectPropertyScopeGlobal,
    );
    let mut infos = [AudioServerPlugInCustomPropertyInfo {
        mSelector: 0,
        mPropertyDataType: 0,
        mQualifierDataType: 0,
    }; 2];
    let mut infos_sz = size_of::<[AudioServerPlugInCustomPropertyInfo; 2]>() as u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const custom_addr,
                0,
                null(),
                infos_sz,
                &raw mut infos_sz,
                infos.as_mut_ptr().cast(),
            )
        },
        0
    );
    assert_eq!(infos[0].mSelector, PROP_RING_SELECTOR);
    assert_eq!(
        infos[0].mPropertyDataType,
        kAudioServerPlugInCustomPropertyDataTypeCFString
    );
    assert_eq!(
        infos[0].mQualifierDataType,
        kAudioServerPlugInCustomPropertyDataTypeNone
    );
    assert_eq!(infos[1].mSelector, PROP_STATUS_SELECTOR);
    assert_eq!(
        infos[1].mPropertyDataType,
        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList
    );

    // Input Stream (3) properties.
    assert_eq!(
        get_u32(
            OBJ_STREAM_INPUT,
            kAudioStreamPropertyDirection,
            kAudioObjectPropertyScopeGlobal
        ),
        1
    );
    assert_eq!(
        get_u32(
            OBJ_STREAM_INPUT,
            kAudioStreamPropertyTerminalType,
            kAudioObjectPropertyScopeGlobal
        ),
        kAudioStreamTerminalTypeMicrophone
    );
    for fmt_sel in [
        kAudioStreamPropertyVirtualFormat,
        kAudioStreamPropertyPhysicalFormat,
    ] {
        let a = addr(fmt_sel, kAudioObjectPropertyScopeGlobal);
        let mut fmt: AudioStreamBasicDescription = unsafe { MaybeUninit::zeroed().assume_init() };
        let mut sz = size_of::<AudioStreamBasicDescription>() as u32;
        assert_eq!(
            unsafe {
                (vt.GetPropertyData)(
                    driver.0,
                    OBJ_STREAM_INPUT,
                    0,
                    &raw const a,
                    0,
                    null(),
                    sz,
                    &raw mut sz,
                    (&raw mut fmt).cast(),
                )
            },
            0
        );
        let expected = input_asbd();
        assert_eq!(fmt.mSampleRate, expected.mSampleRate);
        assert_eq!(fmt.mFormatID, expected.mFormatID);
        assert_eq!(fmt.mFormatFlags, expected.mFormatFlags);
        assert_eq!(fmt.mChannelsPerFrame, 1);
        assert_eq!(fmt.mBitsPerChannel, 32);
        assert_eq!(fmt.mBytesPerFrame, 4);
    }

    // TranslateUIDToDevice.
    let uid_addr = addr(
        kAudioPlugInPropertyTranslateUIDToDevice,
        kAudioObjectPropertyScopeGlobal,
    );
    let good_uid = CFString::from_str(OMNIMIC_UID);
    let good_ptr: CFStringRef = &raw const *good_uid;
    let mut translated = 0u32;
    let mut tr_sz = size_of::<u32>() as u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_PLUGIN,
                0,
                &raw const uid_addr,
                size_of::<CFStringRef>() as u32,
                (&raw const good_ptr).cast(),
                tr_sz,
                &raw mut tr_sz,
                (&raw mut translated).cast(),
            )
        },
        0
    );
    assert_eq!(translated, OBJ_DEVICE);

    let bad_uid = CFString::from_str("NotOmniMic");
    let bad_ptr: CFStringRef = &raw const *bad_uid;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                OBJ_PLUGIN,
                0,
                &raw const uid_addr,
                size_of::<CFStringRef>() as u32,
                (&raw const bad_ptr).cast(),
                tr_sz,
                &raw mut tr_sz,
                (&raw mut translated).cast(),
            )
        },
        0
    );
    assert_eq!(translated, kAudioObjectUnknown);
}

/// `HasProperty`, `GetPropertyDataSize`, and `GetPropertyData` MUST all reject `address`.
fn assert_unknown_property(
    driver: &DriverGuard,
    obj: AudioObjectID,
    address: AudioObjectPropertyAddress,
) {
    let vt = driver.vtable();
    let context = format!(
        "obj={obj} sel={:#x} scope={:#x} element={}",
        address.mSelector, address.mScope, address.mElement
    );
    assert_eq!(
        unsafe { (vt.HasProperty)(driver.0, obj, 0, &raw const address) },
        0,
        "{context}"
    );
    let mut size = 0u32;
    assert_eq!(
        unsafe {
            (vt.GetPropertyDataSize)(
                driver.0,
                obj,
                0,
                &raw const address,
                0,
                null(),
                &raw mut size,
            )
        },
        kAudioHardwareUnknownPropertyError,
        "{context}"
    );
    let mut buf = [0u8; 64];
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                obj,
                0,
                &raw const address,
                0,
                null(),
                buf.len() as u32,
                &raw mut size,
                buf.as_mut_ptr().cast(),
            )
        },
        kAudioHardwareUnknownPropertyError,
        "{context}"
    );
}

/// Read a plain-data property, asserting `HasProperty`, the reported size, and `noErr`.
fn get_bytes<const N: usize>(
    driver: &DriverGuard,
    obj: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> [u8; N] {
    let vt = driver.vtable();
    let context = format!(
        "obj={obj} sel={:#x} scope={:#x}",
        address.mSelector, address.mScope
    );
    assert_eq!(
        unsafe { (vt.HasProperty)(driver.0, obj, 0, &raw const address) },
        1,
        "{context}"
    );
    let mut size = u32::MAX;
    assert_eq!(
        unsafe {
            (vt.GetPropertyDataSize)(
                driver.0,
                obj,
                0,
                &raw const address,
                0,
                null(),
                &raw mut size,
            )
        },
        0,
        "{context}"
    );
    assert_eq!(size as usize, N, "{context}");
    let mut buf = [0xFFu8; N];
    let mut written = u32::MAX;
    assert_eq!(
        unsafe {
            (vt.GetPropertyData)(
                driver.0,
                obj,
                0,
                &raw const address,
                0,
                null(),
                size,
                &raw mut written,
                buf.as_mut_ptr().cast(),
            )
        },
        0,
        "{context}"
    );
    assert_eq!(written as usize, N, "{context}");
    buf
}

/// Clients such as Zoom query device metadata on the Input scope while enumerating microphones.
#[test]
fn device_metadata_is_scope_independent() {
    let driver = DriverGuard::new_via_factory();
    let rate = f64::from(RATE).to_ne_bytes();

    for scope in [
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyScopeWildcard,
    ] {
        for (sel, expected) in [
            (kAudioObjectPropertyName, OMNIMIC_NAME),
            (kAudioObjectPropertyManufacturer, "OmniHID"),
            (kAudioDevicePropertyDeviceUID, OMNIMIC_UID),
            (kAudioDevicePropertyModelUID, "OmniMic_ModelUID"),
        ] {
            let address = addr(sel, scope);
            assert_eq!(
                unsafe {
                    (driver.vtable().HasProperty)(driver.0, OBJ_DEVICE, 0, &raw const address)
                },
                1,
                "sel={sel:#x} scope={scope:#x}"
            );
            assert_eq!(get_cf_string(&driver, OBJ_DEVICE, address), expected);
        }

        for (sel, expected) in [
            (kAudioObjectPropertyBaseClass, kAudioObjectClassID),
            (kAudioObjectPropertyClass, kAudioDeviceClassID),
            (kAudioObjectPropertyOwner, OBJ_PLUGIN),
            (
                kAudioDevicePropertyTransportType,
                kAudioDeviceTransportTypeVirtual,
            ),
            (kAudioDevicePropertyRelatedDevices, OBJ_DEVICE),
            (kAudioDevicePropertyClockDomain, 0),
            (kAudioDevicePropertyDeviceIsAlive, 1),
            (kAudioDevicePropertyDeviceIsRunning, 0),
            (kAudioDevicePropertyIsHidden, 0),
            (kAudioDevicePropertyZeroTimeStampPeriod, PERIOD as u32),
            (
                kAudioDevicePropertyClockAlgorithm,
                kAudioDeviceClockAlgorithmRaw,
            ),
            (kAudioDevicePropertyClockIsStable, 1),
        ] {
            assert_eq!(
                u32::from_ne_bytes(get_bytes(&driver, OBJ_DEVICE, addr(sel, scope))),
                expected,
                "sel={sel:#x} scope={scope:#x}"
            );
        }

        let nominal: [u8; 8] = get_bytes(
            &driver,
            OBJ_DEVICE,
            addr(kAudioDevicePropertyNominalSampleRate, scope),
        );
        assert_eq!(nominal, rate);
        let range: [u8; size_of::<AudioValueRange>()] = get_bytes(
            &driver,
            OBJ_DEVICE,
            addr(kAudioDevicePropertyAvailableNominalSampleRates, scope),
        );
        assert_eq!(range[..8], rate);
        assert_eq!(range[8..], rate);
    }
}

#[test]
fn output_scope_exposes_no_streams_and_is_never_default() {
    let driver = DriverGuard::new_via_factory();
    let output = kAudioObjectPropertyScopeOutput;

    for sel in [
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyOwnedObjects,
    ] {
        let _empty: [u8; 0] = get_bytes(&driver, OBJ_DEVICE, addr(sel, output));
        assert_eq!(
            u32::from_ne_bytes(get_bytes(
                &driver,
                OBJ_DEVICE,
                addr(sel, kAudioObjectPropertyScopeInput)
            )),
            OBJ_STREAM_INPUT
        );
    }

    let config: [u8; offset_of!(AudioBufferList, mBuffers)] = get_bytes(
        &driver,
        OBJ_DEVICE,
        addr(kAudioDevicePropertyStreamConfiguration, output),
    );
    assert_eq!(config, [0; offset_of!(AudioBufferList, mBuffers)]);

    for sel in [
        kAudioDevicePropertyDeviceCanBeDefaultDevice,
        kAudioDevicePropertyDeviceCanBeDefaultSystemDevice,
    ] {
        assert_eq!(
            u32::from_ne_bytes(get_bytes(&driver, OBJ_DEVICE, addr(sel, output))),
            0
        );
    }
}

#[test]
fn custom_properties_stay_global_main_only() {
    let driver = DriverGuard::new_via_factory();
    let vt = driver.vtable();

    for sel in [PROP_RING_SELECTOR, PROP_STATUS_SELECTOR] {
        let global_main = addr(sel, kAudioObjectPropertyScopeGlobal);
        assert_eq!(
            unsafe { (vt.HasProperty)(driver.0, OBJ_DEVICE, 0, &raw const global_main) },
            1
        );
        for scope in [
            kAudioObjectPropertyScopeInput,
            kAudioObjectPropertyScopeOutput,
            kAudioObjectPropertyScopeWildcard,
        ] {
            assert_unknown_property(&driver, OBJ_DEVICE, addr(sel, scope));
        }
        for element in [1, kAudioObjectPropertyElementWildcard] {
            assert_unknown_property(
                &driver,
                OBJ_DEVICE,
                AudioObjectPropertyAddress {
                    mElement: element,
                    ..global_main
                },
            );
        }
    }

    // Setting 'omrg' outside Global scope is rejected before the ring name is considered.
    let name = CFString::from_str("/ignored");
    let name_ptr: CFStringRef = &raw const *name;
    let input_ring = addr(PROP_RING_SELECTOR, kAudioObjectPropertyScopeInput);
    assert_eq!(
        unsafe {
            (vt.SetPropertyData)(
                driver.0,
                OBJ_DEVICE,
                0,
                &raw const input_ring,
                0,
                null(),
                size_of::<CFStringRef>() as u32,
                (&raw const name_ptr).cast(),
            )
        },
        kAudioHardwareUnknownPropertyError
    );

    for obj in [OBJ_PLUGIN, OBJ_DEVICE, OBJ_STREAM_INPUT] {
        for scope in [
            kAudioObjectPropertyScopeInput,
            kAudioObjectPropertyScopeOutput,
        ] {
            assert_unknown_property(
                &driver,
                obj,
                addr(kAudioObjectPropertyCustomPropertyInfoList, scope),
            );
        }
    }
}

#[test]
fn input_stream_properties_accept_global_and_input_scope_only() {
    let driver = DriverGuard::new_via_factory();

    for (sel, expected) in [
        (kAudioObjectPropertyBaseClass, kAudioObjectClassID),
        (kAudioObjectPropertyClass, kAudioStreamClassID),
        (kAudioObjectPropertyOwner, OBJ_DEVICE),
        (kAudioStreamPropertyIsActive, 1),
        (kAudioStreamPropertyDirection, 1),
        (
            kAudioStreamPropertyTerminalType,
            kAudioStreamTerminalTypeMicrophone,
        ),
        (kAudioStreamPropertyStartingChannel, 1),
        (kAudioStreamPropertyLatency, 0),
    ] {
        for scope in [
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyScopeInput,
        ] {
            assert_eq!(
                u32::from_ne_bytes(get_bytes(&driver, OBJ_STREAM_INPUT, addr(sel, scope))),
                expected,
                "sel={sel:#x} scope={scope:#x}"
            );
        }
        assert_unknown_property(
            &driver,
            OBJ_STREAM_INPUT,
            addr(sel, kAudioObjectPropertyScopeOutput),
        );
    }

    for sel in [
        kAudioStreamPropertyVirtualFormat,
        kAudioStreamPropertyPhysicalFormat,
    ] {
        let read = |scope| -> [u8; size_of::<AudioStreamBasicDescription>()] {
            get_bytes(&driver, OBJ_STREAM_INPUT, addr(sel, scope))
        };
        let format = read(kAudioObjectPropertyScopeInput);
        assert_eq!(format, read(kAudioObjectPropertyScopeGlobal));
        assert_eq!(format[..8], f64::from(RATE).to_ne_bytes());
        assert_unknown_property(
            &driver,
            OBJ_STREAM_INPUT,
            addr(sel, kAudioObjectPropertyScopeOutput),
        );
    }

    for sel in [
        kAudioStreamPropertyAvailableVirtualFormats,
        kAudioStreamPropertyAvailablePhysicalFormats,
    ] {
        let read = |scope| -> [u8; size_of::<AudioStreamRangedDescription>()] {
            get_bytes(&driver, OBJ_STREAM_INPUT, addr(sel, scope))
        };
        assert_eq!(
            read(kAudioObjectPropertyScopeInput),
            read(kAudioObjectPropertyScopeGlobal)
        );
        assert_unknown_property(
            &driver,
            OBJ_STREAM_INPUT,
            addr(sel, kAudioObjectPropertyScopeOutput),
        );
    }
}

#[test]
fn omrg_attach_never_leaks_name_and_updates_omst_with_anti_hijack() {
    let clock = FakeClock::new(1, 1, 10_000_000_000);
    let driver = DriverGuard::new_with_clock(Arc::clone(&clock));

    // Before attach: 'omrg' is empty, 'omst' shows unattached.
    assert_eq!(
        get_cf_string(
            &driver,
            OBJ_DEVICE,
            addr(PROP_RING_SELECTOR, kAudioObjectPropertyScopeGlobal)
        ),
        ""
    );
    let s0 = get_omst(&driver);
    assert_eq!(
        s0,
        StatusDict {
            session_id: 0,
            closes: 0,
            reopens: 0,
            version: RING_VERSION,
            poisoned: false,
            client_count: 0,
            attached: false,
        }
    );

    // Attach real POSIX shm ring 1.
    let mut writer1 = RingWriter::create().expect("create shm ring 1");
    writer1.write_samples(&[0.25; 480], clock.now_continuous_ns());
    assert_eq!(set_omrg(&driver, writer1.name()), 0);

    // 'omrg' get MUST still return empty string.
    assert_eq!(
        get_cf_string(
            &driver,
            OBJ_DEVICE,
            addr(PROP_RING_SELECTOR, kAudioObjectPropertyScopeGlobal)
        ),
        ""
    );
    let s1 = get_omst(&driver);
    assert_eq!(s1.session_id, writer1.session_id());
    assert!(s1.attached);

    // Active-ring anti-hijack: ring 1 heartbeat is fresh (< EXPIRY_US), so ring 2 MUST be rejected.
    let mut writer2 = RingWriter::create().expect("create shm ring 2");
    writer2.write_samples(&[0.5; 480], clock.now_continuous_ns());
    assert_ne!(set_omrg(&driver, writer2.name()), 0);
    assert_eq!(get_omst(&driver).session_id, writer1.session_id());

    // Advance clock to just under EXPIRY_US -> still rejected.
    clock.advance(EXPIRY_US * 1000 - 1);
    assert_ne!(set_omrg(&driver, writer2.name()), 0);
    assert_eq!(get_omst(&driver).session_id, writer1.session_id());

    // Advance 1 more ns -> expired, replacement now succeeds.
    clock.advance(1);
    writer2.write_samples(&[0.5; 480], clock.now_continuous_ns());
    assert_eq!(set_omrg(&driver, writer2.name()), 0);
    assert_eq!(get_omst(&driver).session_id, writer2.session_id());
}

#[test]
fn zero_timestamp_monotonicity_multi_period_stall_and_start_stop_refcount() {
    for (numer, denom) in [(125, 3), (1, 1)] {
        let start_ticks = 100_000_000_u64;
        let clock = FakeClock::new(numer, denom, start_ticks);
        let driver = DriverGuard::new_with_clock(Arc::clone(&clock));
        let vt = driver.vtable();
        let tpp = Timebase::new(numer, denom).ticks_per_period() as u64;

        // StartIO 0 -> 1 anchors clock and increments seed.
        assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);
        assert_eq!(get_omst(&driver).client_count, 1);

        let (mut st, mut ht, mut seed) = (0.0, 0, 0);
        assert_eq!(
            unsafe {
                (vt.GetZeroTimeStamp)(
                    driver.0,
                    OBJ_DEVICE,
                    1,
                    &raw mut st,
                    &raw mut ht,
                    &raw mut seed,
                )
            },
            0
        );
        assert_eq!(st, 0.0);
        assert_eq!(ht, start_ticks);
        assert_eq!(seed, 1);

        // Second client StartIO 1 -> 2 does NOT re-anchor or change seed.
        clock.advance(tpp / 2);
        assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 2) }, 0);
        assert_eq!(get_omst(&driver).client_count, 2);
        assert_eq!(
            unsafe {
                (vt.GetZeroTimeStamp)(
                    driver.0,
                    OBJ_DEVICE,
                    2,
                    &raw mut st,
                    &raw mut ht,
                    &raw mut seed,
                )
            },
            0
        );
        assert_eq!(st, 0.0);
        assert_eq!(ht, start_ticks);
        assert_eq!(seed, 1);

        // Advance across exact period boundary and then simulate a 17-period stall.
        let mut prev_st = st;
        let mut prev_ht = ht;
        for step in [tpp / 2, tpp, tpp * 17 + tpp / 3, tpp * 3] {
            clock.advance(step);
            let now = clock.abs_ticks.load(Ordering::Acquire);
            assert_eq!(
                unsafe {
                    (vt.GetZeroTimeStamp)(
                        driver.0,
                        OBJ_DEVICE,
                        1,
                        &raw mut st,
                        &raw mut ht,
                        &raw mut seed,
                    )
                },
                0
            );
            assert!(st >= prev_st);
            assert!(ht >= prev_ht);
            assert!(ht <= now);
            assert!(now - ht < tpp);
            assert_eq!((st as u64) % PERIOD, 0);
            assert_eq!(seed, 1);
            prev_st = st;
            prev_ht = ht;
        }

        // StopIO 2 -> 1 keeps running; StopIO 1 -> 0 stops; next StartIO 0 -> 1 bumps seed to 2.
        assert_eq!(unsafe { (vt.StopIO)(driver.0, OBJ_DEVICE, 2) }, 0);
        assert_eq!(get_omst(&driver).client_count, 1);
        assert_eq!(unsafe { (vt.StopIO)(driver.0, OBJ_DEVICE, 1) }, 0);
        assert_eq!(get_omst(&driver).client_count, 0);

        clock.advance(tpp);
        let new_anchor = clock.abs_ticks.load(Ordering::Acquire);
        assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 3) }, 0);
        assert_eq!(
            unsafe {
                (vt.GetZeroTimeStamp)(
                    driver.0,
                    OBJ_DEVICE,
                    3,
                    &raw mut st,
                    &raw mut ht,
                    &raw mut seed,
                )
            },
            0
        );
        assert_eq!(st, 0.0);
        assert_eq!(ht, new_anchor);
        assert_eq!(seed, 2);
    }
}

#[test]
fn do_io_operation_playback_fade_mute_sleep_multi_client_and_poison() {
    let clock = FakeClock::new(1, 1, 1_000_000_000);
    let driver = DriverGuard::new_with_clock(Arc::clone(&clock));
    let vt = driver.vtable();

    // WillDoIOOperation accepts ONLY ReadInput in-place.
    for (op, expected) in [
        (kAudioServerPlugInIOOperationReadInput, 1u8),
        (kAudioServerPlugInIOOperationWriteMix, 0u8),
        (kAudioServerPlugInIOOperationMixOutput, 0u8),
        (kAudioServerPlugInIOOperationProcessInput, 0u8),
        (kAudioServerPlugInIOOperationConvertInput, 0u8),
    ] {
        let (mut will_do, mut in_place) = (9u8, 9u8);
        assert_eq!(
            unsafe {
                (vt.WillDoIOOperation)(
                    driver.0,
                    OBJ_DEVICE,
                    1,
                    op,
                    &raw mut will_do,
                    &raw mut in_place,
                )
            },
            0
        );
        assert_eq!((will_do, in_place), (expected, expected));
    }

    // Register two clients and attach a real shm ring.
    for cid in [10u32, 20u32] {
        let info = AudioServerPlugInClientInfo {
            mClientID: cid,
            mProcessID: 1234,
            mIsNativeEndian: 1,
            mBundleID: null(),
        };
        assert_eq!(
            unsafe { (vt.AddDeviceClient)(driver.0, OBJ_DEVICE, &raw const info) },
            0
        );
        assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, cid) }, 0);
    }

    let mut writer = RingWriter::create().expect("create shm ring");
    writer.set_fence(1, true);
    writer.write_samples(&[0.5; 960], clock.now_continuous_ns());
    assert_eq!(set_omrg(&driver, writer.name()), 0);

    let mut device_sample = 10_000_i64;
    let read_client = |cid: u32, frames: usize, cur: i64| -> Vec<f32> {
        let mut buf = vec![-1.0f32; frames];
        let info = cycle_info(cur - frames as i64, cur);
        assert_eq!(
            unsafe {
                (vt.DoIOOperation)(
                    driver.0,
                    OBJ_DEVICE,
                    OBJ_STREAM_INPUT,
                    cid,
                    kAudioServerPlugInIOOperationReadInput,
                    frames as u32,
                    &raw const info,
                    buf.as_mut_ptr().cast(),
                    null_mut(),
                )
            },
            0
        );
        buf
    };

    // First cycle opens the gate and outputs silence.
    let first = read_client(10, 480, device_sample);
    assert!(first.iter().all(|&s| s == 0.0));
    assert_eq!(get_omst(&driver).reopens, 1);

    // Advance 4 blocks: fades in over RELEASE=96 samples, then reaches exact 0.5 for both clients.
    let mut c10_heard = Vec::new();
    let mut c20_heard = Vec::new();
    for _ in 0..4 {
        clock.advance(10_000_000);
        writer.write_samples(&[0.5; 480], clock.now_continuous_ns());
        device_sample += 480;
        c10_heard.extend_from_slice(&read_client(10, 480, device_sample));
        c20_heard.extend_from_slice(&read_client(20, 240, device_sample - 240));
        c20_heard.extend_from_slice(&read_client(20, 240, device_sample));
    }
    assert_eq!(c10_heard.last(), Some(&0.5));
    assert_eq!(c20_heard.last(), Some(&0.5));
    // Verify fade-in happened (strictly between 0 and 0.5 during ramp).
    assert!(c10_heard.iter().any(|&s| s > 0.0 && s < 0.5));

    // Mute closes the gate and triggers smooth release fade down to 0.0.
    writer.set_fence(2, false);
    clock.advance(10_000_000);
    writer.write_samples(&[0.5; 480], clock.now_continuous_ns());
    device_sample += 480;
    let muted = read_client(10, 480, device_sample);
    assert!(
        muted[0] > 0.0 && muted[0] < 0.5,
        "expected fade-out start, got {}",
        muted[0]
    );
    assert_eq!(muted[muted.len() - 1], 0.0);
    assert_eq!(get_omst(&driver).closes, 1);

    // Re-enable fence -> reopens.
    writer.set_fence(3, true);
    for _ in 0..5 {
        clock.advance(10_000_000);
        writer.write_samples(&[0.75; 480], clock.now_continuous_ns());
        device_sample += 480;
        let _ = read_client(10, 480, device_sample);
    }
    let playing = read_client(10, 480, device_sample);
    assert_eq!(playing.last(), Some(&0.75));
    assert_eq!(get_omst(&driver).reopens, 2);

    // System sleep closes the gate.
    clock.sleep_ticks(5_000_000);
    clock.advance(10_000_000);
    writer.write_samples(&[0.75; 480], clock.now_continuous_ns());
    device_sample += 480;
    let after_sleep = read_client(10, 480, device_sample);
    assert_eq!(after_sleep.last(), Some(&0.0));
    assert_eq!(get_omst(&driver).closes, 2);

    // Poisoned latch forces exact 0.0f32 output.
    unsafe { set_poisoned_for_test(driver.0, true) };
    assert!(get_omst(&driver).poisoned);
    let poisoned_buf = read_client(10, 480, device_sample + 480);
    assert!(
        poisoned_buf
            .iter()
            .all(|&s| s == 0.0 && s.is_sign_positive())
    );

    // Verify catch_unwind sets poisoned and returns kAudioHardwareUnspecifiedError.
    unsafe { set_poisoned_for_test(driver.0, false) };
    let status = guard_status(driver.0.cast(), || panic!("simulated driver panic"));
    assert_eq!(status, kAudioHardwareUnspecifiedError);
    assert!(get_omst(&driver).poisoned);
}

#[test]
fn multithreaded_get_zero_timestamp_do_io_and_ring_swap_stress() {
    let clock = FakeClock::new(125, 3, 1_000_000);
    let driver = DriverGuard::new_with_clock(Arc::clone(&clock));
    let vt = driver.vtable();
    let driver_ptr = driver.0 as usize;
    assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    // 4 IO threads hammering GetZeroTimeStamp and DoIOOperation concurrently.
    for tid in 0..4u32 {
        let stop = Arc::clone(&stop);
        let clock = Arc::clone(&clock);
        handles.push(thread::spawn(move || {
            let d = driver_ptr as AudioServerPlugInDriverRef;
            let vt = unsafe { &**d };
            let mut prev_st = 0.0f64;
            let mut prev_ht = 0u64;
            let mut buf = [0.0f32; 256];
            let mut sample = 1000_i64;
            while !stop.load(Ordering::Acquire) {
                clock.advance(50_000);
                let (mut st, mut ht, mut seed) = (0.0, 0, 0);
                assert_eq!(
                    unsafe {
                        (vt.GetZeroTimeStamp)(
                            d,
                            OBJ_DEVICE,
                            tid + 1,
                            &raw mut st,
                            &raw mut ht,
                            &raw mut seed,
                        )
                    },
                    0
                );
                assert!(st >= prev_st);
                assert!(ht >= prev_ht);
                prev_st = st;
                prev_ht = ht;

                sample += 256;
                let info = cycle_info(sample - 256, sample);
                assert_eq!(
                    unsafe {
                        (vt.DoIOOperation)(
                            d,
                            OBJ_DEVICE,
                            OBJ_STREAM_INPUT,
                            tid + 1,
                            kAudioServerPlugInIOOperationReadInput,
                            256,
                            &raw const info,
                            buf.as_mut_ptr().cast(),
                            null_mut(),
                        )
                    },
                    0
                );
            }
        }));
    }

    // Control thread repeatedly expiring and swapping real POSIX shm rings.
    for _ in 0..12 {
        clock.advance(50_000_000); // > 250ms at 24MHz (6_000_000 ticks)
        let mut writer = RingWriter::create().expect("create shm ring");
        writer.set_fence(1, true);
        writer.write_samples(&[0.25; 480], clock.now_continuous_ns());
        assert_eq!(set_omrg(&driver, writer.name()), 0);
        thread::yield_now();
    }

    stop.store(true, Ordering::Release);
    for h in handles {
        h.join().expect("IO thread panicked");
    }

    // Verify Driver is clean and not poisoned.
    let d_ref = unsafe { &*driver.0.cast::<Driver>() };
    assert!(!d_ref.rt.is_poisoned());
}

#[test]
fn ring_slot_concurrent_swaps_are_internally_serialized() {
    use crate::io::RingSlot;
    use omnimic_ring::RingReader;
    use std::sync::{Barrier, mpsc};
    use std::time::{Duration, Instant};

    struct StopOnDrop<'a>(&'a AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let slot = RingSlot::new();
    let uid = unsafe { libc::geteuid() };

    // Part 1: hold a reader guard across competing swaps and verify reclamation waits until drop.
    let writer_a = RingWriter::create().expect("create shm ring A");
    let session_a = writer_a.session_id();
    let reader_a = RingReader::open_readonly(writer_a.name(), uid).expect("open ring A");
    assert!(slot.swap_and_retire(Some(Box::new(reader_a))).is_none());

    // Prepare all fallible replacement shm resources BEFORE spawning threads so the
    // barrier can never deadlock if shm setup fails.
    let mut replacements = Vec::with_capacity(2);
    for _ in 0..2 {
        let writer = RingWriter::create().expect("create replacement shm ring");
        let reader = RingReader::open_readonly(writer.name(), uid).expect("open replacement ring");
        replacements.push((writer, reader));
    }

    let guard = slot.enter();
    assert_eq!(
        guard.ring().expect("ring A attached").session_id(),
        session_a
    );

    let reclaimed_a = AtomicBool::new(false);
    let (reclaimed_tx, reclaimed_rx) = mpsc::channel();
    let swaps_started = Barrier::new(3);
    thread::scope(|s| {
        let mut guard = Some(guard);
        for (_writer, reader) in replacements {
            let reclaimed_tx = reclaimed_tx.clone();
            let reclaimed_a = &reclaimed_a;
            let swaps_started = &swaps_started;
            let slot = &slot;
            s.spawn(move || {
                // Keep `_writer` alive for the duration of the swap.
                let _keep_writer = _writer;
                swaps_started.wait();
                if let Some(old) = slot.swap_and_retire(Some(Box::new(reader)))
                    && old.session_id() == session_a
                {
                    reclaimed_a.store(true, Ordering::Release);
                    let _ = reclaimed_tx.send(());
                }
            });
        }
        drop(reclaimed_tx);

        swaps_started.wait();
        // Wait deterministically until a competing writer has swapped `current` off ring A
        // and is therefore blocked on the epoch wait for `guard` to drop.
        let deadline = Instant::now() + Duration::from_secs(5);
        while slot.enter().ring().map(|r| r.session_id()) == Some(session_a) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for competing writer to swap current off ring A"
            );
            thread::yield_now();
        }
        assert!(
            !reclaimed_a.load(Ordering::Acquire),
            "ring A was reclaimed while reader guard was still held"
        );
        assert!(
            reclaimed_rx.try_recv().is_err(),
            "reclamation notification arrived while reader guard was still held"
        );
        // Guard still safely accesses ring A.
        assert_eq!(
            guard
                .as_ref()
                .expect("guard held")
                .ring()
                .expect("ring A still valid")
                .session_id(),
            session_a
        );
        // Dropping the guard unblocks reclamation.
        drop(guard.take());
        reclaimed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("ring A should be reclaimed promptly once reader guard drops");
    });
    assert!(
        reclaimed_a.load(Ordering::Acquire),
        "ring A should be reclaimed once reader guard drops"
    );

    // Part 2: concurrent multi-reader / multi-writer swap stress.
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        let _stop_guard = StopOnDrop(&stop);
        let mut readers = Vec::new();
        for _ in 0..4 {
            readers.push(s.spawn(|| {
                let mut reads = 0u64;
                while !stop.load(Ordering::Acquire) {
                    let g = slot.enter();
                    if let Some(ring) = g.ring() {
                        let _ = ring.session_id();
                        reads += 1;
                    }
                }
                reads
            }));
        }

        let mut writers = Vec::new();
        for _ in 0..4 {
            writers.push(s.spawn(|| {
                for _ in 0..15 {
                    let writer = RingWriter::create().expect("create shm ring");
                    let reader = RingReader::open_readonly(writer.name(), uid)
                        .expect("open shm ring readonly");
                    let old = slot.swap_and_retire(Some(Box::new(reader)));
                    drop(old);
                    thread::yield_now();
                }
            }));
        }

        for w in writers {
            w.join().expect("writer thread panicked");
        }
        stop.store(true, Ordering::Release);
        for r in readers {
            r.join().expect("reader thread panicked");
        }
    });
    drop(slot.swap_and_retire(None));
}

#[test]
fn omrg_revalidates_heartbeat_before_commit() {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    struct RefreshingClock {
        inner: Arc<FakeClock>,
        calls: AtomicUsize,
        writer: Arc<Mutex<RingWriter>>,
    }

    impl DriverClock for RefreshingClock {
        fn timebase(&self) -> (u32, u32) {
            (self.inner.numer, self.inner.denom)
        }

        fn absolute_ticks(&self) -> u64 {
            self.inner.abs_ticks.load(Ordering::Acquire)
        }

        fn continuous_ticks(&self) -> u64 {
            let now_ticks = self.inner.cont_ticks.load(Ordering::Acquire);
            let call_idx = self.calls.fetch_add(1, Ordering::AcqRel);
            if call_idx == 1 {
                // Immediately before the second (pre-commit) freshness check, refresh ring 1.
                self.writer
                    .lock()
                    .unwrap()
                    .write_samples(&[0.25; 64], self.inner.now_continuous_ns());
            }
            now_ticks
        }
    }

    let base_clock = FakeClock::new(1, 1, 10_000_000_000);
    let mut writer1 = RingWriter::create().expect("create shm ring 1");
    let writer1_session = writer1.session_id();
    writer1.write_samples(&[0.25; 64], base_clock.now_continuous_ns());

    let writer1_shared = Arc::new(Mutex::new(writer1));

    let hook_clock = RefreshingClock {
        inner: Arc::clone(&base_clock),
        calls: AtomicUsize::new(0),
        writer: Arc::clone(&writer1_shared),
    };

    let driver = DriverGuard(create_with_clock_for_test(Box::new(hook_clock)));

    // Initial attach of ring 1 succeeds (no existing ring, so continuous_ticks is not called).
    {
        let w1 = writer1_shared.lock().unwrap();
        assert_eq!(set_omrg(&driver, w1.name()), 0);
    }
    assert_eq!(get_omst(&driver).session_id, writer1_session);

    // Expire ring 1 so the first freshness check passes, then trigger refresh before commit.
    base_clock.advance(EXPIRY_US * 1000 + 1);
    let mut writer2 = RingWriter::create().expect("create shm ring 2");
    writer2.write_samples(&[0.5; 64], base_clock.now_continuous_ns());

    assert_ne!(set_omrg(&driver, writer2.name()), 0);
    assert_eq!(get_omst(&driver).session_id, writer1_session);
}

#[test]
fn concurrent_stop_start_and_get_zero_timestamp_never_observes_torn_snapshot() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    struct StopOnDrop<'a>(&'a AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    const STEP: u64 = 10_000;
    let clock = FakeClock::new(1, 1, STEP);
    let tpp = Timebase::new(1, 1).ticks_per_period() as u64;
    assert_ne!(STEP % tpp, 0);

    let driver = DriverGuard::new_with_clock(Arc::clone(&clock));
    let vt = driver.vtable();
    let driver_ptr = driver.0 as usize;

    // Seed 1 anchors at `1 * STEP`.
    assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);

    let stop = AtomicBool::new(false);
    let start_barrier = Barrier::new(5);
    let observed_transitions = AtomicUsize::new(0);

    thread::scope(|s| {
        let _stop_guard = StopOnDrop(&stop);
        let mut readers = Vec::new();
        for tid in 0..4u32 {
            let stop_ref = &stop;
            let barrier_ref = &start_barrier;
            let transitions_ref = &observed_transitions;
            readers.push(s.spawn(move || {
                let d = driver_ptr as AudioServerPlugInDriverRef;
                let vt = unsafe { &**d };
                let mut prev_seed = 0u64;
                barrier_ref.wait();
                while !stop_ref.load(Ordering::Acquire) {
                    let (mut st, mut ht, mut seed) = (0.0, 0, 0);
                    assert_eq!(
                        unsafe {
                            (vt.GetZeroTimeStamp)(
                                d,
                                OBJ_DEVICE,
                                tid + 10,
                                &raw mut st,
                                &raw mut ht,
                                &raw mut seed,
                            )
                        },
                        0
                    );
                    assert!(seed >= 1);
                    assert!(
                        seed >= prev_seed,
                        "seed went backwards: {seed} < {prev_seed}"
                    );
                    if prev_seed != 0 && seed > prev_seed {
                        transitions_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    prev_seed = seed;
                    let expected_anchor = seed * STEP;
                    assert!(
                        ht >= expected_anchor,
                        "torn snapshot: seed={seed} expected_anchor={expected_anchor} got ht={ht}"
                    );
                    assert_eq!(
                        ht % tpp,
                        expected_anchor % tpp,
                        "torn snapshot: seed={seed} expected_anchor={expected_anchor} got ht={ht}"
                    );
                    assert_eq!((st as u64) % PERIOD, 0);
                }
            }));
        }

        start_barrier.wait();
        // Repeatedly StopIO -> advance clock by STEP -> StartIO so seed `k` always anchors at `k * STEP`.
        // Perform at least 400 transitions and continue up to a bounded deadline until readers
        // have observed at least one concurrent seed transition.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut iterations = 0u32;
        while iterations < 400
            || (observed_transitions.load(Ordering::Acquire) == 0 && Instant::now() < deadline)
        {
            assert_eq!(unsafe { (vt.StopIO)(driver.0, OBJ_DEVICE, 1) }, 0);
            clock.advance(STEP);
            assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);
            iterations += 1;
            thread::yield_now();
        }

        stop.store(true, Ordering::Release);
        for r in readers {
            r.join()
                .expect("reader thread observed torn snapshot or panicked");
        }
    });

    assert!(
        observed_transitions.load(Ordering::Acquire) > 0,
        "readers did not observe concurrent seed transitions during writer restarts"
    );
    assert_eq!(unsafe { (vt.StopIO)(driver.0, OBJ_DEVICE, 1) }, 0);
}

#[test]
fn get_zero_timestamp_is_wait_free_when_writer_pauses_mid_publication() {
    use std::sync::mpsc;
    use std::time::Duration;

    struct ResumeOnDrop(Option<mpsc::Sender<()>>);
    impl Drop for ResumeOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let clock = FakeClock::new(1, 1, 50_000);
    let driver = DriverGuard::new_with_clock(Arc::clone(&clock));
    let vt = driver.vtable();

    // Publish seed 1 at anchor = 50_000.
    assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);

    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let clock_slot = &unsafe { &*driver.0.cast::<Driver>() }.rt.clock_slot;

    thread::scope(|s| {
        let mut resume_guard = ResumeOnDrop(Some(resume_tx));
        s.spawn(move || {
            clock_slot.publish_with_mid_hook(99_000, || {
                paused_tx.send(()).expect("signal mid-publication pause");
                resume_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("wait for resume signal");
            });
        });

        // Wait until the writer has built the new ClockSnapshot and paused before swapping `current`.
        paused_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer reached mid-publication");

        // Advance clock to 99_000 while writer is still paused mid-publication.
        clock.abs_ticks.store(99_000, Ordering::Release);
        let (mut st, mut ht, mut seed) = (0.0, 0, 0);
        assert_eq!(
            unsafe {
                (vt.GetZeroTimeStamp)(
                    driver.0,
                    OBJ_DEVICE,
                    1,
                    &raw mut st,
                    &raw mut ht,
                    &raw mut seed,
                )
            },
            0
        );
        // Must immediately return previous complete snapshot (seed 1, anchor 50_000), never spin.
        assert_eq!(seed, 1);
        assert_eq!(ht, 50_000);
        assert_eq!(st, 0.0);

        if let Some(tx) = resume_guard.0.take() {
            tx.send(()).expect("resume writer");
        }
    });

    // Once writer completes publication, GetZeroTimeStamp observes seed 2 at anchor 99_000.
    let (mut st, mut ht, mut seed) = (0.0, 0, 0);
    assert_eq!(
        unsafe {
            (vt.GetZeroTimeStamp)(
                driver.0,
                OBJ_DEVICE,
                1,
                &raw mut st,
                &raw mut ht,
                &raw mut seed,
            )
        },
        0
    );
    assert_eq!(seed, 2);
    assert_eq!(ht, 99_000);
    assert_eq!(st, 0.0);
}

#[test]
fn clock_panic_during_start_io_does_not_wedge_get_zero_timestamp_or_restarts() {
    struct PanickingClock {
        ticks: Arc<AtomicU64>,
        panic_next: Arc<AtomicBool>,
    }

    impl DriverClock for PanickingClock {
        fn timebase(&self) -> (u32, u32) {
            (1, 1)
        }

        fn absolute_ticks(&self) -> u64 {
            if self.panic_next.swap(false, Ordering::AcqRel) {
                panic!("simulated absolute_ticks failure during StartIO");
            }
            self.ticks.load(Ordering::Acquire)
        }

        fn continuous_ticks(&self) -> u64 {
            self.ticks.load(Ordering::Acquire)
        }
    }

    let ticks = Arc::new(AtomicU64::new(10_000));
    let panic_next = Arc::new(AtomicBool::new(false));
    let driver = DriverGuard(create_with_clock_for_test(Box::new(PanickingClock {
        ticks: Arc::clone(&ticks),
        panic_next: Arc::clone(&panic_next),
    })));
    let vt = driver.vtable();

    // Initial StartIO publishes seed 1 at anchor 10_000.
    assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);
    assert_eq!(unsafe { (vt.StopIO)(driver.0, OBJ_DEVICE, 1) }, 0);

    // Trigger a panic in DriverClock::absolute_ticks() during StartIO (0 -> 1).
    ticks.store(20_000, Ordering::Release);
    panic_next.store(true, Ordering::Release);
    assert_eq!(
        unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) },
        kAudioHardwareUnspecifiedError
    );
    assert!(get_omst(&driver).poisoned);

    // Subsequent GetZeroTimeStamp does not hang and still returns the previous snapshot (seed 1).
    let (mut st, mut ht, mut seed) = (0.0, 0, 0);
    assert_eq!(
        unsafe {
            (vt.GetZeroTimeStamp)(
                driver.0,
                OBJ_DEVICE,
                1,
                &raw mut st,
                &raw mut ht,
                &raw mut seed,
            )
        },
        0
    );
    assert_eq!(seed, 1);
    assert_eq!(ht, 10_000);
    assert_eq!(st, 0.0);

    // Subsequent clock restart via StartIO also succeeds without hanging and advances to seed 2.
    assert_eq!(unsafe { (vt.StartIO)(driver.0, OBJ_DEVICE, 1) }, 0);
    assert_eq!(
        unsafe {
            (vt.GetZeroTimeStamp)(
                driver.0,
                OBJ_DEVICE,
                1,
                &raw mut st,
                &raw mut ht,
                &raw mut seed,
            )
        },
        0
    );
    assert_eq!(seed, 2);
    assert_eq!(ht, 20_000);
    assert_eq!(st, 0.0);
}

#[test]
fn release_panic_during_final_destruction_does_not_dereference_freed_driver() {
    struct PanickingDropClock {
        dropped: Arc<AtomicBool>,
    }

    impl DriverClock for PanickingDropClock {
        fn timebase(&self) -> (u32, u32) {
            (1, 1)
        }
        fn absolute_ticks(&self) -> u64 {
            1
        }
        fn continuous_ticks(&self) -> u64 {
            1
        }
    }

    impl Drop for PanickingDropClock {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
            panic!("simulated panic in final destruction");
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let driver = create_with_clock_for_test(Box::new(PanickingDropClock {
        dropped: Arc::clone(&dropped),
    }));
    let vt = unsafe { &**driver };

    // AddRef -> Release (2 -> 1) keeps driver alive and does not drop clock.
    assert_eq!(unsafe { (vt.AddRef)(driver.cast()) }, 2);
    assert_eq!(unsafe { (vt.Release)(driver.cast()) }, 1);
    assert!(!dropped.load(Ordering::Acquire));

    // Final Release (1 -> 0) drops Box<Driver>, catches the Drop panic without UAF, returns 0.
    assert_eq!(unsafe { (vt.Release)(driver.cast()) }, 0);
    assert!(dropped.load(Ordering::Acquire));
    assert!(crate::FALLBACK_POISONED.load(Ordering::Acquire));
}

#[test]
fn info_plist_template_has_required_keys_and_placeholders() {
    let plist = include_str!("../Info.plist.template");
    for required in [
        "CFPlugInFactories",
        "CFPlugInTypes",
        "CFBundleIdentifier",
        "com.omnihid.omnimic.driver",
        "CFBundleExecutable",
        "OmniMic",
        "OmniMic_Create",
        "443ABAB8-E7B3-491A-B985-BEB9187030DB",
        "OmniMicProducerUID",
        "__PRODUCER_UID__",
        "__VERSION__",
    ] {
        assert!(
            plist.contains(required),
            "Info.plist.template missing {required}"
        );
    }
}
