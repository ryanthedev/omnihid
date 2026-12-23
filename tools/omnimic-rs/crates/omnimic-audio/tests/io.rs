//! Callback bodies exercised as plain functions, with allocation counting.
use omnimic_audio::{
    backend::PullSource,
    capture::{BufferRef, CaptureIo, capture_channel},
    playback::{BufferMut, PlaybackIo, ring_source},
};
use omnimic_dsp::{BLOCK, FrameFlags};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::atomic::Ordering,
};

thread_local!(static ALLOCATIONS: Cell<u64> = const { Cell::new(0) });
/// `assert_no_alloc` is inert in release builds, so count in every profile.
struct Counting;
// SAFETY: every call is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        // SAFETY: the caller upholds the contract for `layout`.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;
fn no_alloc<T>(body: impl FnOnce() -> T) -> T {
    let before = ALLOCATIONS.with(Cell::get);
    let result = assert_no_alloc::assert_no_alloc(body);
    assert_eq!(ALLOCATIONS.with(Cell::get), before, "allocated");
    result
}
fn feed(io: &mut CaptureIo, data: &[f32], channels: usize, host_ns: u64) {
    io.capture(&[BufferRef { data, channels }], host_ns);
}
fn ramp(count: usize, start: usize) -> Vec<f32> {
    (start..start + count).map(|n| n as f32).collect()
}

#[test]
fn the_counter_sees_allocations() {
    let before = ALLOCATIONS.with(Cell::get);
    drop(std::hint::black_box(Box::new(1_u8)));
    assert!(ALLOCATIONS.with(Cell::get) > before);
}

#[test]
fn odd_callback_sizes_reassemble_exactly() {
    let (mut io, mut reader, shared) = capture_channel();
    let (mut sent, mut got, mut size) = (0, 0, 1);
    while sent < 40 * BLOCK {
        let host = 1 + sent as u64 * 1_000_000_000 / 48_000;
        feed(&mut io, &ramp(size, sent), 1, host);
        sent += size;
        size = size * 7 % 1021 + 1;
        while let Some(frame) = reader.read(0) {
            assert_eq!(frame.pcm.as_slice(), ramp(BLOCK, got));
            let expected = 1 + got as u64 * 1_000_000_000 / 48_000;
            assert!(frame.host_ns.abs_diff(expected) <= 1);
            assert_eq!(frame.flags, FrameFlags::NONE);
            assert_eq!(frame.seq, (got / BLOCK) as u64);
            got += BLOCK;
        }
    }
    assert_eq!(got, sent / BLOCK * BLOCK);
    assert_eq!(shared.overruns(), 0);
}

#[test]
fn interleaved_input_uses_the_first_channel() {
    let (mut io, mut reader, _) = capture_channel();
    let stereo: Vec<f32> = (0..BLOCK).flat_map(|n| [n as f32, -9.]).collect();
    io.capture(
        &[
            BufferRef {
                data: &[],
                channels: 0,
            },
            BufferRef {
                data: &stereo,
                channels: 2,
            },
        ],
        1,
    );
    assert_eq!(
        reader.read(0).expect("frame").pcm.as_slice(),
        ramp(BLOCK, 0)
    );
}

#[test]
fn overrun_drops_whole_frames_and_marks_the_gap() {
    let (mut io, mut reader, shared) = capture_channel();
    for n in 0..40 {
        feed(&mut io, &ramp(BLOCK, n * BLOCK), 1, 1);
    }
    assert_eq!(shared.overruns(), 8);
    for _ in 0..32 {
        assert_eq!(reader.read(0).expect("frame").flags, FrameFlags::NONE);
    }
    assert!(reader.read(0).is_none());
    feed(&mut io, &ramp(BLOCK, 40 * BLOCK), 1, 1);
    let frame = reader.read(0).expect("frame");
    assert!(frame.flags.contains(FrameFlags::DISCONTINUITY));
    assert_eq!(frame.pcm.as_slice(), ramp(BLOCK, 40 * BLOCK));
}

#[test]
fn route_and_stream_fences_leak_nothing() {
    let (mut io, mut reader, shared) = capture_channel();
    feed(&mut io, &[1.; 1000], 1, 1);
    shared.set_route_gen(5, 1);
    assert!(reader.read(0).is_none());
    // The 40 samples left from the old route must not lead the new frame.
    feed(&mut io, &[2.; BLOCK], 1, 1);
    let frame = reader.read(0).expect("frame");
    assert_eq!((frame.route_gen, frame.pcm), (5, [2.; BLOCK]));
    assert!(frame.flags.contains(FrameFlags::DISCONTINUITY));

    feed(&mut io, &[3.; 1000], 1, 1);
    io.begin_epoch();
    feed(&mut io, &[4.; BLOCK], 1, 1);
    let frame = reader.read(0).expect("frame");
    assert_eq!(frame.pcm, [4.; BLOCK]);
    assert!(frame.flags.contains(FrameFlags::DISCONTINUITY));
}

