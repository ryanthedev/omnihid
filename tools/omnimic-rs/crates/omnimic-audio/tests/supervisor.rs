//! Fault scenarios on the in-memory backend; no hardware or permission needed.
use omnimic_audio::{
    backend::*,
    capture::{CaptureReader, CaptureShared, capture_channel},
    playback::{PlaybackIo, SinkError, open_sink, ring_source},
    supervisor::*,
};
use omnimic_dsp::{BLOCK, Frame, FrameFlags};
use std::sync::Arc;

const MS: u64 = 1_000_000;

struct Rig {
    backend: FakeBackend,
    clock: FakeClock,
    supervisor: Supervisor<FakeBackend, FakeClock>,
    reader: CaptureReader,
    shared: Arc<CaptureShared>,
    noise: u32,
}
impl Rig {
    fn new(devices: Vec<DeviceInfo>, config: CaptureConfig) -> Self {
        let default = devices.first().map(|d| d.id);
        let backend = FakeBackend::new(devices, default);
        let clock = FakeClock::default();
        clock.advance_ns(1000 * MS);
        let (io, reader, shared) = capture_channel();
        let supervisor = Supervisor::new(
            backend.clone(),
            clock.clone(),
            config,
            io,
            Arc::clone(&shared),
        );
        Self {
            backend,
            clock,
            supervisor,
            reader,
            shared,
            noise: 1,
        }
    }
    fn usb() -> Self {
        let mic = FakeBackend::device(7, "mic", Transport::Usb);
        Self::new(vec![mic], CaptureConfig::default())
    }
    fn noise(&mut self) -> f32 {
        self.noise ^= self.noise << 13;
        self.noise ^= self.noise >> 17;
        self.noise ^= self.noise << 5;
        (f64::from(self.noise) / f64::from(u32::MAX) - 0.5) as f32
    }
    /// One 10 ms cycle delivering `samples` captured samples.
    fn cycle(&mut self, samples: usize) -> Vec<Frame> {
        let pcm: Vec<f32> = (0..samples).map(|_| self.noise()).collect();
        self.cycle_with(&pcm)
    }
    fn cycle_with(&mut self, pcm: &[f32]) -> Vec<Frame> {
        self.clock.advance_ns(10 * MS);
        if !pcm.is_empty() {
            self.backend.feed(pcm, self.clock.now_ns());
        }
        self.supervisor.tick();
        std::iter::from_fn(|| self.reader.read(self.clock.now_ns())).collect()
    }
    fn run_to(&mut self, wanted: State) {
        for _ in 0..2000 {
            if self.supervisor.state() == wanted {
                return;
            }
            self.cycle(BLOCK);
        }
        panic!("never reached {wanted:?}: {:?}", self.supervisor.state());
    }
    fn events(&self, bits: u32) {
        self.backend.with(|s| s.events |= bits);
    }
}

#[test]
fn walks_the_documented_states() {
    let mut rig = Rig::usb();
    assert_eq!(rig.supervisor.state(), State::Resolving);
    assert_eq!(rig.supervisor.tick(), State::Starting);
    assert_eq!(rig.supervisor.tick(), State::Starting);
    assert_eq!(rig.backend.with(|s| s.opened.clone()), [7]);
    rig.cycle(BLOCK);
    assert_eq!(rig.supervisor.state(), State::Running);
    rig.events(event::SERVICE_RESTARTED);
    assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
    assert!(matches!(rig.supervisor.tick(), State::Backoff { .. }));
    rig.run_to(State::Running);
    assert_eq!(rig.supervisor.stats().starts, 2);
}

#[test]
fn stall_boundary_and_paced_silence() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    let mut silence = 0;
    for _ in 0..29 {
        for frame in rig.cycle(0) {
            assert!(frame.flags.contains(FrameFlags::SUBSTITUTED_SILENCE));
            assert_eq!(frame.pcm, [0.; BLOCK]);
            silence += 1;
        }
    }
    assert_eq!(rig.supervisor.state(), State::Running);
    assert!((24..=26).contains(&silence), "{silence}");
    rig.cycle(0);
    assert_eq!(rig.supervisor.state(), State::Fault(Fault::Stalled));
    rig.run_to(State::Running);
    let frames = rig.cycle(BLOCK);
    assert!(!frames[0].flags.contains(FrameFlags::SUBSTITUTED_SILENCE));
}

