//! Realtime allocation-freedom tests for `GetZeroTimeStamp` and `DoIOOperation`.
use objc2_core_audio::{
    AudioObjectPropertyAddress, kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
};
use objc2_core_audio_types::AudioTimeStamp;
use objc2_core_foundation::{CFString, CFUUID};
use omnimic_driver::{
    OmniMic_Create,
    ffi::{
        AUDIO_SERVER_PLUGIN_TYPE_UUID, AudioServerPlugInDriverRef, AudioServerPlugInIOCycleInfo,
        CFStringRef, array_to_uuid_bytes, kAudioServerPlugInIOOperationReadInput,
    },
    set_producer_uid_for_test,
};
use omnimic_ring::{PROP_RING_SELECTOR, RingWriter};
use std::{
    alloc::{GlobalAlloc, Layout},
    cell::Cell,
    mem::{MaybeUninit, size_of},
    ptr::{null, null_mut},
};

#[cfg(debug_assertions)]
const INNER: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;
#[cfg(not(debug_assertions))]
const INNER: std::alloc::System = std::alloc::System;

thread_local!(static ALLOC_CALLS: Cell<usize> = const { Cell::new(0) });

struct CountingAlloc;

// SAFETY: forwards every allocation call unchanged to `INNER`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.set(ALLOC_CALLS.get() + 1);
        unsafe { INNER.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOC_CALLS.set(ALLOC_CALLS.get() + 1);
        unsafe { INNER.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn no_alloc(run: impl FnOnce()) {
    let before = ALLOC_CALLS.get();
    assert_no_alloc::assert_no_alloc(run);
    assert_eq!(
        ALLOC_CALLS.get(),
        before,
        "unexpected allocation on RT path"
    );
}

fn make_cycle(input_sample: i64, current_sample: i64) -> AudioServerPlugInIOCycleInfo {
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

#[test]
fn get_zero_timestamp_and_do_io_never_allocate() {
    let uuid = CFUUID::from_uuid_bytes(None, array_to_uuid_bytes(AUDIO_SERVER_PLUGIN_TYPE_UUID))
        .expect("valid UUID");
    let raw = unsafe { OmniMic_Create(null(), &raw const *uuid) };
    assert!(!raw.is_null());
    let driver: AudioServerPlugInDriverRef = raw.cast();
    let vt = unsafe { &**driver };

    // Integration tests compile the crate without `#[cfg(test)]`, so set UID explicitly.
    unsafe { set_producer_uid_for_test(driver, libc::geteuid()) };

    assert_eq!(unsafe { (vt.Initialize)(driver, null()) }, 0);
    assert_eq!(unsafe { (vt.StartIO)(driver, 2, 1) }, 0);

    // Attach a real POSIX shm ring before entering the RT no-alloc region.
    let mut writer = RingWriter::create().expect("create shm ring");
    writer.set_fence(1, true);
    let block = [0.25f32; 480];
    writer.write_samples(&block, u64::MAX / 2);

    let ring_name = CFString::from_str(writer.name());
    let ring_ptr: CFStringRef = &raw const *ring_name;
    let omrg = AudioObjectPropertyAddress {
        mSelector: PROP_RING_SELECTOR,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    assert_eq!(
        unsafe {
            (vt.SetPropertyData)(
                driver,
                2,
                0,
                &raw const omrg,
                0,
                null(),
                size_of::<CFStringRef>() as u32,
                (&raw const ring_ptr).cast(),
            )
        },
        0
    );

    let mut out = [0.0f32; 480];
    no_alloc(|| {
        for step in 0..100i64 {
            let (mut st, mut ht, mut seed) = (0.0f64, 0u64, 0u64);
            let zts = unsafe {
                (vt.GetZeroTimeStamp)(driver, 2, 1, &raw mut st, &raw mut ht, &raw mut seed)
            };
            assert_eq!(zts, 0);

            let info = make_cycle(step * 480, (step + 1) * 480);
            let io = unsafe {
                (vt.DoIOOperation)(
                    driver,
                    2,
                    3,
                    1,
                    kAudioServerPlugInIOOperationReadInput,
                    480,
                    &raw const info,
                    out.as_mut_ptr().cast(),
                    null_mut(),
                )
            };
            assert_eq!(io, 0);
        }
    });

    assert_eq!(unsafe { (vt.StopIO)(driver, 2, 1) }, 0);
    assert_eq!(unsafe { (vt.Release)(driver.cast()) }, 0);
}
