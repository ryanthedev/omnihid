//! `assert_no_alloc` checks nothing in release builds, so this allocator also counts.
use omnimic::{
    alloc_count::{Counting, heap_calls},
    losses::{Count, Losses, Peak},
};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn counting_losses_never_touches_the_heap() {
    let losses = Losses::default();
    let calls = heap_calls(|| {
        for open in [true, false] {
            losses.set_open(open);
            losses.ring_full();
            losses.add(Count::LateSends, 1);
            losses.peak(Peak::Lateness, 5);
            std::hint::black_box((losses.totals(), losses.interval()));
        }
    });
    assert_eq!(calls, Some(0));
}