#[test]
fn start_without_a_callback_stalls() {
    let mut rig = Rig::usb();
    for _ in 0..299 {
        rig.cycle(0);
    }
    assert_eq!(rig.supervisor.state(), State::Starting);
    for _ in 0..5 {
        rig.cycle(0);
    }
    assert_eq!(rig.supervisor.stats().last_fault, Some(Fault::Stalled));
}

#[test]
fn frozen_input_is_silenced_at_once_and_climbs_the_ladder() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    let loops: Vec<f32> = (0..1440).map(|_| rig.noise()).collect();
    let mut cycle = 0;
    for rung in 1..=3_u64 {
        while rig.supervisor.stats().frozen_resets < rung {
            let at = cycle % 3 * BLOCK;
            cycle += 1;
            assert!(cycle < 500, "loop never detected");
            let frames = rig.cycle_with(&loops[at..at + BLOCK]);
            if rig.shared.frozen_period().is_some() {
                assert_eq!(rig.shared.frozen_period(), Some(1440));
                let last = frames.last().expect("frame");
                assert!(last.flags.contains(FrameFlags::SUBSTITUTED_SILENCE));
                assert_eq!(last.pcm, [0.; BLOCK]);
            }
        }
        assert_eq!(rig.supervisor.state(), State::Fault(Fault::Frozen));
        let writes = rig.backend.with(|s| s.rate_writes.len());
        assert_eq!(writes, if rung <= 2 { 0 } else { 2 }, "rung {rung}");
        let now = rig.clock.now_ns();
        let State::Backoff { until_ns } = rig.supervisor.tick() else {
            panic!("expected backoff");
        };
        assert_eq!(until_ns > now, rung > 2, "rung {rung}");
    }
    // Good audio after the reset reaches the reader again.
    rig.run_to(State::Running);
    let frames = rig.cycle(BLOCK);
    assert!(frames.iter().any(|f| f.pcm != [0.; BLOCK]));
    assert_eq!(rig.shared.frozen_period(), None);
}

#[test]
fn silence_is_dead_not_frozen() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    for _ in 0..250 {
        rig.cycle_with(&[0.; BLOCK]);
    }
    assert_eq!(rig.supervisor.state(), State::Running);
    assert!(rig.shared.dead_input());
}

#[test]
fn measured_rate_tolerance() {
    for (samples, ok) in [(480, true), (475, true), (441, false), (500, false)] {
        let mut rig = Rig::usb();
        rig.run_to(State::Running);
        for _ in 0..250 {
            rig.cycle(samples);
        }
        let fault = rig.supervisor.stats().last_fault;
        let expected = (!ok).then_some(Fault::RateMismatch);
        assert_eq!(fault, expected, "{samples} samples per 10 ms");
    }
}

#[test]
fn nominal_rate_is_attempted_once() {
    let mut rig = Rig::usb();
    rig.backend.with(|s| {
        s.devices[0].sample_rate = 44_100.;
        s.rate_settable = false;
    });
    for _ in 0..600 {
        rig.cycle(0);
    }
    assert_eq!(rig.supervisor.stats().last_fault, Some(Fault::RateMismatch));
    assert_eq!(rig.backend.with(|s| s.rate_writes.clone()), [(7, 48_000.)]);
    assert!(rig.backend.with(|s| s.opened.is_empty()));

    let mut rig = Rig::usb();
    rig.backend.with(|s| s.devices[0].sample_rate = 44_100.);
    rig.run_to(State::Running);
    assert_eq!(rig.supervisor.stats().faults, 0);
}

#[test]
fn rate_change_and_removal_while_running() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    rig.backend.with(|s| s.devices[0].sample_rate = 44_100.);
    rig.events(event::NOMINAL_RATE);
    assert_eq!(rig.supervisor.tick(), State::Fault(Fault::RateMismatch));

    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    let mic = rig.backend.with(|s| s.devices.pop()).expect("mic");
    rig.events(event::DEVICE_ALIVE);
    assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
    for _ in 0..100 {
        rig.cycle(0);
    }
    assert_ne!(rig.supervisor.state(), State::Running);
    rig.backend.with(|s| s.devices.push(mic));
    rig.events(event::DEVICES);
    rig.run_to(State::Running);
}

#[test]
fn sleep_jump_restarts_only_above_one_second() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    rig.clock.sleep_ns(1000 * MS);
    rig.cycle(BLOCK);
    assert_eq!(rig.supervisor.state(), State::Running);
    rig.clock.sleep_ns(1001 * MS);
    rig.cycle(BLOCK);
    assert_eq!(rig.supervisor.state(), State::Fault(Fault::Lost));
    assert_eq!(rig.supervisor.stats().wakes, 1);
    rig.run_to(State::Running);
}

