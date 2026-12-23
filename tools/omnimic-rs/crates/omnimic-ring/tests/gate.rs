//! The gate on a scripted clock.
mod common;
use common::*;
use omnimic_ring::*;
use proptest::prelude::*;

/// A different value at every position within a ring, never zero.
fn ramp(position: u64) -> f32 {
    (position % 100_003 + 1) as f32 / 200_000.
}
fn half(_: u64) -> f32 {
    0.5
}

#[test]
fn opens_with_silence_then_a_linear_fade_then_exact_samples() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.run(480, ramp);
    assert!(is_silent(&rig.read(&client, 480)));
    assert!(rig.gate.is_open());
    assert_eq!((rig.gate.closes(), rig.gate.reopens()), (0, 1));
    let mut heard = Vec::new();
    for _ in 0..10 {
        rig.run(480, ramp);
        heard.extend(rig.read(&client, 480));
    }
    // The gate opened at position 480, which plays 960 samples later.
    assert!(is_silent(&heard[..960]));
    for (n, x) in heard[960..].iter().enumerate() {
        let full = ramp(480 + n as u64);
        let expected = full * (n as f32 / 96.).min(1.);
        assert_eq!(*x, expected, "{n}");
    }
}

#[test]
fn heartbeat_expires_at_exactly_250_ms() {
    for (age_ns, plays) in [
        (249_999_000, true),
        (249_999_999, true),
        (250_000_000, false),
    ] {
        let mut rig = Rig::new();
        let client = Client::new();
        rig.settle(&client, 480, half);
        // More time passes than samples, so only the heartbeat can close the gate.
        rig.device += 480;
        rig.awake_ns += age_ns;
        let out = rig.read(&client, 480);
        assert_eq!(rig.gate.is_open(), plays, "{age_ns}");
        if plays {
            assert_eq!(out, [0.5; 480]);
        } else {
            assert_release(&out, 0.5);
            assert_eq!(rig.gate.closes(), 1);
            // Stays closed until the producer is back.
            rig.device += 480;
            assert!(is_silent(&rig.read(&client, 480)));
            assert_eq!((rig.gate.closes(), rig.gate.reopens()), (1, 1));
        }
    }
}

#[test]
fn a_short_sleep_closes_the_gate_and_drops_older_audio() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.settle(&client, 480, half);
    // The heartbeat is still fresh, so this tests the sleep alone.
    rig.slept_ns += 230_000_000;
    rig.device += 480;
    assert!(rig.reader.is_fresh(rig.now().continuous_ns()));
    assert_release(&rig.read(&client, 480), 0.5);
    assert!(!rig.gate.is_open());
    let woke = rig.writer.write_pos();
    // Afterwards only newer audio is heard.
    let sample = |p| if p < woke { 0.5 } else { -0.25 };
    let mut heard = Vec::new();
    for _ in 0..8 {
        rig.run(480, sample);
        heard.extend(rig.read(&client, 480));
    }
    assert!(rig.gate.is_open());
    assert!(heard.iter().all(|x| *x <= 0.));
    assert_eq!(heard.last(), Some(&-0.25));
    assert_eq!((rig.gate.closes(), rig.gate.reopens()), (1, 2));
}

#[test]
fn a_mute_silences_and_the_next_fence_hides_older_audio() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.settle(&client, 480, half);
    rig.writer.set_fence(2, false);
    rig.run(480, half);
    assert_release(&rig.read(&client, 480), 0.5);
    for _ in 0..5 {
        rig.run(480, half);
        assert!(is_silent(&rig.read(&client, 480)));
    }
    // Written while muted, so never heard.
    rig.writer.set_fence(3, true);
    let mut heard = Vec::new();
    for _ in 0..8 {
        rig.run(480, |_| -0.25);
        heard.extend(rig.read(&client, 480));
    }
    assert!(heard.iter().all(|x| *x <= 0.));
    assert_eq!(heard.last(), Some(&-0.25));
}

#[test]
fn a_fence_while_open_is_exact_to_the_sample() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.settle(&client, 480, half);
    rig.writer.set_fence(2, true);
    let mut heard = Vec::new();
    for _ in 0..6 {
        rig.run(480, |_| -0.25);
        heard.extend(rig.read(&client, 480));
    }
    // The 960 samples before the fence were not played yet, and are skipped. The first
    // cycle after it advanced playback by one block.
    let start = 960;
    assert!(is_silent(&heard[..start]));
    for (n, x) in heard[start..].iter().enumerate() {
        assert_eq!(
            *x,
            if n == 0 {
                0.
            } else {
                -0.25 * (n as f32 / 96.).min(1.)
            }
        );
    }
    assert_eq!(rig.gate.closes(), 0);
}

