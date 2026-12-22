//! `assert_no_alloc` checks nothing in release builds, so this allocator also counts.
use omnimic_dsp::{
    BLOCK, Frame,
    dither::Dither,
    fade::{Fader, crossfade},
    frozen::FrozenDetector,
    meter::Meter,
    pipeline::{Pipeline, Settings},
    resample::Resampler,
};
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
fn the_counter_works() {
    let before = CALLS.get();
    drop(std::hint::black_box(Box::new(1)));
    assert_eq!(CALLS.get(), before + 2);
}
#[test]
fn processing_never_allocates() {
    let mut pipeline = Pipeline::new(Settings {
        gain_db: 18.,
        hpf_hz: 80.,
        limiter_ceiling_dbfs: -1.,
    });
    let mut frame = Frame::default();
    let (mut dither, mut fader) = (Dither::new(1), Fader::new(true));
    let (meter, mut pcm16) = (Meter::new(), [0i16; BLOCK]);
    no_alloc(|| {
        // Long enough to pass a limiter re-sum.
        for n in 0..150u32 {
            for x in &mut frame.pcm {
                *x = dither.next_lsb() as f32;
            }
            frame.route_gen = n / 50;
            pipeline.process_frame(&mut frame);
            pipeline.configure(Settings {
                gain_db: f64::from(n % 7),
                ..Settings::default()
            });
            fader.fade_out();
            fader.process(&mut frame.pcm);
            crossfade(&[0.1; BLOCK], &mut frame.pcm);
            meter.update(&frame.pcm, pipeline.limiter().is_active());
            dither.process(&frame.pcm, &mut pcm16);
        }
        assert!(meter.snapshot().peak > 0.);
    });
}
#[test]
fn watchdog_never_allocates() {
    let mut detector = FrozenDetector::new();
    no_alloc(|| {
        let mut fired = false;
        for n in 0..300_000u32 {
            fired |= detector.push((n % 1_000) as f32).is_some();
        }
        assert!(fired);
        detector.reset();
        for _ in 0..96_000 {
            detector.push(0.);
        }
        assert!(detector.dead_input());
    });
}
#[test]
fn resampler_never_allocates() {
    let mut resampler = Resampler::new();
    let drift = resampler.drift();
    let mut output = [0.; BLOCK];
    no_alloc(|| {
        for n in 0..1_000 {
            drift.set_ppm(f64::from(n) - 500.);
            resampler.process(&[0.5; BLOCK], &mut output);
        }
    });
}
