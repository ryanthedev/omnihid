//! Counts heap use per thread, so that `omnimic bench` can prove the DSP path has none.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local!(static CALLS: Cell<u64> = const { Cell::new(0) });
fn count() {
    CALLS.set(CALLS.get() + 1);
}
/// Install with `#[global_allocator]`.
pub struct Counting;
// SAFETY: every request is forwarded unchanged to the system allocator. Counting touches
// only a constant-initialized thread local without a destructor, which never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        unsafe { System.dealloc(ptr, layout) }
    }
}
/// Heap calls made by this thread while `run` ran, which it always does. `None` if
/// [`Counting`] is not installed, in which case a count of zero would prove nothing.
pub fn heap_calls(run: impl FnOnce()) -> Option<u64> {
    let before = CALLS.get();
    drop(std::hint::black_box(Box::new(1_u8)));
    let start = CALLS.get();
    let counting = start == before + 2;
    run();
    counting.then(|| CALLS.get() - start)
}
