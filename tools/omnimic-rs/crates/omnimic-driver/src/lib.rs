//! Input-only CoreAudio HAL `AudioServerPlugIn` driver for OmniMic.
#![allow(non_upper_case_globals)]

mod bundle;
pub mod ffi;
pub mod io;
mod properties;

use ffi::{
    AUDIO_SERVER_PLUGIN_DRIVER_INTERFACE_UUID, AUDIO_SERVER_PLUGIN_TYPE_UUID,
    AudioServerPlugInClientInfo, AudioServerPlugInDriverInterface, AudioServerPlugInDriverRef,
    AudioServerPlugInHostRef, AudioServerPlugInIOCycleInfo, Boolean, CFAllocatorRef,
    CFDictionaryRef, CFUUIDRef, E_NOINTERFACE, HRESULT, IUNKNOWN_UUID, OSStatus, S_OK, ULONG,
    kAudioServerPlugInIOOperationReadInput, uuid_bytes_array,
};
use io::{DriverClock, MachClock, RtState};
use objc2_core_audio::{
    AudioObjectID, AudioObjectPropertyAddress, kAudioHardwareBadObjectError,
    kAudioHardwareIllegalOperationError, kAudioHardwareUnspecifiedError,
    kAudioHardwareUnsupportedOperationError,
};
use objc2_core_foundation::CFUUIDBytes;
use omnimic_ring::Cycle;
use properties::{OBJ_DEVICE, OBJ_STREAM_INPUT};
use std::{
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::null_mut,
    sync::{
        Mutex, Once,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

static PANIC_HOOK_ONCE: Once = Once::new();
static FALLBACK_POISONED: AtomicBool = AtomicBool::new(false);
const NO_UID_OVERRIDE: u64 = u64::MAX;

/// CoreAudio `AudioServerPlugIn` driver instance.
///
/// `#[repr(C)]` with `vtable` as the first field ensures `*mut Driver` is ABI-identical to
/// `AudioServerPlugInDriverRef` (`AudioServerPlugInDriverInterface**`).
#[repr(C)]
pub struct Driver {
    vtable: *const AudioServerPlugInDriverInterface,
    ref_count: AtomicU32,
    pub(crate) rt: RtState,
    io_mutex: Mutex<()>,
    pub(crate) swap_mutex: Mutex<()>,
    producer_uid_override: AtomicU64,
}

impl Driver {
    fn new(clock: Box<dyn DriverClock>) -> Box<Self> {
        Box::new(Self {
            vtable: &raw const VTABLE,
            ref_count: AtomicU32::new(1),
            rt: RtState::new(clock),
            io_mutex: Mutex::new(()),
            swap_mutex: Mutex::new(()),
            producer_uid_override: AtomicU64::new(NO_UID_OVERRIDE),
        })
    }

    pub(crate) fn producer_uid_override(&self) -> Option<u32> {
        let raw = self.producer_uid_override.load(Ordering::Acquire);
        if raw == NO_UID_OVERRIDE {
            None
        } else {
            u32::try_from(raw).ok()
        }
    }
}

/// Create a driver instance with a custom clock (for headless unit and integration tests).
#[doc(hidden)]
pub fn create_with_clock_for_test(clock: Box<dyn DriverClock>) -> AudioServerPlugInDriverRef {
    Box::into_raw(Driver::new(clock)).cast()
}

/// Override the expected producer UID on a driver instance (for headless integration tests).
#[doc(hidden)]
pub unsafe fn set_producer_uid_for_test(driver: AudioServerPlugInDriverRef, uid: u32) {
    if !driver.is_null() {
        // SAFETY: caller passes a valid driver pointer from `OmniMic_Create` or `create_with_clock_for_test`.
        let d = unsafe { &*driver.cast::<Driver>() };
        d.producer_uid_override
            .store(u64::from(uid), Ordering::Release);
    }
}

/// Force the poisoned latch on a driver instance (for headless tests).
#[doc(hidden)]
pub unsafe fn set_poisoned_for_test(driver: AudioServerPlugInDriverRef, poisoned: bool) {
    if !driver.is_null() {
        // SAFETY: caller passes a valid driver pointer.
        let d = unsafe { &*driver.cast::<Driver>() };
        d.rt.poisoned.store(poisoned, Ordering::Release);
    }
}

unsafe fn driver_ref<'a>(in_driver: *mut c_void) -> Option<&'a Driver> {
    if in_driver.is_null() {
        None
    } else {
        // SAFETY: `in_driver` is a valid `AudioServerPlugInDriverRef` created by `OmniMic_Create`.
        Some(unsafe { &*in_driver.cast::<Driver>() })
    }
}

fn mark_poisoned(in_driver: *mut c_void) {
    // SAFETY: `in_driver` is null-checked inside `driver_ref`.
    if let Some(driver) = unsafe { driver_ref(in_driver) } {
        driver.rt.mark_poisoned();
    } else {
        FALLBACK_POISONED.store(true, Ordering::Release);
    }
}

fn guard_status(in_driver: *mut c_void, f: impl FnOnce() -> OSStatus) -> OSStatus {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(_) => {
            mark_poisoned(in_driver);
            kAudioHardwareUnspecifiedError
        }
    }
}

/// CFPlugIn factory entry point exported from `OmniMic.driver`.
///
/// # Safety
/// `requested_type_uuid` must be null or a valid `CFUUIDRef`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn OmniMic_Create(
    _allocator: CFAllocatorRef,
    requested_type_uuid: CFUUIDRef,
) -> *mut c_void {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if requested_type_uuid.is_null() {
            return null_mut();
        }
        // SAFETY: `requested_type_uuid` is a valid non-null `CFUUID`.
        let bytes = uuid_bytes_array(unsafe { (*requested_type_uuid).uuid_bytes() });
        if bytes != AUDIO_SERVER_PLUGIN_TYPE_UUID {
            return null_mut();
        }
        let driver = Driver::new(Box::new(MachClock::system()));
        Box::into_raw(driver).cast::<c_void>()
    }));
    match result {
        Ok(ptr) => ptr,
        Err(_) => {
            FALLBACK_POISONED.store(true, Ordering::Release);
            null_mut()
        }
    }
}

