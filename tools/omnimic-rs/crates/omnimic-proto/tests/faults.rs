use omnimic_proto::{crypto::*, handshake::*, jitter::*, packet::*, telemetry::*};
use proptest::prelude::*;
fn audio() -> Header {
    Header {
        flags: AUDIO,
        codec: PCM,
        path_id: LAN,
        session_id: 1,
        route_gen: 2,
        seq: 3,
        timestamp_samples: 480,
    }
}
#[test]
fn wire() {
    let h = audio();
    let mut d = [0; 1008];
    d[..32].copy_from_slice(&h.encode());
    assert_eq!(&d[..8], b"OMIC\x01\x01\x01\x01");
    assert_eq!(Header::parse(&d), Ok(h));
    assert!(Header::parse(&d[..1007]).is_err());
    for (i, v) in [(0, 0), (4, 2), (5, 3), (5, 0), (6, 2), (6, 0), (7, 3)] {
        let mut b = d;
        b[i] = v;
        assert!(Header::parse(&b).is_err());
    }
    let a = AckPayload {
        echo_seq: 1,
        echo_challenge: 123,
        callback_age_us: 555,
        ..Default::default()
    };
    assert_eq!(AckPayload::decode(&a.encode()), Ok(a));
    assert!(AckPayload::decode(&[0; ACK_SIZE - 1]).is_err());
    // Two 64-bit fields and nineteen 32-bit ones.
    assert_eq!(ACK_SIZE, 2 * 8 + 19 * 4);
}
#[test]
fn authenticated() {
    let key = Secret::new([7; 32]);
    let mut tx = Session::new(&key, 1, true, 0);
    let mut rx = Session::new(&key, 1, false, 0);
    let mut d = [42; 1008];
    tx.seal(audio(), &mut d, 1).unwrap();
    let copy = d;
    for i in [19, 20, 40, 1007] {
        let mut bad = d;
        bad[i] ^= 1;
        assert!(rx.open(&mut bad).is_err());
    }
    rx.open(&mut d).unwrap();
    assert_eq!(&d[32..992], &[42; 960]);
    assert!(rx.open(&mut copy.clone()).is_err());
    assert!(tx.rekey_due(43_200_000));
    assert!(tx.seal(audio(), &mut d, 43_200_000).is_err());
}
#[test]
fn control() {
    let m = Message::RouteFence {
        route_gen: 4,
        active: false,
    };
    let mut b = vec![];
    write_frame(&mut b, &m).unwrap();
    assert_eq!(read_frame(&b[..]).unwrap(), m);
    assert!(read_frame(&16385u32.to_be_bytes()[..]).is_err());
}
fn run(ppm: i64, n: i64, jitter: bool) -> JitterBuffer {
    let mut b = JitterBuffer::new(LAN);
    let mut i = 0;
    for tick in 0..n {
        loop {
            let at = i * 10000 * 1000000 / (1000000 + ppm)
                + 5000
                + if jitter { (i * 1733) % 4001 - 2000 } else { 0 };
            if at > tick * 10000 {
                break;
            }
            b.push(1, i as u64 * 480, &[1000; 480], at as u64);
            i += 1;
        }
        b.render(&mut [0; 480]);
    }
    assert_eq!(b.state(), State::Playing);
    assert_eq!((b.underruns, b.overflows), (0, 0));
    b
}
#[test]
fn clean() {
    run(0, 6000, true);
}
#[test]
fn drift() {
    for p in [-100, 100] {
        run(p, 360000, false);
    }
}
#[test]
fn fence() {
    let mut b = run(0, 100, false);
    b.fence(2, false);
    let mut out = [1; 480];
    b.render(&mut out);
    assert_eq!(&out[96..], &[0; 384]);
    for g in [1, 2] {
        assert!(!b.push(g, 99999, &[42; 480], 0));
    }
    b.render(&mut out);
    assert_eq!(out, [0; 480]);
}
#[test]
fn paths() {
    let mut t = Telemetry::new(0);
    t.ack(LAN, 10, 10);
    t.ack(OVERLAY, 59, 20);
    assert_eq!(t.tick(70), Send::Both);
    t.ack(OVERLAY, 319, 20);
    assert_eq!(t.tick(320), Send::Overlay);
}