/// A callback that runs after a route change can still deliver audio from before it.
#[test]
fn delayed_callbacks_cannot_carry_audio_into_a_new_route() {
    const MS: u64 = 1_000_000;
    let (mut io, mut reader, shared) = capture_channel();
    shared.set_route_gen(1, 0);
    feed(&mut io, &[1.; 100], 1, 90 * MS);
    shared.set_route_gen(2, 100 * MS);

    // Captured entirely before the change, but delivered only now.
    feed(&mut io, &[1.; 2 * BLOCK], 1, 80 * MS);
    assert!(reader.read(0).is_none());
    // Crosses the change: 96 samples, or 2 ms, are too old.
    let mut crossing = [2.; 96 + BLOCK];
    crossing[..96].fill(1.);
    feed(&mut io, &crossing, 1, 98 * MS);
    let frame = reader.read(0).expect("frame");
    assert_eq!((frame.route_gen, frame.pcm), (2, [2.; BLOCK]));
    assert_eq!(frame.host_ns, 100 * MS);
    assert!(frame.flags.contains(FrameFlags::DISCONTINUITY));
    assert!(reader.read(0).is_none());

    // Repeating the generation, as every DSP pass does, must not move the cutoff.
    shared.set_route_gen(2, 500 * MS);
    feed(&mut io, &[3.; BLOCK], 1, 110 * MS);
    assert_eq!(reader.read(0).expect("frame").pcm, [3.; BLOCK]);

    // A cutoff between two samples excludes the earlier one.
    shared.set_route_gen(3, 600 * MS + 1);
    let mut late = [4.; 1 + BLOCK];
    late[0] = 1.;
    feed(&mut io, &late, 1, 600 * MS);
    let frame = reader.read(0).expect("frame");
    assert_eq!(frame.pcm, [4.; BLOCK]);
    assert!(frame.host_ns > 600 * MS);
}

#[test]
fn render_expands_mono_to_all_channels() {
    let (mut tx, source, underruns) = ring_source(4096);
    let (mut io, shared) = PlaybackIo::new(Box::new(source));
    for sample in ramp(1000, 1) {
        tx.push(sample).expect("space");
    }
    let (mut stereo, mut triple) = (vec![9.; 2200], vec![9.; 3300]);
    io.render(&mut [
        BufferMut {
            data: &mut stereo,
            channels: 2,
        },
        BufferMut {
            data: &mut triple,
            channels: 3,
        },
    ]);
    for n in 0..1100 {
        let expected = if n < 1000 { (n + 1) as f32 } else { 0. };
        assert_eq!(stereo[n * 2..n * 2 + 2], [expected; 2]);
        assert_eq!(triple[n * 3..n * 3 + 3], [expected; 3]);
    }
    assert_eq!(underruns.load(Ordering::Relaxed), 100);
    assert_eq!((shared.samples(), shared.callbacks()), (1100, 1));
}

struct Constant(f32);
impl PullSource for Constant {
    fn pull(&mut self, out: &mut [f32]) {
        out.fill(self.0);
    }
}
#[test]
fn render_tap_measures_output_and_blocks_non_finite() {
    for (input, expected) in [(0.25, 0.25), (f32::NAN, 0.), (f32::INFINITY, 0.)] {
        let (mut io, shared) = PlaybackIo::new(Box::new(Constant(input)));
        let mut out = [9.; 2 * BLOCK];
        for _ in 0..200 {
            io.render(&mut [BufferMut {
                data: &mut out,
                channels: 2,
            }]);
        }
        assert_eq!(out, [expected; 2 * BLOCK]);
        assert!((shared.meter().snapshot().rms - expected).abs() < 1e-3);
    }
}

#[test]
fn callbacks_and_reader_never_allocate() {
    let (mut io, mut reader, _) = capture_channel();
    let (mut tx, source, _) = ring_source(4096);
    let (mut render, _) = PlaybackIo::new(Box::new(source));
    let mut out = [0.; 1024];
    let input = [0.1; 512];
    no_alloc(|| {
        for n in 0..200_u64 {
            feed(&mut io, &input, 1, 1 + n);
            if n % 50 == 0 {
                io.begin_epoch();
            }
            while let Some(frame) = reader.read(n * 10_000_000) {
                for sample in frame.pcm {
                    let _ = tx.push(sample);
                }
            }
            render.render(&mut [BufferMut {
                data: &mut out,
                channels: 2,
            }]);
        }
    });
}