unsafe extern "C" fn query_interface(
    in_driver: *mut c_void,
    in_uuid: CFUUIDBytes,
    out_interface: *mut *mut c_void,
) -> HRESULT {
    guard_status(in_driver, || {
        if out_interface.is_null() {
            return E_NOINTERFACE;
        }
        // SAFETY: `in_driver` is checked for null.
        let Some(driver) = (unsafe { driver_ref(in_driver) }) else {
            // SAFETY: `out_interface` is non-null.
            unsafe { *out_interface = null_mut() };
            return E_NOINTERFACE;
        };
        let bytes = uuid_bytes_array(in_uuid);
        if bytes == IUNKNOWN_UUID || bytes == AUDIO_SERVER_PLUGIN_DRIVER_INTERFACE_UUID {
            driver.ref_count.fetch_add(1, Ordering::AcqRel);
            // SAFETY: `out_interface` is non-null.
            unsafe { *out_interface = in_driver };
            S_OK
        } else {
            // SAFETY: `out_interface` is non-null.
            unsafe { *out_interface = null_mut() };
            E_NOINTERFACE
        }
    })
}

unsafe extern "C" fn add_ref(in_driver: *mut c_void) -> ULONG {
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `in_driver` is checked for null.
        let Some(driver) = (unsafe { driver_ref(in_driver) }) else {
            return 0;
        };
        driver
            .ref_count
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    })) {
        Ok(count) => count,
        Err(_) => {
            mark_poisoned(in_driver);
            0
        }
    }
}

