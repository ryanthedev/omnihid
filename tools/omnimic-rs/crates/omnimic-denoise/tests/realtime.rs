//! `assert_no_alloc` checks nothing in release builds, so this allocator also counts.
use omnimic_denoise::*;
use omnimic_dsp::{BLOCK, processor::AudioProcessor};
use std::{
    alloc::{GlobalAlloc, Layout},
    cell::Cell,
};

#[cfg(debug_assertions)]
const INNER: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;
#[cfg(not(debug_assertions))]
const INNER: std::alloc::System = std::alloc::System;

thread_local!(static CALLS: Cell<usize> = const { Cell::new(0) });
struct Counting;
// SAFETY: every request is forwarded unchanged to a valid allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.set(CALLS.get() + 1);
        unsafe { INNER.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        CALLS.set(CALLS.get() + 1);
        unsafe { INNER.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn no_alloc(run: impl FnOnce()) {
    let before = CALLS.get();
    assert_no_alloc::assert_no_alloc(run);
    assert_eq!(CALLS.get(), before);
}

#[test]
fn all_modes_are_realtime_safe() {
    for kind in [DenoiserKind::Off, DenoiserKind::Rnnoise, DenoiserKind::Dfn3] {
        let mut processor = Denoiser::new(DenoiserConfig {
            kind,
            ..Default::default()
        })
        .unwrap();
        // Pace the worker outside the guard so the wet path is exercised
        // before the burst below forces deadline misses.
        for _ in 0..8 {
            let mut hop = [0.25; BLOCK];
            hop[0] = f32::NEG_INFINITY;
            hop[1] = f32::NAN;
            no_alloc(|| processor.process(&mut hop));
            assert!(hop.iter().all(|x| x.is_finite()));
            if let Denoiser::Dfn3(worker) = &processor {
                worker.wait_offline().unwrap();
            }
        }
        let metrics = processor.metrics();
        assert!(!metrics.faulted);
        if kind != DenoiserKind::Off {
            assert_eq!(metrics.infer_us_ring.len(), 8);
        }
        no_alloc(|| {
            for n in 0..24 {
                let mut input = [0.4; BLOCK];
                input[0] = f32::NAN;
                input[1] = f32::INFINITY;
                processor.process(&mut input);
                assert!(input.iter().all(|x| x.is_finite()));
                if n % 4 == 0 {
                    processor.reset();
                }
            }
        });
    }
}