#[test]
fn denied_or_refused_inputs_are_never_opened() {
    for authorization in [
        MicAuthorization::Denied,
        MicAuthorization::Restricted,
        MicAuthorization::NotDetermined,
    ] {
        let mut rig = Rig::usb();
        rig.backend.with(|s| s.authorization = authorization);
        assert_eq!(rig.supervisor.tick(), State::Fault(Fault::TccDenied));
        assert!(rig.backend.with(|s| s.opened.is_empty()));
    }
    for transport in [Transport::Virtual, Transport::Aggregate] {
        for input in [None, Some("loop".to_owned())] {
            let device = FakeBackend::device(3, "loop", transport);
            let mut config = CaptureConfig {
                input,
                allow_virtual_input: false,
            };
            let mut rig = Rig::new(vec![device.clone()], config.clone());
            assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Refused));
            for _ in 0..500 {
                rig.cycle(0);
            }
            assert!(rig.backend.with(|s| s.opened.is_empty()));
            config.allow_virtual_input = true;
            Rig::new(vec![device], config).run_to(State::Running);
        }
    }
    let mut rig = Rig::usb();
    rig.backend.with(|s| s.float_format = false);
    rig.supervisor.tick();
    assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Refused));
}

#[test]
fn open_failure_keeps_the_ring_for_the_retry() {
    let mut rig = Rig::usb();
    rig.backend.with(|s| {
        s.open_errors
            .extend([BackendError::Os(-1), BackendError::Lost]);
    });
    rig.run_to(State::Running);
    assert_eq!(rig.supervisor.stats().faults, 2);
    assert_eq!(rig.cycle(BLOCK).len(), 1);
}

#[test]
fn default_input_changes_only_move_the_default_route() {
    let devices = vec![
        FakeBackend::device(1, "a", Transport::Usb),
        FakeBackend::device(2, "b", Transport::BuiltIn),
    ];
    let mut follow = Rig::new(devices.clone(), CaptureConfig::default());
    let pinned = CaptureConfig {
        input: Some("a".into()),
        ..CaptureConfig::default()
    };
    let mut pinned = Rig::new(devices, pinned);
    for (rig, opened) in [(&mut follow, vec![1, 2]), (&mut pinned, vec![1])] {
        rig.run_to(State::Running);
        rig.backend.with(|s| s.default_input = Some(2));
        rig.events(event::DEFAULT_INPUT);
        rig.supervisor.tick();
        rig.run_to(State::Running);
        assert_eq!(rig.backend.with(|s| s.opened.clone()), opened);
        assert_eq!(rig.supervisor.stats().faults, 0);
    }
}

#[test]
fn configured_input_never_falls_back() {
    let config = CaptureConfig {
        input: Some("missing".into()),
        ..CaptureConfig::default()
    };
    let mic = FakeBackend::device(1, "mic", Transport::Usb);
    let mut rig = Rig::new(vec![mic.clone(), mic], config);
    assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
    let mut twins = rig.backend.with(|s| s.devices.clone());
    for (n, twin) in twins.iter_mut().enumerate() {
        twin.uid = format!("uid{n}");
    }
    let backend = FakeBackend::new(twins, None);
    assert_eq!(
        resolve_output(&backend, "mic"),
        Err(ResolveError::Ambiguous("mic".into()))
    );
}

#[test]
fn sink_never_uses_the_default_output() {
    let speakers = FakeBackend::device(1, "speakers", Transport::BuiltIn);
    let mut backend = FakeBackend::new(vec![speakers], Some(1));
    let (_tx, source, _) = ring_source(16);
    let (io, _) = PlaybackIo::new(Box::new(source));
    let Err((error, io)) = open_sink(&mut backend, "BlackHole2ch_UID", io) else {
        panic!("opened a fallback device");
    };
    let missing = ResolveError::Missing("BlackHole2ch_UID".into());
    assert_eq!(error, SinkError::Resolve(missing));
    assert!(backend.with(|s| s.opened.is_empty()));
    backend.with(|s| {
        let hole = FakeBackend::device(9, "BlackHole2ch_UID", Transport::Virtual);
        s.devices.push(hole);
    });
    assert!(open_sink(&mut backend, "BlackHole2ch_UID", io).is_ok());
    assert_eq!(backend.with(|s| s.opened.clone()), [9]);
    backend.close_playback(());
}