unsafe extern "C" fn release(in_driver: *mut c_void) -> ULONG {
    let remaining = match catch_unwind(AssertUnwindSafe(|| {
        if in_driver.is_null() {
            return None;
        }
        // SAFETY: `in_driver` is a valid driver instance while its ref_count > 0.
        let driver = unsafe { &*in_driver.cast::<Driver>() };
        let prev = driver.ref_count.fetch_sub(1, Ordering::AcqRel);
        Some(prev.saturating_sub(1))
    })) {
        Ok(Some(rem)) => rem,
        Ok(None) => return 0,
        Err(_) => {
            mark_poisoned(in_driver);
            return 0;
        }
    };

    if remaining == 0 {
        // Ownership has transferred to this call; `in_driver` is no longer live
        // once `Box::from_raw` is dropped, so a panic during destruction must never
        // dereference `in_driver`.
        if catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: reference count reached zero; we have exclusive ownership.
            drop(unsafe { Box::from_raw(in_driver.cast::<Driver>()) });
        }))
        .is_err()
        {
            FALLBACK_POISONED.store(true, Ordering::Release);
        }
        0
    } else {
        remaining
    }
}

unsafe extern "C" fn initialize(
    in_driver: AudioServerPlugInDriverRef,
    _in_host: AudioServerPlugInHostRef,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        PANIC_HOOK_ONCE.call_once(|| {
            std::panic::set_hook(Box::new(|_| {}));
        });
        if in_driver.is_null() {
            return kAudioHardwareBadObjectError;
        }
        0
    })
}

unsafe extern "C" fn create_device(
    in_driver: AudioServerPlugInDriverRef,
    _in_description: CFDictionaryRef,
    _in_client_info: *const AudioServerPlugInClientInfo,
    _out_device_object_id: *mut AudioObjectID,
) -> OSStatus {
    guard_status(in_driver.cast(), || kAudioHardwareUnsupportedOperationError)
}

unsafe extern "C" fn destroy_device(
    in_driver: AudioServerPlugInDriverRef,
    _in_device_object_id: AudioObjectID,
) -> OSStatus {
    guard_status(in_driver.cast(), || kAudioHardwareUnsupportedOperationError)
}

unsafe extern "C" fn add_device_client(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    in_client_info: *const AudioServerPlugInClientInfo,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        if !in_client_info.is_null() {
            // SAFETY: `in_client_info` is valid for the duration of this call.
            let client_id = unsafe { (*in_client_info).mClientID };
            driver.rt.clients.add_client(client_id);
        }
        0
    })
}

unsafe extern "C" fn remove_device_client(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    in_client_info: *const AudioServerPlugInClientInfo,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        if !in_client_info.is_null() {
            // SAFETY: `in_client_info` is valid for the duration of this call.
            let client_id = unsafe { (*in_client_info).mClientID };
            driver.rt.clients.remove_client(client_id);
        }
        0
    })
}

unsafe extern "C" fn perform_device_configuration_change(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_change_action: u64,
    _in_change_info: *mut c_void,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        0
    })
}

unsafe extern "C" fn abort_device_configuration_change(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_change_action: u64,
    _in_change_info: *mut c_void,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        0
    })
}

unsafe extern "C" fn has_property(
    in_driver: AudioServerPlugInDriverRef,
    in_object_id: AudioObjectID,
    _in_client_process_id: libc::pid_t,
    in_address: *const AudioObjectPropertyAddress,
) -> Boolean {
    match catch_unwind(AssertUnwindSafe(|| {
        if in_driver.is_null() || in_address.is_null() {
            return 0;
        }
        // SAFETY: `in_address` is non-null.
        let addr = unsafe { &*in_address };
        Boolean::from(properties::has_property(in_object_id, addr))
    })) {
        Ok(b) => b,
        Err(_) => {
            mark_poisoned(in_driver.cast());
            0
        }
    }
}