#[test]
fn bursts_and_stalls() {
    for delay in [160, 253, 1000] {
        let mut b = JitterBuffer::new(LAN);
        let mut next = 0;
        let mut out = [0; FRAME];
        for now in (0..2500).step_by(10) {
            while next <= now && (now < 500 || now >= 500 + delay) {
                b.push(1, next * 48, &[800; FRAME], now * 1000);
                next += 10;
            }
            b.render(&mut out);
            // The stall itself may raise the ceiling.
            assert!(b.depth_samples() <= CEILING_FRAMES as u64 * 480);
        }
        assert!(b.underruns > 0);
        // Up to the highest ceiling, a stall costs no audio.
        let ceiling_ms = CEILING_FRAMES as u64 * 10;
        assert_eq!(b.overflows > 0, delay > ceiling_ms, "{delay} ms");
        assert_eq!(b.state(), State::Playing);
        assert_eq!(out, [800; FRAME]);
    }
}
#[test]
fn loss() {
    let mut b = JitterBuffer::new(LAN);
    let mut out = [0; FRAME];
    for i in 0..1200 {
        if i % 100 != 50 && !(600..603).contains(&i) {
            b.push(1, i * 480, &[800; FRAME], i * 10000);
        }
        b.render(&mut out);
    }
    assert!(b.concealed_samples >= 14 * 480);
    assert_eq!(out, [800; FRAME]);
    assert_eq!(b.overflows, 0);
}
#[test]
fn reordered_and_duplicated() {
    let mut b = JitterBuffer::new(OVERLAY);
    let mut out = [0; FRAME];
    for (at, i) in [4, 3, 2, 1, 0, 5, 6, 7, 8].into_iter().enumerate() {
        let data = [i as i16 + 1; FRAME];
        assert!(b.push(3, i * 480, &data, at as u64 * 100));
        assert!(!b.push(3, i * 480, &data, at as u64 * 100));
    }
    assert_eq!(b.reordered, 4);
    for i in 1..=5 {
        b.render(&mut out);
        assert_eq!(out[240], i);
    }
    assert_eq!(b.underruns, 0);
}
#[test]
fn switch_and_fades() {
    let mut b = JitterBuffer::new(LAN);
    let mut out = [0; FRAME];
    for i in 0..3 {
        b.push(1, i * 480, &[900; FRAME], i * 10000);
    }
    for _ in 0..4 {
        b.render(&mut out);
    }
    assert_eq!(out[0], 900);
    assert_eq!(out[95], 0);
    assert!(out.windows(2).all(|w| w[1] <= w[0]));
    for i in 4..9 {
        b.push(1, i * 480, &[700; FRAME], i * 10000);
    }
    b.render(&mut out);
    assert_eq!(out[0], 0);
    assert_eq!(out[95], 700);
    assert!(b.fence(2, false));
    b.render(&mut out);
    for i in 0..6 {
        assert!(b.push(3, i * 480, &[0; FRAME], i * 10000));
        assert!(!b.push(1, i * 480, &[900; FRAME], i * 10000));
        assert!(!b.fence(2, false));
        b.render(&mut out);
        assert_eq!(out, [0; FRAME]);
    }
}
#[test]
fn grace_and_replay() {
    let key = Secret::new([8; 32]);
    let mut tx = Session::new(&key, 1, true, 0);
    let mut rx = Sessions::new(Session::new(&key, 1, false, 0));
    let packets: Vec<_> = (0..=256)
        .map(|_| {
            let mut d = [0; 1008];
            tx.seal(audio(), &mut d, 0).unwrap();
            d
        })
        .collect();
    rx.open(&mut packets[256].clone(), 1).unwrap();
    assert_eq!(rx.open(&mut packets[0].clone(), 2), Err(Error::Replay));
    rx.rotate(Session::new(&key, 2, false, 10), 10).unwrap();
    rx.open(&mut packets[1].clone(), 509).unwrap();
    assert_eq!(rx.open(&mut packets[1].clone(), 509), Err(Error::Replay));
    assert_eq!(rx.open(&mut packets[2].clone(), 510), Err(Error::Session));
    let mut d = [0; 1008];
    Session::new(&key, 2, true, 10)
        .seal(audio(), &mut d, 510)
        .unwrap();
    rx.open(&mut d, 510).unwrap();
}
#[test]
fn secrets_and_candidates() {
    let m = Message::Rekey {
        session_id: 12,
        secret_b64: Secret::new([0; 32]),
    };
    let mut b = vec![];
    write_frame(&mut b, &m).unwrap();
    assert_eq!(read_frame(&b[..]).unwrap(), m);
    assert!(!format!("{m:?}").contains("AAAA"));
    let c = CandidateAddr {
        ip: "10.55.1.3".parse().unwrap(),
        prefix_len: 24,
        port: 1234,
        if_index: 1,
        class: Class::Lan,
    };
    let lan = [(1, "192.168.2.1".parse().unwrap())];
    assert!(!c.allowed(&lan, &[]));
    assert!(CandidateAddr { ip: lan[0].1, ..c }.allowed(&lan, &[]));
}
#[test]
fn restore() {
    let mut t = Telemetry::new(0);
    t.ack(OVERLAY, 60, 20);
    assert_eq!(t.tick(60), Send::Both);
    for now in (310..=2310).step_by(10) {
        t.ack(OVERLAY, now, 20);
        if (now - 310) % 200 == 0 {
            t.lan_probe(now, 10);
        }
        assert_eq!(
            t.tick(now),
            if now < 2310 { Send::Overlay } else { Send::Lan }
        );
    }
}