#[test]
fn clients_with_different_buffers_hear_the_same() {
    // Every change happens where the buffers of both clients start.
    let mut rig = Rig::new();
    let (small, large) = (Client::new(), Client::new());
    let mut heard = (Vec::new(), Vec::new());
    for step in 0..40 {
        match step {
            12 => rig.writer.set_fence(2, false),
            20 => rig.writer.set_fence(3, true),
            30 => rig.slept_ns += 5_000_000,
            _ => {}
        }
        // Reading 1024 samples back in time leaves both the same total delay.
        rig.run(1024, ramp);
        for part in (0..4).rev() {
            heard.0.extend(rig.read_at(&small, 256, part * 256));
        }
        heard.1.extend(rig.read(&large, 1024));
        if step == 0 {
            assert!(rig.gate.is_open());
        }
    }
    let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    assert_eq!(bits(&heard.0), bits(&heard.1));
    assert!(!is_silent(&heard.1[39 * 1024..]));
    // Two clients saw both interruptions, but each counts once.
    assert_eq!((rig.gate.closes(), rig.gate.reopens()), (2, 3));
}

#[test]
fn interleaved_clients_never_disturb_a_steady_stream() {
    let mut rig = Rig::new();
    let (small, large) = (Client::new(), Client::new());
    let (mut last_small, mut last_large) = (Vec::new(), Vec::new());
    for step in 1..=800 {
        rig.run(256, ramp);
        last_small.extend(rig.read(&small, 256));
        if step % 4 == 0 {
            last_large = rig.read(&large, 1024);
            assert_eq!(last_small, last_large, "{step}");
            last_small.clear();
        }
    }
    assert!(!is_silent(&last_large));
    assert_eq!((rig.gate.closes(), rig.gate.reopens()), (0, 1));
}

#[test]
fn each_client_falls_from_its_own_last_sample() {
    let mut rig = Rig::new();
    let (small, large) = (Client::new(), Client::new());
    for _ in 0..12 {
        rig.run(1024, ramp);
        rig.read_at(&small, 256, 768);
        rig.read(&large, 1024);
    }
    let last_large = rig.read(&large, 1024)[1023];
    let last_small = rig.read_at(&small, 256, 768)[255];
    assert_ne!(last_small, last_large);
    rig.writer.set_fence(2, false);
    rig.run(1024, ramp);
    assert_release(&rig.read_at(&small, 256, 768), last_small);
    assert_release(&rig.read(&large, 1024), last_large);
    assert_eq!(rig.gate.closes(), 1);
}

#[test]
fn a_release_continues_across_tiny_buffers() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.settle(&client, 480, half);
    // The gate opens again during the release, which must not cut it short.
    rig.slept_ns += 5_000_000;
    let mut heard = Vec::new();
    for _ in 0..20 {
        rig.run(10, half);
        heard.extend(rig.read(&client, 10));
    }
    assert!(rig.gate.is_open());
    assert_release(&heard, 0.5);
}

#[test]
fn client_missing_close_and_reopen_does_not_add_expired_release_to_live_audio() {
    let mut rig = Rig::new();
    let (active_client, absent_client) = (Client::new(), Client::new());

    // Both clients settle on epoch 1 at +0.5.
    for _ in 0..6 {
        rig.run(480, half);
        assert_eq!(rig.read(&active_client, 480).len(), 480);
        assert_eq!(rig.read(&absent_client, 480).len(), 480);
    }
    rig.run(480, half);
    assert_eq!(rig.read(&active_client, 480), [0.5; 480]);
    assert_eq!(rig.read(&absent_client, 480), [0.5; 480]);

    // `absent_client` stops polling while `active_client` drives a close and reopen
    // and settles well past the 960-sample delay and 96-sample fade-in at -0.25.
    rig.writer.set_fence(2, false);
    rig.run(480, half);
    assert_release(&rig.read(&active_client, 480), 0.5);
    assert!(!rig.gate.is_open());

    rig.writer.set_fence(3, true);
    for _ in 0..8 {
        rig.run(480, |_| -0.25);
        rig.read(&active_client, 480);
    }
    rig.run(480, |_| -0.25);
    let live = rig.read(&active_client, 480);
    assert_eq!(live, [-0.25; 480]);

    // `absent_client` returns after missing the entire close/reopen interval.
    // Its release from +0.5 expired long ago and must not be added onto -0.25.
    let resumed = rig.read(&absent_client, 480);
    assert_eq!(resumed, [-0.25; 480]);
    assert_eq!((rig.gate.closes(), rig.gate.reopens()), (1, 2));
}