unsafe extern "C" fn is_property_settable(
    in_driver: AudioServerPlugInDriverRef,
    in_object_id: AudioObjectID,
    _in_client_process_id: libc::pid_t,
    in_address: *const AudioObjectPropertyAddress,
    out_is_settable: *mut Boolean,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_address.is_null() || out_is_settable.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        // SAFETY: `in_address` and `out_is_settable` are non-null.
        let addr = unsafe { &*in_address };
        match properties::is_property_settable(in_object_id, addr) {
            Ok(settable) => {
                unsafe { *out_is_settable = settable };
                0
            }
            Err(status) => status,
        }
    })
}

unsafe extern "C" fn get_property_data_size(
    in_driver: AudioServerPlugInDriverRef,
    in_object_id: AudioObjectID,
    _in_client_process_id: libc::pid_t,
    in_address: *const AudioObjectPropertyAddress,
    _in_qualifier_data_size: u32,
    _in_qualifier_data: *const c_void,
    out_data_size: *mut u32,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_address.is_null() || out_data_size.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        // SAFETY: `in_address` and `out_data_size` are non-null.
        let addr = unsafe { &*in_address };
        match properties::get_property_data_size(in_object_id, addr) {
            Ok(size) => {
                unsafe { *out_data_size = size };
                0
            }
            Err(status) => status,
        }
    })
}

unsafe extern "C" fn get_property_data(
    in_driver: AudioServerPlugInDriverRef,
    in_object_id: AudioObjectID,
    _in_client_process_id: libc::pid_t,
    in_address: *const AudioObjectPropertyAddress,
    in_qualifier_data_size: u32,
    in_qualifier_data: *const c_void,
    in_data_size: u32,
    out_data_size: *mut u32,
    out_data: *mut c_void,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_address.is_null() || out_data_size.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        // SAFETY: `in_address` is non-null; output buffer bounds checked inside `get_property_data`.
        unsafe {
            properties::get_property_data(
                driver,
                in_object_id,
                &*in_address,
                in_qualifier_data_size,
                in_qualifier_data,
                in_data_size,
                out_data_size,
                out_data,
            )
        }
    })
}

unsafe extern "C" fn set_property_data(
    in_driver: AudioServerPlugInDriverRef,
    in_object_id: AudioObjectID,
    _in_client_process_id: libc::pid_t,
    in_address: *const AudioObjectPropertyAddress,
    _in_qualifier_data_size: u32,
    _in_qualifier_data: *const c_void,
    in_data_size: u32,
    in_data: *const c_void,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_address.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        // SAFETY: `in_address` is non-null; `in_data` validated inside `set_property_data`.
        unsafe {
            properties::set_property_data(driver, in_object_id, &*in_address, in_data_size, in_data)
        }
    })
}

unsafe extern "C" fn start_io(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_client_id: u32,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        let _guard = match driver.io_mutex.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let current = driver.rt.io_client_count.load(Ordering::Acquire);
        if current == 0 {
            driver.rt.anchor_clock();
        }
        driver
            .rt
            .io_client_count
            .store(current.saturating_add(1), Ordering::Release);
        0
    })
}

unsafe extern "C" fn stop_io(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_client_id: u32,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        let _guard = match driver.io_mutex.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let current = driver.rt.io_client_count.load(Ordering::Acquire);
        if current > 0 {
            driver
                .rt
                .io_client_count
                .store(current - 1, Ordering::Release);
            if current == 1 {
                driver.rt.gate.close();
            }
        }
        0
    })
}

unsafe extern "C" fn get_zero_time_stamp(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_client_id: u32,
    out_sample_time: *mut f64,
    out_host_time: *mut u64,
    out_seed: *mut u64,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        if out_sample_time.is_null() || out_host_time.is_null() || out_seed.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        let (sample_time, host_time, seed) = driver.rt.get_zero_time_stamp();
        // SAFETY: all three out pointers are non-null.
        unsafe {
            *out_sample_time = sample_time;
            *out_host_time = host_time;
            *out_seed = seed;
        }
        0
    })
}

