use omnimic_proto::{crypto::*, handshake::*, jitter::*, packet::*, telemetry::*};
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
    assert!(AckPayload::decode(&[0; 71]).is_err());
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
            assert!(b.depth_samples() <= 12 * 480);
        }
        assert!(b.underruns > 0 && b.overflows > 0);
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
    for (flags, n) in [(SILENCE, 48), (HEARTBEAT, 56), (PROBE, 56), (ACK, 120)] {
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
fn trim_overlap_and_target() {
    let mut b = JitterBuffer::new(LAN);
    for i in 0..13 {
        b.push(
            1,
            i * 480,
            &[if i < 10 { 1000 } else { -1000 }; FRAME],
            i * 10000,
        );
    }
    assert_eq!(b.overflows, 1);
    assert_eq!(b.depth_samples(), 1440);
    let mut out = [0; FRAME];
    b.render(&mut out);
    assert_eq!((out[0], out[95]), (1000, -1000));
    assert!(out[..96].windows(2).all(|p| p[0] >= p[1]));
    for i in 13..1011 {
        b.push(1, i * 480, &[1; FRAME], i * 10000);
        b.render(&mut out);
    }
    assert_eq!(b.target_frames(), 3);
    b.push(1, 1011 * 480, &[1; FRAME], 10110000);
    b.render(&mut out);
    assert_eq!(b.target_frames(), 2);
    b.push(1, 1012 * 480, &[1; FRAME], 10120000 + 320000);
    assert_eq!(b.jitter_us, 20000.);
    assert_eq!(b.target_frames(), 8);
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