#[test]
fn partial_release_expires_when_client_misses_reopen_interval() {
    let mut rig = Rig::new();
    let (active_client, absent_client) = (Client::new(), Client::new());

    for _ in 0..6 {
        rig.run(480, half);
        rig.read(&active_client, 480);
        rig.read(&absent_client, 480);
    }
    rig.run(480, half);
    assert_eq!(rig.read(&active_client, 480), [0.5; 480]);
    assert_eq!(rig.read(&absent_client, 480), [0.5; 480]);

    // Close the gate; `absent_client` reads only 20 silent samples (leaving 76 samples
    // of release pending), then misses the reopen and live audio.
    rig.writer.set_fence(2, false);
    rig.run(20, half);
    let partial = rig.read(&absent_client, 20);
    assert!(partial[0] > 0.49 && partial[19] > 0.39);
    rig.read(&active_client, 20);

    rig.writer.set_fence(3, true);
    for _ in 0..8 {
        rig.run(480, |_| -0.25);
        rig.read(&active_client, 480);
    }
    rig.run(480, |_| -0.25);
    assert_eq!(rig.read(&active_client, 480), [-0.25; 480]);

    // Returning client's leftover release has expired and must not be added to live audio.
    assert_eq!(rig.read(&absent_client, 480), [-0.25; 480]);
}

#[test]
fn an_underrun_or_excessive_lag_closes_the_gate() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.settle(&client, 480, half);
    // Playback is 960 behind, so exactly two more blocks are left.
    for _ in 0..2 {
        rig.pass(480);
        assert_eq!(rig.read(&client, 480), [0.5; 480]);
    }
    rig.pass(480);
    assert_release(&rig.read(&client, 480), 0.5);
    assert_eq!(rig.gate.closes(), 1);

    for (extra, closes) in [(MAX_LAG - 960, 0), (MAX_LAG - 959, 1)] {
        let mut rig = Rig::new();
        rig.settle(&client, 480, half);
        rig.write(&vec![0.5; extra as usize]);
        rig.pass(0);
        rig.read_at(&client, 480, 0);
        assert_eq!(rig.gate.closes(), closes, "{extra}");
    }
}

#[test]
fn detaching_or_replacing_the_ring_closes_the_gate() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.settle(&client, 480, half);
    let (mut writer, reader) = heap_ring_for_test(8);
    writer.set_fence(1, true);
    writer.write_samples(&vec![1.; 9000], rig.now().continuous_ns());
    // Same positions, but another session.
    writer.write_samples(&[], rig.now().continuous_ns());
    rig.reader = reader;
    rig.pass(480);
    assert_release(&rig.read(&client, 480), 0.5);
    assert_eq!(rig.gate.closes(), 1);

    let mut rig = Rig::new();
    rig.settle(&client, 480, half);
    let cycle = Cycle {
        input_sample_time: rig.device,
        current_sample_time: rig.device + 480,
    };
    let mut out = [1.; 480];
    rig.gate
        .read_cycle(&client, None, cycle, &rig.now(), &mut out);
    assert_release(&out, 0.5);
    assert_eq!(rig.gate.closes(), 1);
}

#[test]
fn an_explicit_close_counts_once() {
    let mut rig = Rig::new();
    let client = Client::new();
    rig.gate.close();
    assert_eq!(rig.gate.closes(), 0);
    rig.settle(&client, 480, half);
    rig.gate.close();
    rig.gate.close();
    assert_eq!(rig.gate.closes(), 1);
    client.reset();
    rig.run(480, half);
    assert!(is_silent(&rig.read(&client, 480)));
}

#[test]
fn non_finite_samples_become_silence() {
    let mut rig = Rig::new();
    let client = Client::new();
    let sample = |p: u64| match p % 4 {
        0 => f32::NAN,
        1 => f32::INFINITY,
        2 => f32::NEG_INFINITY,
        _ => 0.5,
    };
    rig.settle(&client, 480, sample);
    rig.run(480, sample);
    let out = rig.read(&client, 480);
    let count = |value: f32| out.iter().filter(|x| **x == value).count();
    assert_eq!((count(0.), count(0.5)), (360, 120));
}

#[test]
fn a_box_is_validated_like_shared_memory() {
    assert!(RingReader::from_box_for_test(Box::new(Ring::new(1))).is_ok());
    type Damage = fn(&mut RingHeader);
    let damages: [(&str, Damage); 6] = [
        ("magic", |h| h.magic += 1),
        ("version", |h| h.version += 1),
        ("header_bytes", |h| h.header_bytes = 64),
        ("sample_rate", |h| h.sample_rate = 44_100),
        ("channels", |h| h.channels = 2),
        ("capacity", |h| h.capacity *= 2),
    ];
    for (field, damage) in damages {
        let mut ring = Box::new(Ring::new(1));
        damage(&mut ring.header);
        let error = RingReader::from_box_for_test(ring).err();
        assert!(matches!(error, Some(RingError::Header(f)) if f == field));
    }
}