unsafe extern "C" fn will_do_io_operation(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_client_id: u32,
    in_operation_id: u32,
    out_will_do: *mut Boolean,
    out_will_do_in_place: *mut Boolean,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        if out_will_do.is_null() || out_will_do_in_place.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        let read_input = in_operation_id == kAudioServerPlugInIOOperationReadInput;
        // SAFETY: both out pointers are non-null.
        unsafe {
            *out_will_do = Boolean::from(read_input);
            *out_will_do_in_place = Boolean::from(read_input);
        }
        0
    })
}

unsafe extern "C" fn begin_io_operation(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_client_id: u32,
    _in_operation_id: u32,
    _in_io_buffer_frame_size: u32,
    _in_io_cycle_info: *const AudioServerPlugInIOCycleInfo,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        0
    })
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn do_io_operation(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    in_stream_object_id: AudioObjectID,
    in_client_id: u32,
    in_operation_id: u32,
    in_io_buffer_frame_size: u32,
    in_io_cycle_info: *const AudioServerPlugInIOCycleInfo,
    io_main_buffer: *mut c_void,
    _io_secondary_buffer: *mut c_void,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        // SAFETY: `in_driver` is null-checked.
        let Some(driver) = (unsafe { driver_ref(in_driver.cast()) }) else {
            return kAudioHardwareBadObjectError;
        };
        if in_device_object_id != OBJ_DEVICE || in_stream_object_id != OBJ_STREAM_INPUT {
            return kAudioHardwareBadObjectError;
        }
        if in_operation_id != kAudioServerPlugInIOOperationReadInput {
            return 0;
        }
        let frames = in_io_buffer_frame_size as usize;
        if frames == 0 {
            return 0;
        }
        if io_main_buffer.is_null() || in_io_cycle_info.is_null() {
            return kAudioHardwareIllegalOperationError;
        }
        // SAFETY: CoreAudio passes a writable buffer of `in_io_buffer_frame_size` mono `f32` samples.
        let out = unsafe { std::slice::from_raw_parts_mut(io_main_buffer.cast::<f32>(), frames) };
        // SAFETY: `in_io_cycle_info` is non-null and valid for the duration of this call.
        let cycle_info = unsafe { &*in_io_cycle_info };
        let cycle = Cycle {
            input_sample_time: cycle_info.mInputTime.mSampleTime as i64,
            current_sample_time: cycle_info.mCurrentTime.mSampleTime as i64,
        };
        driver.rt.do_io_read_input(in_client_id, cycle, out);
        0
    })
}

unsafe extern "C" fn end_io_operation(
    in_driver: AudioServerPlugInDriverRef,
    in_device_object_id: AudioObjectID,
    _in_client_id: u32,
    _in_operation_id: u32,
    _in_io_buffer_frame_size: u32,
    _in_io_cycle_info: *const AudioServerPlugInIOCycleInfo,
) -> OSStatus {
    guard_status(in_driver.cast(), || {
        if in_driver.is_null() || in_device_object_id != OBJ_DEVICE {
            return kAudioHardwareBadObjectError;
        }
        0
    })
}

static VTABLE: AudioServerPlugInDriverInterface = AudioServerPlugInDriverInterface {
    _reserved: null_mut(),
    QueryInterface: query_interface,
    AddRef: add_ref,
    Release: release,
    Initialize: initialize,
    CreateDevice: create_device,
    DestroyDevice: destroy_device,
    AddDeviceClient: add_device_client,
    RemoveDeviceClient: remove_device_client,
    PerformDeviceConfigurationChange: perform_device_configuration_change,
    AbortDeviceConfigurationChange: abort_device_configuration_change,
    HasProperty: has_property,
    IsPropertySettable: is_property_settable,
    GetPropertyDataSize: get_property_data_size,
    GetPropertyData: get_property_data,
    SetPropertyData: set_property_data,
    StartIO: start_io,
    StopIO: stop_io,
    GetZeroTimeStamp: get_zero_time_stamp,
    WillDoIOOperation: will_do_io_operation,
    BeginIOOperation: begin_io_operation,
    DoIOOperation: do_io_operation,
    EndIOOperation: end_io_operation,
};

#[cfg(test)]
mod tests;
