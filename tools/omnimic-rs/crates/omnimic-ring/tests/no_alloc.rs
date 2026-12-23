//! `assert_no_alloc` checks nothing in release builds, so this allocator also counts.
mod common;
use common::Rig;
use omnimic_ring::*;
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
        // SAFETY: the caller upholds the contract for `layout`.
        unsafe { INNER.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        CALLS.set(CALLS.get() + 1);
        // SAFETY: `ptr` came from `INNER.alloc` with this layout.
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
fn read_cycle_never_allocates() {
    let mut rig = Rig::new();
    let client = Client::new();
    let block = [0.5; 480];
    let mut out = [0.; 480];
    let (mut heard, mut silent) = (false, false);
    no_alloc(|| {
        for step in 0..200_u32 {
            // Pass through every kind of closing.
            match step {
                40 => rig.writer.set_fence(2, false),
                50 => rig.writer.set_fence(3, true),
                80 => rig.slept_ns += 230_000_000,
                110 => rig.awake_ns += 300_000_000,
                _ => {}
            }
            rig.pass(480);
            if step != 140 {
                rig.write(&block);
            }
            let ring = (step != 170).then_some(&rig.reader);
            let cycle = Cycle {
                input_sample_time: rig.device - 480,
                current_sample_time: rig.device,
            };
            rig.gate
                .read_cycle(&client, ring, cycle, &rig.now(), &mut out);
            heard |= out == block;
            silent |= heard && out == [0.; 480];
        }
    });
    assert!(heard && silent);
    assert!(rig.gate.closes() >= 3, "{}", rig.gate.closes());
}