#[test]
fn exact_control_lengths_and_direction() {
    let key = Secret::new([3; 32]);
    let mut sink = Session::new(&key, 23, false, 0);
    let mut studio = Session::new(&key, 23, true, 0);
    for (flags, n) in [
        (SILENCE, 48),
        (HEARTBEAT, 56),
        (PROBE, 56),
        (ACK, HEADER + ACK_SIZE + TAG),
    ] {
        let mut d = vec![0; n];
        let h = Header {
            flags,
            codec: CONTROL,
            ..audio()
        };
        sink.seal(h, &mut d, 1).unwrap();
        assert_eq!(sink.open(&mut d.clone()), Err(Error::Authentication));
        assert_eq!(Header::parse(&d[..n - 1]), Err(Error::Length));
        studio.open(&mut d).unwrap();
        d.push(0);
        assert_eq!(Header::parse(&d), Err(Error::Length));
    }
}
#[test]
fn overflow_and_target() {
    let most = CEILING_FRAMES as u64;
    let mut b = JitterBuffer::new(LAN);
    let mut out = [0; FRAME];
    for i in 0..=most + 1 {
        assert_eq!(b.overflows, 0);
        b.push(1, i * 480, &[1000; FRAME], i * 10000);
        if i == 2 {
            b.render(&mut out);
        }
    }
    // Two seconds are kept, and the frame in excess is gone.
    assert_eq!((b.overflows, b.discarded_samples), (1, 480));
    assert_eq!(b.depth_samples(), most * 480);
    b.render(&mut out);
    assert_eq!(out, [1000; FRAME]);

    let mut b = JitterBuffer::new(LAN);
    for i in 0..1002 {
        b.push(1, i * 480, &[1; FRAME], i * 10000);
        if i >= 2 {
            assert_eq!(b.target_frames(), 3);
            b.render(&mut out);
        }
    }
    assert_eq!(b.target_frames(), 2);
    // One packet that comes much too late is no reason for more latency.
    b.push(1, 1002 * 480, &[1; FRAME], 10020000 + 320000);
    assert_eq!(b.jitter_us, 20000.);
    assert_eq!(b.target_frames(), 2);
}
#[test]
fn ack_health() {
    let mut a = AckPayload {
        rendered_gen: 2,
        state_flags: PLAYING,
        rendered_samples: 480,
        ..Default::default()
    };
    assert!(playout_alive(&a, 2));
    assert!(!playout_alive(&a, 3));
    a.callback_age_us = 60000;
    assert!(!playout_alive(&a, 2));
    let mut t = Telemetry::new(0);
    t.ack(LAN, 50, 40);
    assert_eq!(t.lan.timeout(), 120.);
    t.ack(LAN, 60, 20);
    assert_eq!((t.lan.srtt, t.lan.rttvar), (37.5, 20.));
    assert!(t.lan.qualified(177));
    assert!(!t.lan.qualified(178));
}
#[test]
fn bounded_frames() {
    let ready = Message::Ready {
        device_uid: "a".repeat(16384),
        render_callbacks: 1,
    };
    let mut buf = vec![];
    assert!(write_frame(&mut buf, &ready).is_err());
    assert!(buf.is_empty());
    let bad = br#"{"type":"Rekey","session_id":23,"secret_b64":"sensitive"}"#;
    buf.extend_from_slice(&(bad.len() as u32).to_be_bytes());
    buf.extend_from_slice(bad);
    assert!(!format!("{:?}", read_frame(&buf[..]).unwrap_err()).contains("sensitive"));
}
/// Fill, start playback, then return with `n` frames rendered.
fn playing(value: i16, n: u64) -> JitterBuffer {
    let mut b = JitterBuffer::new(LAN);
    for i in 0..n + 2 {
        b.push(1, i * 480, &[value; FRAME], i * 10000);
        if i >= 2 {
            b.render(&mut [0; FRAME]);
        }
    }
    assert_eq!(b.state(), State::Playing);
    b
}
#[test]
fn overflow_before_playback_fades_from_last_output() {
    // Prefill: nothing was ever rendered, so the discarded audio must not be heard.
    let most = CEILING_FRAMES as u64;
    let mut b = JitterBuffer::new(LAN);
    b.push(1, 0, &[-1000; FRAME], 0);
    for i in 1..=most {
        b.push(1, i * 480, &[1000; FRAME], i * 10000);
    }
    assert_eq!(b.overflows, 1);
    let mut out = [0; FRAME];
    b.render(&mut out);
    assert_eq!((out[0], out[95]), (0, 1000));
    assert!(out[..96].windows(2).all(|p| p[0] <= p[1]));

    // Conceal: the last output was silence, even though a burst then drops two frames.
    let mut b = playing(1000, 10);
    for _ in 0..5 {
        b.render(&mut out);
    }
    assert_eq!((b.state(), out), (State::Conceal, [0; FRAME]));
    for i in 12..14 + most {
        b.push(1, i * 480, &[-1000; FRAME], 400_000);
    }
    assert_eq!(b.overflows, 2);
    b.render(&mut out);
    assert_eq!((out[0], out[95]), (0, -1000));
    assert!(out[..96].windows(2).all(|p| p[0] >= p[1]));
}
#[test]
fn repeated_drops_keep_first_tail() {
    // Only frames 10 and 11 were due next. The second burst is longer than the timeline.
    for burst in [250, 400] {
        let mut b = playing(1000, 10);
        for i in 12..12 + burst {
            b.push(1, i * 480, &[-1000; FRAME], 120_000);
        }
        assert!(b.overflows >= 2);
        assert_eq!(b.depth_samples(), CEILING_FRAMES as u64 * 480);
        let mut out = [0; FRAME];
        b.render(&mut out);
        assert_eq!((out[0], out[239]), (1000, -1000));
        assert!(out[..240].windows(2).all(|p| p[0] >= p[1]));
        assert_eq!(b.state(), State::Playing);
    }
}
#[test]
fn recovery_during_fade_is_continuous() {
    let mut b = JitterBuffer::new(LAN);
    let mut out = [0; FRAME];
    let (mut next, mut prev, mut straddled) = (0, 0, 0);
    for round in 0..10 {
        // Excess depth speeds playout by up to 300 ppm. After ~350 callbacks the queue runs
        // dry about 50 samples before a callback ends, so the next burst lands mid-fade.
        for tick in 0..400 {
            let frames = match tick {
                // Alternate bursts that drift correction plays with ones to catch up with.
                0 => 5 + 7 * (round % 2),
                1..350 => 1,
                _ => 0,
            };
            for _ in 0..frames {
                b.push(1, next * 480, &[10000; FRAME], next * 10000);
                next += 1;
            }
            b.render(&mut out);
            for x in out {
                // A 96-sample raised cosine over 10000 steps by at most ~166.
                assert!((i32::from(x) - prev).abs() < 200, "click in round {round}");
                prev = i32::from(x);
            }
            if b.state() == State::Conceal {
                straddled += usize::from((2000..8000).contains(&prev));
                break;
            }
        }
    }
    assert!(straddled > 0 && b.caught_up_samples > 0);
    assert_eq!(b.overflows, 0);
}
#[test]
fn dropped_gap_rebuffers_real_audio() {
    // Frames lost in flight, not queued: 5 stays inside the ceiling, 13 and 100 exceed it.
    for gap in [5, 13, 100] {
        let mut b = playing(1000, 20);
        let mut out = [0; FRAME];
        let resume = 22 + gap;
        for _ in 22..resume {
            b.render(&mut out);
        }
        assert_eq!(b.state(), State::Conceal);
        assert_eq!((b.depth_samples(), b.underruns), (0, 1));
        let target = b.target_frames() as u64;
        for n in 1..=20 {
            let i = resume + n - 1;
            b.push(1, i * 480, &[700; FRAME], i * 10000);
            if n <= target {
                assert_eq!(b.depth_samples(), n * 480, "gap {gap}");
            }
            b.render(&mut out);
            if n < target {
                assert_eq!((b.state(), out), (State::Conceal, [0; FRAME]));
            } else {
                assert_eq!(b.state(), State::Playing);
                assert_eq!(out[0], if n == target { 0 } else { 700 });
                assert_eq!(out[96..], [700; FRAME - 96]);
            }
        }
        assert_eq!((b.underruns, b.overflows), (1, 0), "gap {gap}");
        assert_eq!(b.target_frames() as u64, target);
    }
}
#[test]
fn a_jump_while_playing_rebuffers() {
    let mut b = playing(1000, 10);
    let mut out = [0; FRAME];
    // The timeline jumps while two frames are still queued. Both are played.
    b.push(1, 60 * 480, &[-1000; FRAME], 120_000);
    for _ in 0..2 {
        b.render(&mut out);
        assert_eq!((b.state(), out), (State::Playing, [1000; FRAME]));
    }
    b.render(&mut out);
    assert_eq!((b.state(), out[0], out[95]), (State::Conceal, 1000, 0));
    assert!(out.iter().all(|x| *x >= 0));
    // The jump is no reason for a larger target. The silence in between is not played.
    assert_eq!(b.target_frames(), 3);
    for i in 61..64 {
        assert_eq!(b.state(), State::Conceal);
        b.push(1, i * 480, &[-1000; FRAME], 130_000);
    }
    b.render(&mut out);
    assert_eq!((b.state(), out[0], out[95]), (State::Playing, 0, -1000));
    assert_eq!((b.underruns, b.overflows, b.discarded_samples), (1, 0, 0));
}
#[test]
fn catching_up_passes_a_missing_frame() {
    let mut b = playing(1000, 10);
    // Eleven frames pile up while nothing is played, and one of them is lost.
    let mut out = [0; FRAME];
    for i in (12..200).filter(|i| *i != 20) {
        b.push(1, i * 480, &[1000; FRAME], i * 10000);
        if i > 22 {
            b.render(&mut out);
        }
    }
    assert_eq!((b.overflows, b.discarded_samples), (0, 0));
    assert_eq!((b.state(), b.underruns), (State::Playing, 1));
    assert!(b.concealed_samples <= 480);
    assert!(b.latency_samples() <= 5 * 480, "{}", b.latency_samples());
    assert_eq!(out, [1000; FRAME]);
}
#[test]
fn isolated_hole_keeps_the_timeline() {
    let mut b = playing(1000, 10);
    let mut out = [0; FRAME];
    let mut silent = 0;
    for i in 12..40 {
        if i != 20 {
            b.push(1, i * 480, &[1000; FRAME], i * 10000);
        }
        b.render(&mut out);
        silent += out.iter().filter(|x| **x == 0).count();
    }
    // Exactly the lost frame is concealed; audio queued behind it is not held back.
    assert_eq!((b.underruns, b.concealed_samples), (1, 480));
    assert!(silent <= 480);
    assert_eq!(b.state(), State::Playing);
}
#[test]
fn heavy_loss_never_starves_playback() {
    // Two of three frames lost. Occupancy cannot reach the overlay target of five within
    // the twelve-frame ceiling, and later cannot reach the maximum target of eight.
    for path in [LAN, OVERLAY] {
        let mut b = JitterBuffer::new(path);
        let mut out = [0; FRAME];
        let mut heard = 0;
        for i in 0..3000 {
            if i % 3 == 0 {
                b.push(1, i * 480, &[800; FRAME], i * 10000);
            }
            b.render(&mut out);
            if i == 30 {
                assert!(b.underruns > 0, "playback never started");
            }
            if i >= 2000 {
                heard += out.iter().filter(|x| **x != 0).count();
            }
        }
        assert_eq!(b.target_frames(), 8);
        // Essentially every one of the ~333 delivered frames is played.
        assert!(heard >= 330 * 480, "{heard}");
    }
}
/// Render until playback runs dry, returning the settled value of each audible callback.
fn drain(b: &mut JitterBuffer) -> Vec<i16> {
    let mut heard = vec![];
    let mut out = [0; FRAME];
    for _ in 0..40 {
        b.render(&mut out);
        if b.state() == State::Playing {
            heard.push(out[240]);
        }
    }
    heard
}
#[test]
fn dropped_gap_with_reordering_plays_every_frame() {
    // As above, but every group of four recovering frames arrives newest first or rotated.
    for gap in [5, 13, 100] {
        for order in [[3, 2, 1, 0], [3, 0, 1, 2], [2, 3, 0, 1]] {
            let mut b = playing(1000, 20);
            let mut out = [0; FRAME];
            let resume = 22 + gap;
            for _ in 22..resume {
                b.render(&mut out);
            }
            assert_eq!((b.state(), b.underruns), (State::Conceal, 1));
            let mut heard = vec![];
            for n in 0..20 {
                let i = n / 4 * 4 + order[n as usize % 4];
                let accepted = b.push(
                    1,
                    (resume + i) * 480,
                    &[i as i16 + 1; FRAME],
                    (resume + n) * 10000,
                );
                assert!(accepted, "gap {gap} order {order:?} frame {i}");
                // Until playback restarts, only frames really received count as depth.
                let ready = b.depth_samples() >= b.target_frames() as u64 * 480;
                if heard.is_empty() {
                    assert_eq!(b.depth_samples(), (n + 1) * 480);
                }
                b.render(&mut out);
                if b.state() == State::Playing {
                    assert!(ready || !heard.is_empty());
                    heard.push(out[240]);
                } else {
                    assert_eq!((b.state(), out), (State::Conceal, [0; FRAME]));
                }
            }
            heard.extend(drain(&mut b));
            assert_eq!(heard, (1..=20).collect::<Vec<_>>(), "gap {gap} {order:?}");
            assert_eq!((b.late, b.overflows, b.underruns), (0, 0, 2));
        }
    }
}
#[test]
fn reordering_across_a_jump_while_playing() {
    let mut b = playing(1000, 10);
    // Frame 63 overtakes 60..63.
    for i in [63, 60, 61, 62, 64, 65, 66, 67] {
        assert!(b.push(1, i * 480, &[i as i16; FRAME], 120_000), "frame {i}");
    }
    assert_eq!((b.late, b.overflows), (0, 0));
    // One that is still queued is no new one.
    assert!(!b.push(1, 11 * 480, &[1000; FRAME], 120_000));
    assert_eq!(b.depth_samples(), 10 * 480);
    let heard = [1000, 1000].into_iter().chain(60..=67);
    assert_eq!(drain(&mut b), heard.collect::<Vec<_>>());
}
#[test]
fn played_audio_stays_played_while_rebuffering() {
    let mut b = playing(1000, 20);
    for _ in 0..5 {
        b.render(&mut [0; FRAME]);
    }
    // Recovery starts beyond a gap that is still inside the reordering window.
    assert!(b.push(1, 26 * 480, &[26; FRAME], 270_000));
    for i in 15..22 {
        assert!(!b.push(1, i * 480, &[1000; FRAME], 270_000));
    }
    assert_eq!(b.depth_samples(), 480);
    // Playback commits the recovery position, so anything older is now late.
    for i in 27..36 {
        assert!(b.push(1, i * 480, &[i as i16; FRAME], i * 10000));
    }
    b.render(&mut [0; FRAME]);
    assert_eq!((b.state(), b.late), (State::Playing, 0));
    assert!(!b.push(1, 25 * 480, &[25; FRAME], 360_000));
    assert_eq!(b.late, 1);
    assert_eq!(drain(&mut b), (27..36).collect::<Vec<_>>());
}
#[test]
fn rejected_duplicate_changes_nothing() {
    // Overflow during prefill, and again while rebuffering after an underrun.
    let prefill = || (JitterBuffer::new(LAN), 0_u64);
    let conceal = || {
        let mut b = playing(1000, 10);
        for _ in 0..5 {
            b.render(&mut [0; FRAME]);
        }
        assert_eq!(b.state(), State::Conceal);
        (b, 12)
    };
    for setup in [&prefill as &dyn Fn() -> (JitterBuffer, u64), &conceal] {
        let most = CEILING_FRAMES as u64;
        for dup in (0..13).chain(most - 3..=most) {
            let trimmed = || {
                let (mut b, first) = setup();
                for i in 0..=most {
                    let at = (first + i) * 10000;
                    assert!(b.push(1, (first + i) * 480, &[i as i16 + 1; FRAME], at));
                }
                assert_eq!(b.overflows, 1);
                (b, first)
            };
            let ((mut b, first), (mut control, _)) = (trimmed(), trimmed());
            let depth = b.depth_samples();
            assert_eq!(depth, most * 480);
            assert!(!b.push(1, (first + dup) * 480, &[99; FRAME], 2_200_000));
            assert_eq!(b.depth_samples(), depth, "duplicate {dup}");
            assert_eq!(b.state(), control.state());
            assert_eq!(b.target_frames(), control.target_frames());
            assert_eq!(b.jitter_us, control.jitter_us);
            let counts = |b: &JitterBuffer| (b.received, b.late, b.reordered, b.overflows);
            assert_eq!(counts(&b), counts(&control));
            // The playout position is private; identical output until dry pins it.
            let (mut x, mut y) = ([0; FRAME], [0; FRAME]);
            for _ in 0..20 {
                b.render(&mut x);
                control.render(&mut y);
                assert_eq!(x, y, "duplicate {dup}");
                assert_eq!(b.depth_samples(), control.depth_samples());
            }
        }
    }
}
#[test]
fn prefill_reordering_cannot_restore_dropped_audio() {
    let most = CEILING_FRAMES as u64;
    let mut b = JitterBuffer::new(LAN);
    for i in (0..=most + 1).filter(|i| *i != 5) {
        assert!(b.push(1, i * 480, &[i as i16 + 1000; FRAME], i * 10000));
    }
    assert_eq!((b.overflows, b.depth_samples()), (1, most * 480));
    // Frame 0 was dropped. Frame 5 is new, but there is no more room for frame 1.
    assert!(!b.push(1, 0, &[1000; FRAME], 2_020_000));
    assert!(b.push(1, 5 * 480, &[1005; FRAME], 2_020_000));
    assert_eq!((b.overflows, b.depth_samples()), (2, most * 480));
    let mut out = [0; FRAME];
    b.render(&mut out);
    assert_eq!(out[240], 1002);
}
/// A voice-like tone through a link. `arrival` maps the time at which a frame was sent to
/// the time at which it arrives, in microseconds. Checks every sample for clicks, and
/// returns the underruns, the depth and the target after each callback.
fn stream(
    b: &mut JitterBuffer,
    frames: u64,
    arrival: impl Fn(u64) -> u64,
) -> Vec<(u64, u64, usize)> {
    let tone = |n: u64| (8000. * (n as f64 * 220. / 48_000. * std::f64::consts::TAU).sin()) as i16;
    let (mut next, mut prev, mut history) = (0, 0, vec![]);
    let mut out = [0; FRAME];
    for tick in 0..frames {
        // Callbacks fall between arrivals.
        let now = tick * 10_000 + 5000;
        while arrival(next * 10_000) <= now {
            let start = next * 480;
            let data = std::array::from_fn(|i| tone(start + i as u64));
            b.push(1, start, &data, arrival(next * 10_000));
            next += 1;
        }
        b.render(&mut out);
        for x in out {
            // The tone moves by up to 231 a sample, and a fade adds up to 262.
            assert!((i32::from(x) - prev).abs() < 520, "click at {tick}");
            prev = i32::from(x);
        }
        history.push((b.underruns, b.depth_samples(), b.target_frames()));
    }
    history
}
/// A link that delivers nothing for `stall` out of every `period`, and then everything.
fn stalling(period: u64, stall: u64, from: u64, until: u64) -> impl Fn(u64) -> u64 {
    move |at| {
        let phase = at % period;
        if (from..until).contains(&at) && phase < stall {
            at - phase + stall
        } else {
            at
        }
    }
}
const S: u64 = 1_000_000;
#[test]
fn stalls_that_return_stop_causing_gaps() {
    for (stall, target) in [(60_000, 8), (100_000, 12), (140_000, 16)] {
        let mut b = JitterBuffer::new(LAN);
        let end = 120 * S;
        let link = stalling(2 * S, stall, S, end);
        let history = stream(&mut b, 100_000, link);
        // One gap teaches the buffer what the link needs.
        let (underruns, ..) = history[500];
        assert!((1..=2).contains(&underruns), "{stall}: {underruns}");
        assert_eq!(history[11_999].0, underruns, "{stall}");
        assert_eq!(history[11_999].2, target);
        assert_eq!(b.overflows, 0);
        // Afterwards the latency falls slowly and without another gap.
        assert_eq!(b.underruns, underruns);
        assert!(history[12_000..].windows(2).all(|w| w[1].2 <= w[0].2));
        assert!(
            history[13_000].2 >= target - 2,
            "{stall}: {:?}",
            history[13_000]
        );
        assert!(b.target_frames() <= 3);
        assert!(
            b.depth_samples() <= 4 * 480,
            "{stall}: {}",
            b.depth_samples()
        );
    }
}
#[test]
fn a_hanging_callback_leaves_no_lasting_latency() {
    // Everything that piled up is played, but faster.
    let mut b = JitterBuffer::new(LAN);
    let mut out = [0; FRAME];
    for i in 0..400_u64 {
        b.push(1, i * 480, &[1000; FRAME], i * 10_000);
        if !(200..220).contains(&i) {
            b.render(&mut out);
        }
        assert!(b.depth_samples() <= 23 * 480);
    }
    assert_eq!((b.overflows, b.discarded_samples), (0, 0));
    assert!(b.caught_up_samples >= 18 * 480);
    assert!(b.latency_samples() <= 5 * 480);
    assert_eq!(b.target_frames(), 3);
}
#[test]
fn a_single_stall_does_not_raise_the_target() {
    for stall in [40_000, 60_000, 100_000, 140_000, 200_000, S] {
        let mut b = JitterBuffer::new(LAN);
        let history = stream(&mut b, 3000, |at| {
            if (10 * S..10 * S + stall).contains(&at) {
                10 * S + stall
            } else {
                at
            }
        });
        assert_eq!(b.discarded_samples, 0);
        let highest = history.iter().map(|h| h.2).max();
        assert_eq!(highest, Some(3), "{stall}");
        // Late once, and then back.
        let (_, depth, target) = history[1900];
        assert!(depth <= (target as u64 + 2) * 480, "{stall}: {depth}");
    }
}
/// A voice that never pauses, so that nothing is easy to leave out. It stalls for 1.5 s.
#[test]
fn a_long_stall_is_caught_up_within_the_limits() {
    let voice = |n: u64| {
        let t = n as f64 / 48_000.;
        // 100 to 160 Hz.
        let phase = std::f64::consts::TAU * (130. * t + 30. / 2.5 * (2.5 * t).sin() / 6.3);
        let harmonics = (1..=8).map(|k| (phase * f64::from(k)).sin() / f64::from(k));
        (harmonics.sum::<f64>() * 8000.) as i16
    };
    let (from, stall) = (5 * S, 1500 * 1000);
    let mut b = JitterBuffer::new(LAN);
    let (mut out, mut next) = ([0; FRAME], 0_u64);
    // How much of the voice each callback played, and the values that were no part of it.
    let (mut consumed, mut concealed) = (vec![], vec![]);
    let mut settled = None;
    for tick in 0..2500 {
        let now = tick * 10_000 + 5000;
        let arrival = |n: u64| {
            let sent = n * 10_000;
            let stalled = (from..from + stall).contains(&sent);
            if stalled { from + stall } else { sent }
        };
        while arrival(next) <= now {
            let data = std::array::from_fn(|i| voice(next * 480 + i as u64));
            assert!(b.push(1, next * 480, &data, arrival(next)));
            next += 1;
        }
        let mut played = 0;
        b.render_traced(&mut out, |source, value| match source {
            Some(source) => played += 1 + source.merged,
            None if now > from => concealed.push(i32::from(value)),
            None => {}
        });
        consumed.push(played);
        let behind = b.latency_samples() > (b.target_frames() as u64 + 1) * 480;
        if now > from + stall {
            match settled {
                None if !behind => settled = Some(now - from - stall),
                Some(at) => assert!(!behind, "behind again after {at} us"),
                None => {}
            }
        }
    }
    assert_eq!((b.discarded_samples, b.overflows, b.underruns), (0, 0, 1));
    let settled = settled.expect("never caught up");
    assert!(settled < 8 * S, "{settled}");
    // 1.25 times as fast, in every second. A period more may fall into it.
    let fastest = consumed.windows(100).map(|w| w.iter().sum::<u64>()).max();
    assert!(fastest.unwrap() <= 60_000 + 720, "{fastest:?}");
    // The last periods go on for 100 ms and fade, and then there is silence.
    assert!(concealed.len() > 60_000);
    assert!(concealed[4800..].iter().all(|x| *x == 0));
    let peak = |ms: usize| {
        let part = &concealed[ms * 48..(ms + 20) * 48];
        part.iter().map(|x| x.abs()).max().unwrap()
    };
    let peaks = [0, 20, 40, 60, 80].map(peak);
    assert!(peaks[0] > 8000, "{peaks:?}");
    assert!(peaks.windows(2).all(|w| w[1] < w[0]), "{peaks:?}");
}
/// One stall must not raise the target: the voice is late once and catches up. The second one of
/// the same kind must. So two stalls cost a gap, and no more follow.
#[test]
fn a_rare_stall_is_remembered_long_enough() {
    let mut b = JitterBuffer::new(LAN);
    let history = stream(&mut b, 12_000, stalling(15 * S, 100_000, S, u64::MAX));
    // The stalls are at 15 s, 30 s, 45 s and so on.
    let (gaps, _, target) = history[2900];
    assert_eq!(gaps, 1);
    assert!(target <= 3, "{target}");
    assert_eq!(history[3100].0, 2);
    // The target is remembered for the 15 s between them.
    assert!(history[3100..].iter().all(|h| h.2 >= 10));
    assert_eq!(b.underruns, 2);
    // Neither gap cost any audio.
    assert_eq!(b.discarded_samples, 0);
}
#[test]
fn an_outage_is_not_followed_by_pumping() {
    // Longer than any buffer: single, and after the link had taught a high target.
    for (stall, expire) in [(300_000, false), (S, false), (S, true)] {
        let mut b = JitterBuffer::new(LAN);
        let mut late = 0;
        for round in 0..3 {
            let from = (5 + 20 * round) * S;
            let at = move |t: u64| {
                if (from..from + stall).contains(&t) {
                    from + stall
                } else {
                    t
                }
            };
            // The burst itself may take a while.
            let spread = |t: u64, a: u64| if a > t { a + (t - from) / 20 } else { a };
            let (mut out, mut heard) = ([0; FRAME], 0);
            for tick in 2000 * round..2000 * (round + 1) {
                let now = tick * 10_000 + 5000;
                let mut got = false;
                while {
                    let t = late * 10_000;
                    spread(t, at(t)) <= now
                } {
                    let t = late * 10_000;
                    b.push(
                        1,
                        late * 480,
                        &[(late % 30_000) as i16 + 1; FRAME],
                        spread(t, at(t)),
                    );
                    late += 1;
                    got = true;
                }
                // A sink throws away audio after a quarter of a second without any.
                if expire && !got && now > from + 250_000 && now < from + stall {
                    b.expire();
                }
                b.render(&mut out);
                // Every frame has its own value, and none may come back. A fade ends before 400.
                if b.state() == State::Playing {
                    assert!(out[400] >= heard, "{stall}: replay at {now}");
                    heard = out[400];
                }
                if now > from + stall + 200_000 {
                    assert_eq!(b.state(), State::Playing, "{stall} at {now}");
                }
                if now > from + stall + 8 * S {
                    let most = (b.target_frames() as u64 + 2) * 480;
                    assert!(b.depth_samples() <= most, "{stall}: {}", b.depth_samples());
                }
            }
            assert!(b.underruns <= round + 1, "{stall}: {}", b.underruns);
            assert_eq!((b.overflows, b.late), (0, 0));
            // The jump counts as jitter, but no longer than that.
            assert!(b.target_frames() <= 8);
        }
    }
}
#[test]
fn late_packets_stop_causing_gaps() {
    let mut b = JitterBuffer::new(LAN);
    // One frame every 3 s comes 75 ms late, long after those that follow it.
    let mut out = [0; FRAME];
    for tick in 0..6000_u64 {
        let held = |n: u64| n % 300 == 150;
        if !held(tick) {
            b.push(1, tick * 480, &[1000; FRAME], tick * 10_000);
        }
        if tick >= 8 && held(tick - 8) {
            b.push(1, (tick - 8) * 480, &[1000; FRAME], tick * 10_000 - 5000);
        }
        b.render(&mut out);
    }
    // The first one is missed. At the second the buffer waits, and from then on none is lost.
    assert_eq!((b.underruns, b.late), (2, 1));
    assert_eq!(b.target_frames(), 10);
}
#[test]
fn expiry_keeps_what_the_link_taught_but_a_new_route_does_not() {
    let mut b = JitterBuffer::new(LAN);
    stream(&mut b, 1000, stalling(2 * S, 100_000, S, u64::MAX));
    assert_eq!(b.target_frames(), 12);
    b.expire();
    assert_eq!((b.target_frames(), b.depth_samples()), (12, 0));
    b.fence(2, true);
    assert_eq!(b.target_frames(), 3);
}
#[test]
fn a_clean_link_keeps_its_low_latency() {
    for ppm in [-100_i64, 0, 100] {
        let mut b = JitterBuffer::new(LAN);
        // Up to 4 ms of jitter, for ten minutes.
        let link = move |at: u64| {
            let n = at / 10_000;
            at.checked_add_signed(at as i64 * ppm / 1_000_000).unwrap() + n * 1733 % 4001
        };
        let history = stream(&mut b, 60_000, link);
        assert_eq!((b.underruns, b.overflows), (0, 0));
        assert!(
            history
                .iter()
                .all(|(_, depth, target)| *depth <= 4 * 480 && *target <= 3)
        );
        assert_eq!(history[2].2, 3);
    }
}
proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn any_regular_stall_stops_causing_gaps(
        period_ms in 800_u64..8000,
        stall_ms in 10_u64..=140,
        offset_us in 0_u64..10_000,
        jitter_us in 1_u64..4000,
    ) {
        let mut b = JitterBuffer::new(LAN);
        let link = stalling(period_ms * 1000, stall_ms * 1000, 100_000, u64::MAX);
        let history = stream(&mut b, 9000, |at| {
            link(at) + offset_us + at / 10_000 * 1733 % jitter_us
        });
        // At least eleven stalls. How they fall on the frames varies, so the worst one may come late.
        prop_assert!(b.underruns <= 3, "{}", b.underruns);
        let bounded = history
            .iter()
            .all(|(_, depth, target)| *target <= MAX_TARGET && *depth <= CEILING_FRAMES as u64 * 480);
        prop_assert!(bounded);
    }
}
#[test]
fn mixed_faults_never_replay_audio() {
    for seed in 1..=100_u64 {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut b = JitterBuffer::new(if seed % 2 == 0 { LAN } else { OVERLAY });
        // Frames in flight as (arrival tick, index), with loss, reordering, duplicates,
        // stalls that release a burst, and timeline jumps.
        let mut flight: Vec<(u64, u64)> = vec![];
        let (mut next, mut stall) = (0, 0);
        let (mut newest, mut prev, mut run) = (0, 0, 0);
        let mut out = [0; FRAME];
        for tick in 0..1000 {
            match random(100) {
                0 => stall = tick + random(40),
                1 => next += random(30),
                _ => {}
            }
            for _ in 0..1 + random(2) {
                if random(20) != 0 {
                    flight.push((stall.max(tick) + random(5), next));
                }
            }
            next += 1;
            let mut i = 0;
            while i < flight.len() {
                if flight[i].0 > tick {
                    i += 1;
                    continue;
                }
                let (_, frame) = flight.swap_remove(i);
                b.push(1, frame * 480, &[frame as i16 + 1; FRAME], tick * 10000);
                assert!(
                    b.depth_samples() <= CEILING_FRAMES as u64 * 480,
                    "seed {seed} tick {tick}"
                );
            }
            b.render(&mut out);
            for x in out {
                run = if x == prev { run + 1 } else { 0 };
                prev = x;
                // A value held for longer than a fade is settled, undistorted audio.
                if x != 0 && run > 96 {
                    assert!(x >= newest, "seed {seed} tick {tick}: {x} after {newest}");
                    newest = x;
                }
            }
        }
        assert!(newest > 900, "seed {seed} stopped at {newest}");
    }
}
#[test]
fn overlay_outage_restarts_duplication_window() {
    let mut t = Telemetry::new(0);
    t.ack(LAN, 0, 10);
    assert_eq!(t.tick(59), Send::Lan);
    assert_eq!(t.tick(60), Send::Both);
    t.ack(OVERLAY, 310, 20);
    assert_eq!(t.tick(310), Send::Overlay);
    assert_eq!(t.tick(369), Send::Overlay);
    assert_eq!(t.tick(370), Send::Both);
    // The overlay answers again at once, but must prove itself for a full window.
    for now in 380..=700 {
        if now % 10 == 0 {
            t.ack(OVERLAY, now, 20);
        }
        let want = if now < 620 { Send::Both } else { Send::Overlay };
        assert_eq!(t.tick(now), want, "at {now}");
    }
}
#[test]
fn overlay_only_startup() {
    let mut t = Telemetry::new(1000);
    assert_eq!(t.tick(1000), Send::Lan);
    t.ack(OVERLAY, 1010, 10);
    // Audio flows at once, while LAN keeps its full 60 ms to answer.
    for now in 1010..1060 {
        assert_eq!(t.tick(now), Send::Both, "at {now}");
    }
    for now in 1060..1070 {
        assert_eq!(t.tick(now), Send::Overlay, "at {now}");
    }
    // Losing the only path duplicates, then settles on the overlay once it recovers.
    assert_eq!(t.tick(1070), Send::Both);
    t.ack(OVERLAY, 1310, 10);
    assert_eq!(t.tick(1319), Send::Both);
    assert_eq!(t.tick(1320), Send::Overlay);

    // A qualified LAN is still preferred.
    let mut t = Telemetry::new(0);
    t.ack(OVERLAY, 5, 20);
    t.ack(LAN, 5, 10);
    assert_eq!(t.tick(5), Send::Lan);
}
#[test]
fn lan_answering_after_overlay_wins_startup() {
    let mut t = Telemetry::new(0);
    assert_eq!(t.tick(0), Send::Lan);
    t.ack(OVERLAY, 30, 30);
    assert_eq!(t.tick(30), Send::Both);
    assert_eq!(t.tick(39), Send::Both);
    t.ack(LAN, 40, 40);
    assert_eq!(t.tick(40), Send::Lan);
    // The overlay never answers again; a live LAN carries on alone.
    for now in 41..1000 {
        if now % 10 == 0 {
            t.ack(LAN, now, 40);
        }
        assert_eq!(t.tick(now), Send::Lan, "at {now}");
    }

    // The last millisecond before the deadline still counts.
    let mut t = Telemetry::new(0);
    t.ack(OVERLAY, 30, 30);
    assert_eq!(t.tick(30), Send::Both);
    t.ack(LAN, 59, 59);
    assert_eq!(t.tick(59), Send::Lan);
    assert_eq!(t.tick(60), Send::Lan);
}
#[test]
fn startup_with_both_paths_stale_uses_a_full_duplication_window() {
    let mut t = Telemetry::new(0);
    t.ack(OVERLAY, 0, 0);
    assert_eq!(t.tick(0), Send::Both);
    assert_eq!(t.tick(59), Send::Both);
    // The overlay expires on the LAN deadline, so neither path is known to work.
    for now in 60..=310 {
        if now > 60 && now % 10 == 0 {
            t.ack(OVERLAY, now, 10);
        }
        let want = if now < 310 { Send::Both } else { Send::Overlay };
        assert_eq!(t.tick(now), want, "at {now}");
    }

    // LAN answered, then went quiet before the next tick: ordinary failover.
    let mut t = Telemetry::new(0);
    t.ack(OVERLAY, 5, 10);
    assert_eq!(t.tick(5), Send::Both);
    t.ack(LAN, 6, 10);
    for now in (70..=320).step_by(10) {
        t.ack(OVERLAY, now, 10);
        let want = if now < 320 { Send::Both } else { Send::Overlay };
        assert_eq!(t.tick(now), want, "at {now}");
    }
}
/// Fail over to the overlay, then send LAN probes at `probes`, ticking every millisecond.
/// Returns the machine and when it restored LAN, if it did before `end`.
fn probe_lan(probes: &[u64], end: u64) -> (Telemetry, Option<u64>) {
    let mut t = Telemetry::new(0);
    t.ack(LAN, 0, 10);
    assert_eq!(t.tick(60), Send::Both);
    for now in 61..=end {
        if now % 10 == 0 {
            t.ack(OVERLAY, now, 20);
        }
        if probes.contains(&now) {
            t.lan_probe(now, 10);
        }
        if t.tick(now) == Send::Lan {
            return (t, Some(now));
        }
    }
    (t, None)
}
#[test]
fn ten_probes_restore_lan() {
    // Nominal 200 ms cadence: the tenth probe lands at 1.8 s and no eleventh is sent.
    let nominal: Vec<u64> = (0..10).map(|i| 400 + i * 200).collect();
    let (mut t, at) = probe_lan(&nominal, 3000);
    assert_eq!(at, Some(2400));
    // The newest LAN reply is already 200 ms old, so allow live audio one deadline to be
    // acknowledged before suspecting the path again.
    assert_eq!(t.tick(2459), Send::Lan);
    assert_eq!(t.tick(2460), Send::Both);
    let (mut t, _) = probe_lan(&nominal, 3000);
    for now in 2401..3000 {
        if now % 10 == 0 {
            t.ack(LAN, now, 10);
        }
        assert_eq!(t.tick(now), Send::Lan, "at {now}");
    }

    // The first and tenth probes are themselves 2 s apart.
    let spread: Vec<u64> = (0..10).map(|i| 400 + i * 2000 / 9).collect();
    assert_eq!(spread[9], 2400);
    assert_eq!(probe_lan(&spread, 3000).1, Some(2400));
    // Ticks need not coincide with the tenth probe.
    let (mut t, at) = probe_lan(&spread[..9], 2399);
    assert_eq!(at, None);
    t.lan_probe(2400, 10);
    assert_eq!(t.tick(2407), Send::Lan);
}
#[test]
fn incomplete_probe_runs_do_not_restore_lan() {
    let nominal: Vec<u64> = (0..10).map(|i| 400 + i * 200).collect();
    assert_eq!(probe_lan(&nominal[..9], 3000).1, None);
    // Ten quick replies are not two seconds of stability.
    let quick: Vec<u64> = (0..10).map(|i| 400 + i * 100).collect();
    assert_eq!(probe_lan(&quick, 3000).1, None);
    // One lost reply restarts the count and the interval.
    let gap: Vec<u64> = (0..16).filter(|i| *i != 5).map(|i| 400 + i * 200).collect();
    assert_eq!(probe_lan(&gap, 4000).1, Some(1600 + 2000));
}
/// Only the fence tells the end of a route from a gap, and it may arrive after the buffer ran
/// dry.
#[test]
fn a_route_that_ends_is_no_underrun() {
    let counted = |dry: usize, resume: bool, next: (u32, bool)| {
        let mut b = playing(1000, 20);
        let mut out = [0; FRAME];
        while b.state() == State::Playing {
            b.render(&mut out);
        }
        for _ in 1..dry {
            b.render(&mut out);
        }
        assert_eq!(b.underruns, 1);
        assert_eq!(b.concealed_samples.div_ceil(480), dry as u64);
        if resume {
            b.push(1, 60 * 480, &[700; FRAME], 600_000);
        }
        b.fence(next.0, next.1);
        (b.underruns, b.concealed_samples.div_ceil(480))
    };
    for next in [(1, false), (2, false), (3, true)] {
        assert_eq!(counted(1, false, next), (0, 0));
        assert_eq!(counted(5, false, next), (0, 0));
        // Audio was missing for longer than a fence is late, or came back.
        assert_eq!(counted(6, false, next), (1, 6));
        assert_eq!(counted(3, true, next), (1, 3));
    }
    // Repeating the fence takes nothing back.
    let mut b = playing(1000, 20);
    b.fence(1, true);
    assert_eq!(b.state(), State::Playing);
}