/// Exact in an `f32`, and so large that no faded value reaches it.
const STEADY: f32 = 8_000_000.;
/// Repeats much later than the ring, so an overwritten sample never fits.
fn counter(position: u32) -> f32 {
    STEADY + (position % 50_000) as f32
}

#[test]
fn concurrent_clients_never_hear_torn_or_reordered_audio() {
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    let Rig {
        mut writer,
        reader,
        gate,
        ..
    } = Rig::new();
    let (device, done) = (AtomicI64::new(0), AtomicBool::new(false));
    let now = Moment::from_readings(1, 1, 1);
    std::thread::scope(|scope| {
        for frames in [64_usize, 256, 1024] {
            let (gate, reader, device, done) = (&gate, &reader, &device, &done);
            scope.spawn(move || {
                let client = Client::new();
                let mut out = vec![0.; frames];
                let mut checked = 0_usize;
                while !done.load(Ordering::Relaxed) {
                    let current = device.load(Ordering::Acquire);
                    let cycle = Cycle {
                        input_sample_time: current - frames as i64,
                        current_sample_time: current,
                    };
                    client.reset();
                    gate.read_cycle(&client, Some(reader), cycle, &now, &mut out);
                    let first = out.iter().position(|x| *x >= STEADY).unwrap_or(frames);
                    let steady = &out[first..];
                    for w in steady.windows(2) {
                        let next = if w[0] == counter(49_999) {
                            STEADY
                        } else {
                            w[0] + 1.
                        };
                        assert_eq!(w[1], next, "{frames} frames from {}", steady[0]);
                    }
                    checked += steady.len().saturating_sub(1);
                }
                assert!(checked > 0, "{frames} frames never heard anything");
            });
        }
        let mut position = 0;
        while position < 5000 * 480 {
            let block: Vec<f32> = (position..position + 480).map(counter).collect();
            writer.write_samples(&block, 1);
            position += 480;
            device.fetch_add(480, Ordering::Release);
            // Much faster than real time, but slow enough for the readers to keep up.
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
        done.store(true, Ordering::Relaxed);
    });
    assert!(gate.closes() <= gate.reopens());
    assert!(gate.reopens() <= gate.closes() + 1);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Any mix of sizes plays every position once and in order, across many wraps.
    #[test]
    fn any_buffer_sizes_replay_the_stream(
        sizes in proptest::collection::vec(1_usize..900, 60..200),
        start in any::<i32>(),
    ) {
        let mut rig = Rig::new();
        rig.device = i64::from(start);
        let client = Client::new();
        let mut heard = Vec::new();
        for size in &sizes {
            rig.run(*size, ramp);
            heard.extend(rig.read(&client, *size));
        }
        prop_assert_eq!((rig.gate.closes(), rig.gate.reopens()), (0, 1));
        // The gate opened at the end of the first buffer.
        let floor = sizes[0] as u64;
        for (n, x) in heard[sizes[0]..].iter().enumerate() {
            let expected = match (n as u64).checked_sub(960) {
                None => 0.,
                Some(age) => ramp(floor + age) * (age as f32 / 96.).min(1.),
            };
            prop_assert_eq!(*x, expected, "sample {}", n);
        }
    }
    /// Whatever happens, output is finite, and silent unless the producer allows it.
    #[test]
    fn interruptions_never_leak(
        steps in proptest::collection::vec((0_u8..12, 1_usize..700), 50..300),
    ) {
        let mut rig = Rig::new();
        let client = Client::new();
        let (mut active, mut generation) = (true, 1_u32);
        let mut silent_for = 0;
        for (event, size) in steps {
            match event {
                0 => {
                    generation += 1;
                    active = !active;
                    rig.writer.set_fence(generation, active);
                }
                1 => rig.slept_ns += 10_000_000,
                2 => rig.awake_ns += 260_000_000,
                _ => {}
            }
            // Only what is written while muted is negative.
            let level = generation as f32;
            let sample = if active { level } else { -level };
            if event == 3 {
                rig.pass(size);
            } else {
                rig.run(size, |_| sample);
            }
            let out = rig.read(&client, size);
            silent_for = if active { 0 } else { silent_for + size };
            prop_assert!(out.iter().all(|x| x.is_finite() && *x >= 0. && *x <= level));
            if silent_for >= 96 {
                let from = size - (silent_for - 95).min(size);
                prop_assert!(is_silent(&out[from..]));
            }
        }
        prop_assert!(rig.gate.reopens() <= rig.gate.closes() + 1);
        prop_assert!(rig.gate.closes() <= rig.gate.reopens());
    }
}
