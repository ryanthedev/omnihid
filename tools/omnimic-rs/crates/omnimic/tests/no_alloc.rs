//! `assert_no_alloc` checks nothing in release builds, so this allocator also counts.
use omnimic::{
    alloc_count::{Counting, heap_calls},
    losses::{Count, Losses, Peak},
    sink::cost,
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
/// With a full backlog, while catching up, in gaps, and after a sleep and a new route.
#[test]
fn playback_never_touches_the_heap_and_is_quick() {
    let cost = cost::measure();
    assert_eq!(cost.heap_calls, Some(0));
    for samples in [
        cost.caught_up_samples,
        cost.discarded_samples,
        cost.concealed_samples,
    ] {
        assert!(samples > 0);
    }
    println!(
        "slowest of {} callbacks: {:.0} us",
        cost.callbacks, cost.worst_us
    );
    // A device wants its samples every 5 to 11 ms.
    assert!(
        cfg!(debug_assertions) || cost.worst_us < 1000.,
        "{:.0} us",
        cost.worst_us
    );
}
