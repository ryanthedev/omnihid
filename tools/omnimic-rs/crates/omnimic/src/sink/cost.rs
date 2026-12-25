//! The cost of a render callback when as much as possible waits for it.
use super::{EXPIRY_US, LAN, Packet, Playout, RING, Shared, age_clock_us, jitter};
use crate::{alloc_count::heap_calls, audio::backend::FakeClock};
use rtrb::RingBuffer;
use std::{sync::Arc, time::Instant};

/// Samples that a device asks for at once.
const CALLBACK: usize = 512;
const CALLBACK_NS: u64 = CALLBACK as u64 * 1_000_000_000 / 48_000;
/// Packets that arrive together after a stall: more than are kept.
const BURST: u64 = 280;
/// The same calls are made so often, and the fastest run of each counts: the others were
/// interrupted by something else.
const ROUNDS: usize = 5;

pub struct Cost {
    /// Of the slowest callback, in microseconds.
    pub worst_us: f64,
    pub callbacks: usize,
    /// Heap calls in all of them. `None` if they could not be counted.
    pub heap_calls: Option<u64>,
    /// So that a reader can tell that the expensive parts ran.
    pub caught_up_samples: u64,
    pub discarded_samples: u64,
    pub concealed_samples: u64,
}

/// Something between a voice and noise, for which every search has to look at everything.
fn sound(timestamp: u64) -> [i16; jitter::FRAME] {
    std::array::from_fn(|i| {
        let n = timestamp + i as u64;
        let noise = (n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as f64 - 2048.;
        // A pause now and then.
        let level = if n % 96_000 < 80_000 { 1. } else { 0.001 };
        (((n as f64 * 0.026).sin() * 8000. + noise) * level) as i16
    })
}

/// A stall, a burst, catching up, another stall, a sleep, and a new route.
pub fn measure() -> Cost {
    let mut fastest: Vec<f64> = Vec::new();
    let mut cost = Cost {
        worst_us: 0.,
        callbacks: 0,
        heap_calls: Some(0),
        caught_up_samples: 0,
        discarded_samples: 0,
        concealed_samples: 0,
    };
    for _ in 0..ROUNDS {
        let clock = FakeClock::default();
        clock.advance_ns(1_000_000_000);
        let (mut ring, consumer) = RingBuffer::new(RING);
        let shared = Arc::new(Shared::default());
        let mut playout = Playout::new(LAN, consumer, Arc::clone(&shared), clock.clone());
        let mut n = 0;
        let mut callback = 0;
        // Packets that arrive, and then callbacks until the next ones.
        let steady = (0..100).map(|_| (1, 1));
        let route = steady
            .clone()
            .chain([(0, 30), (BURST, 700), (BURST, 1), (BURST, 100), (0, 250)])
            .chain(steady);
        for route_gen in [2, 4] {
            shared.raise(route_gen, true);
            for (packets, callbacks) in route.clone() {
                for _ in 0..packets {
                    let now = age_clock_us(&clock);
                    let packet = Packet {
                        route_gen,
                        timestamp: n * jitter::FRAME as u64,
                        arrival_us: now,
                        read_us: now,
                        samples: sound(n * jitter::FRAME as u64),
                    };
                    assert!(ring.push(packet).is_ok(), "the ring holds a whole burst");
                    n += 1;
                }
                for _ in 0..callbacks {
                    clock.advance_ns(CALLBACK_NS);
                    let mut out = [0.; CALLBACK];
                    let mut us = 0.;
                    let calls = heap_calls(|| {
                        let start = Instant::now();
                        playout.pull_now(std::hint::black_box(&mut out));
                        us = start.elapsed().as_nanos() as f64 / 1000.;
                    });
                    cost.heap_calls = cost.heap_calls.zip(calls).map(|(a, b)| a + b);
                    match fastest.get_mut(callback) {
                        Some(least) => *least = us.min(*least),
                        None => fastest.push(us),
                    }
                    callback += 1;
                }
            }
            clock.sleep_ns(EXPIRY_US * 1000);
        }
        cost.caught_up_samples = playout.buffer.caught_up_samples;
        cost.discarded_samples = playout.buffer.discarded_samples;
        cost.concealed_samples = playout.buffer.concealed_samples;
    }
    cost.callbacks = fastest.len();
    cost.worst_us = fastest.into_iter().fold(0., f64::max);
    cost
}
