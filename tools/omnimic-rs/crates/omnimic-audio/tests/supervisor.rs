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

fn uid(uid: &str) -> DeviceSelector {
    DeviceSelector::Uid(uid.into())
}
fn name(name: &str) -> DeviceSelector {
    DeviceSelector::Name(name.into())
}
fn pin(input: DeviceSelector) -> CaptureConfig {
    CaptureConfig {
        input: Some(input),
        ..CaptureConfig::default()
    }
}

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
    fn cycle_state(&mut self) -> State {
        self.cycle(0);
        self.supervisor.state()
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
    /// Replay a loop until the supervisor reports one more frozen buffer.
    fn freeze(&mut self) {
        let loops: Vec<f32> = (0..1440).map(|_| self.noise()).collect();
        let resets = self.supervisor.stats().frozen_resets;
        for block in loops.chunks(BLOCK).cycle().take(200) {
            self.cycle_with(block);
            if self.supervisor.stats().frozen_resets > resets {
                return;
            }
        }
        panic!("loop never detected");
    }
    fn opened(&self) -> Vec<DeviceId> {
        self.backend.with(|s| s.opened.clone())
    }
    fn rate_writes(&self) -> Vec<(DeviceId, f64)> {
        self.backend.with(|s| s.rate_writes.clone())
    }
    fn events(&self, bits: u32) {
        self.backend.notify(bits);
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
        for input in [None, Some(uid("loop")), Some(name("loop"))] {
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

/// OmniMic's own device, or one that is named like it.
fn own_devices() -> Vec<DeviceInfo> {
    // The guard must not depend on the driver reporting itself as virtual.
    let transports = [
        Transport::Virtual,
        Transport::Usb,
        Transport::BuiltIn,
        Transport::Unknown,
    ];
    let names = [
        (OMNIMIC_UID, "OmniMic"),
        (OMNIMIC_UID, "renamed"),
        ("other", "OmniMic"),
        ("other", "My OMNIMIC 2"),
        ("other", "omnimic"),
    ];
    let devices = transports.into_iter().flat_map(|transport| {
        names.map(|(uid, name)| DeviceInfo {
            name: name.into(),
            output_channels: 0,
            ..FakeBackend::device(9, uid, transport)
        })
    });
    devices.collect()
}

#[test]
fn omnimic_never_captures_itself() {
    for device in own_devices() {
        assert!(is_omnimic_device(&device));
        for input in [None, Some(uid(&device.uid)), Some(name(&device.name))] {
            let mut config = CaptureConfig {
                input,
                allow_virtual_input: false,
            };
            let mut rig = Rig::new(vec![device.clone()], config.clone());
            assert_eq!(
                resolve_input(&rig.backend, &config),
                Err(ResolveError::SelfCapture(device.name.clone()))
            );
            assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Refused));
            for _ in 0..500 {
                rig.cycle(0);
            }
            assert!(rig.opened().is_empty());
            // The self-test records it on purpose.
            config.allow_virtual_input = true;
            let mut rig = Rig::new(vec![device.clone()], config);
            rig.run_to(State::Running);
            assert_eq!(rig.opened(), [9]);
        }
    }
    let mic = FakeBackend::device(1, "PodMic USB", Transport::Usb);
    assert!(!is_omnimic_device(&mic));
}

#[test]
fn omnimic_as_the_promoted_default_is_refused_until_the_microphone_returns() {
    for own in own_devices() {
        let mic = FakeBackend::device(1, "PodMic USB", Transport::Usb);
        let mut rig = Rig::new(vec![mic.clone(), own], CaptureConfig::default());
        rig.run_to(State::Running);
        // The microphone is unplugged, and macOS picks the only input left.
        rig.backend.with(|s| {
            s.devices.remove(0);
            s.default_input = Some(9);
        });
        rig.events(event::DEVICES | event::DEVICE_ALIVE | event::DEFAULT_INPUT);
        for _ in 0..500 {
            assert_ne!(rig.cycle_state(), State::Running);
        }
        assert_eq!(rig.supervisor.stats().last_fault, Some(Fault::Refused));
        assert_eq!(rig.opened(), [1]);
        rig.backend.with(|s| {
            s.devices.push(mic);
            s.default_input = Some(1);
        });
        rig.events(event::DEVICES | event::DEFAULT_INPUT);
        rig.run_to(State::Running);
        assert_eq!(rig.opened(), [1, 1]);
    }
}

#[test]
fn omnimic_as_the_new_default_beside_the_microphone_is_refused() {
    let mic = FakeBackend::device(1, "PodMic USB", Transport::Usb);
    for own in own_devices() {
        let mut rig = Rig::new(vec![mic.clone(), own], CaptureConfig::default());
        rig.run_to(State::Running);
        rig.backend.with(|s| s.default_input = Some(9));
        rig.events(event::DEFAULT_INPUT);
        for _ in 0..300 {
            assert_ne!(rig.cycle_state(), State::Running);
        }
        assert_eq!(rig.opened(), [1]);
    }
}

#[test]
fn an_input_can_be_discovered_by_uid() {
    let mut own = FakeBackend::device(9, OMNIMIC_UID, Transport::Virtual);
    own.output_channels = 0;
    let backend = FakeBackend::new(vec![own.clone()], None);
    assert_eq!(resolve_input_by_uid(&backend, OMNIMIC_UID), Ok(own));
    assert_eq!(
        resolve_input_by_uid(&backend, "BlackHole2ch_UID"),
        Err(ResolveError::Missing(uid("BlackHole2ch_UID")))
    );
    backend.with(|s| s.devices[0].input_channels = 0);
    assert_eq!(
        resolve_input_by_uid(&backend, OMNIMIC_UID),
        Err(ResolveError::NoChannels(OMNIMIC_UID.into()))
    );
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
    let mut pinned = Rig::new(devices, pin(uid("a")));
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
    let mic = FakeBackend::device(1, "mic", Transport::Usb);
    for input in [uid("missing"), name("missing")] {
        let mut rig = Rig::new(vec![mic.clone()], pin(input));
        assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
    }
    let mut twins = vec![mic.clone(), mic];
    for (n, twin) in twins.iter_mut().enumerate() {
        twin.uid = format!("uid{n}");
    }
    let backend = FakeBackend::new(twins, None);
    assert_eq!(
        resolve_output(&backend, &name("mic")),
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
    let missing = SinkError::Resolve(ResolveError::Missing(uid("BlackHole2ch_UID")));
    assert_eq!(error, missing);
    // Neither does a device merely named like the UID.
    backend.with(|s| s.devices[0].name = "BlackHole2ch_UID".into());
    let Err((error, io)) = open_sink(&mut backend, "BlackHole2ch_UID", io) else {
        panic!("opened a device by name");
    };
    assert_eq!(error, missing);
    assert!(backend.with(|s| s.opened.is_empty()));
    backend.with(|s| {
        let hole = FakeBackend::device(9, "BlackHole2ch_UID", Transport::Virtual);
        s.devices.push(hole);
    });
    assert!(open_sink(&mut backend, "BlackHole2ch_UID", io).is_ok());
    assert_eq!(backend.with(|s| s.opened.clone()), [9]);
    backend.close_playback(());
}

#[test]
fn sink_rechecks_the_device_after_a_rate_change() {
    const UID: &str = "BlackHole2ch_UID";
    let missing = SinkError::Resolve(ResolveError::Missing(uid(UID)));
    let lost = SinkError::Backend(BackendError::Lost);
    let no_channels = SinkError::Resolve(ResolveError::NoChannels(UID.into()));
    let cases: [(Change, SinkError, Option<u32>); 5] = [
        // The speakers took over the ID, and BlackHole is gone or was renumbered.
        (|s| drop(s.devices.remove(0)), missing.clone(), None),
        (|s| s.devices[0].id = 3, lost.clone(), Some(3)),
        // Only the identity changed.
        (|s| s.devices[0].uid = "other".into(), missing, None),
        (|s| s.devices[0].transport = Transport::Usb, lost, Some(9)),
        (|s| s.devices[0].output_channels = 0, no_channels, None),
    ];
    for (n, (change, expected, retried)) in cases.into_iter().enumerate() {
        let mut hole = FakeBackend::device(9, UID, Transport::Virtual);
        hole.sample_rate = 44_100.;
        let speakers = FakeBackend::device(1, "speakers", Transport::BuiltIn);
        let mut backend = FakeBackend::new(vec![hole, speakers], None);
        backend.with(|s| {
            s.after_rate_write = Some(Box::new(move |s| {
                change(s);
                if !s.devices.iter().any(|d| d.id == 9) {
                    s.devices.last_mut().expect("speakers").id = 9;
                }
            }));
        });
        let (_tx, source, _) = ring_source(16);
        let (io, _) = PlaybackIo::new(Box::new(source));
        let Err((error, io)) = open_sink(&mut backend, UID, io) else {
            panic!("case {n}: opened without checking");
        };
        assert_eq!(error, expected, "case {n}");
        assert_eq!(backend.with(|s| s.rate_writes.clone()), [(9, 48_000.)]);
        assert!(backend.with(|s| s.opened.is_empty()));
        // A retry opens the device that has the UID now, if there is one.
        let retry = open_sink(&mut backend, UID, io);
        assert_eq!(retry.is_ok(), retried.is_some(), "case {n}");
        let opened: Vec<u32> = retried.into_iter().collect();
        assert_eq!(backend.with(|s| s.opened.clone()), opened);
    }

    // An undisturbed rate change still opens the sink.
    let mut hole = FakeBackend::device(9, UID, Transport::Virtual);
    hole.sample_rate = 44_100.;
    let mut backend = FakeBackend::new(vec![hole], None);
    let (_tx, source, _) = ring_source(16);
    let (io, _) = PlaybackIo::new(Box::new(source));
    assert!(open_sink(&mut backend, UID, io).is_ok());
    assert_eq!(backend.with(|s| s.opened.clone()), [9]);
}

#[test]
fn uid_and_name_selectors_never_match_each_other() {
    let mut impostor = FakeBackend::device(1, "impostor", Transport::Usb);
    impostor.name = "mic-uid".into();
    let mut rig = Rig::new(vec![impostor.clone()], pin(uid("mic-uid")));
    for _ in 0..300 {
        rig.cycle(BLOCK);
    }
    assert_eq!(rig.supervisor.stats().last_fault, Some(Fault::Lost));
    assert!(rig.opened().is_empty());

    let mut mic = FakeBackend::device(2, "mic-uid", Transport::Usb);
    mic.name = "Mic".into();
    let backend = FakeBackend::new(vec![impostor, mic], None);
    let find = |selector| resolve_output(&backend, &selector).map(|d| d.id);
    assert_eq!(find(uid("mic-uid")), Ok(2));
    assert_eq!(find(name("mic-uid")), Ok(1));
    assert_eq!(find(name("Mic")), Ok(2));
    assert_eq!(find(uid("Mic")), Err(ResolveError::Missing(uid("Mic"))));
}

type Change = fn(&mut FakeState);

/// Apply `change` right after resolution, or while startup waits for a rate change.
fn start_during(change: Change, while_preparing: bool, config: CaptureConfig) -> Rig {
    let devices = vec![
        FakeBackend::device(1, "a", Transport::Usb),
        FakeBackend::device(2, "b", Transport::BuiltIn),
    ];
    let mut rig = Rig::new(devices, config);
    assert_eq!(rig.supervisor.tick(), State::Starting);
    rig.backend.with(|s| {
        if while_preparing {
            s.devices[0].sample_rate = 44_100.;
            s.after_rate_write = Some(Box::new(change));
        } else {
            change(s);
        }
    });
    // No event arrives: startup must check for itself.
    rig.supervisor.tick();
    assert!(rig.opened().is_empty(), "opened without checking");
    let writes = if while_preparing { 1 } else { 0 };
    assert_eq!(rig.rate_writes().len(), writes);
    rig
}

#[test]
fn startup_rechecks_what_was_resolved() {
    for preparing in [false, true] {
        let start = |change: Change| start_during(change, preparing, CaptureConfig::default());

        // The default moved: follow it without calling that a fault.
        let mut rig = start(|s| s.default_input = Some(2));
        assert_eq!(rig.supervisor.state(), State::Resolving);
        rig.run_to(State::Running);
        assert_eq!(rig.opened(), [2]);
        assert_eq!(rig.supervisor.stats().faults, 0);

        // The ID now belongs to a loopback device, or the device became one.
        let rig = start(|s| s.devices[0] = FakeBackend::device(1, "loop", Transport::Virtual));
        assert_eq!(rig.supervisor.state(), State::Fault(Fault::Refused));
        let rig = start(|s| s.devices[0].transport = Transport::Aggregate);
        assert_eq!(rig.supervisor.state(), State::Fault(Fault::Refused));

        // The ID now belongs to another allowed microphone, or changed transport.
        let reused: [Change; 2] = [
            |s| s.devices[0].uid = "c".into(),
            |s| s.devices[0].transport = Transport::Bluetooth,
        ];
        for change in reused {
            let mut rig = start(change);
            assert_eq!(rig.supervisor.state(), State::Resolving);
            rig.run_to(State::Running);
            let current = rig.backend.with(|s| s.devices[0].clone());
            assert_eq!(rig.supervisor.device(), Some(&current));
        }

        let rig = start(|s| s.authorization = MicAuthorization::Denied);
        assert_eq!(rig.supervisor.state(), State::Fault(Fault::TccDenied));

        let rig = start(|s| s.default_input = None);
        assert_eq!(rig.supervisor.state(), State::Fault(Fault::Lost));

        // A pinned device came back under another ID, and its old ID was reused.
        let renumber: Change = |s| {
            s.devices[0].id = 3;
            s.devices[1].id = 1;
        };
        let mut rig = start_during(renumber, preparing, pin(uid("a")));
        assert_eq!(rig.supervisor.state(), State::Resolving);
        rig.run_to(State::Running);
        assert_eq!(rig.opened(), [3]);

        let gone: Change = |s| drop(s.devices.remove(0));
        let rig = start_during(gone, preparing, pin(uid("a")));
        assert_eq!(rig.supervisor.state(), State::Fault(Fault::Lost));
    }
}

#[test]
fn fixed_rate_device_recovers_from_repeated_freezes() {
    let mut rig = Rig::usb();
    rig.backend.with(|s| s.rate_settable = false);
    rig.run_to(State::Running);
    for _ in 0..3 {
        rig.freeze();
    }
    rig.run_to(State::Running);
    assert_eq!(rig.supervisor.stats().last_fault, Some(Fault::Frozen));
    assert_eq!(rig.opened().len(), 4);
    // Only the bounce was tried. There was no change to undo.
    assert_eq!(rig.rate_writes(), [(7, 44_100.); 2]);
    let error = rig.supervisor.stats().last_error.clone();
    assert!(error.is_some_and(|e| e.contains("rate bounce failed")));

    // Thirty healthy seconds clear the ladder, so the next freeze starts at the bottom.
    for _ in 0..3_010 {
        rig.cycle(BLOCK);
    }
    rig.freeze();
    rig.run_to(State::Running);
    assert_eq!(rig.rate_writes().len(), 2);
}

#[test]
fn rejected_bounce_still_checks_the_actual_format() {
    // The device reports failure, but its rate changes anyway.
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    rig.freeze();
    rig.run_to(State::Running);
    rig.backend.with(|s| {
        s.rate_settable = false;
        s.after_rate_write = Some(Box::new(|s| {
            s.devices[0].sample_rate = 44_100.;
            s.rate_settable = true;
        }));
    });
    rig.freeze();
    rig.run_to(State::Running);
    assert_eq!(rig.rate_writes(), [(7, 44_100.), (7, 48_000.)]);
    assert_eq!(rig.supervisor.stats().faults, 2);

    // A device that is stuck at the wrong rate is never opened.
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    rig.freeze();
    rig.run_to(State::Running);
    rig.freeze();
    rig.backend.with(|s| {
        s.rate_settable = false;
        s.devices[0].sample_rate = 44_100.;
    });
    for _ in 0..500 {
        rig.cycle(BLOCK);
    }
    assert_eq!(rig.supervisor.stats().last_fault, Some(Fault::RateMismatch));
    assert_eq!(rig.opened().len(), 2);
}

#[test]
fn the_frozen_ladder_belongs_to_one_device() {
    let devices = vec![
        FakeBackend::device(1, "a", Transport::Usb),
        FakeBackend::device(2, "b", Transport::Usb),
    ];
    let mut rig = Rig::new(devices, CaptureConfig::default());
    rig.run_to(State::Running);
    rig.freeze();
    rig.freeze();
    // The other device starts without a bounce, and climbs its own ladder.
    rig.backend.with(|s| s.default_input = Some(2));
    rig.events(event::DEFAULT_INPUT);
    rig.run_to(State::Running);
    assert_eq!(rig.opened(), [1, 1, 2]);
    rig.freeze();
    let now = rig.clock.now_ns();
    assert_eq!(rig.supervisor.tick(), State::Backoff { until_ns: now });
    rig.run_to(State::Running);
    assert!(rig.rate_writes().is_empty());
    rig.freeze();
    rig.run_to(State::Running);
    assert_eq!(rig.rate_writes(), [(2, 44_100.), (2, 48_000.)]);
}

#[test]
fn a_service_restart_rebuilds_the_listeners() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    for restarts in 1..=3 {
        rig.backend.restart_service();
        rig.events(event::DEFAULT_INPUT); // Lost: nobody is listening.
        assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
        rig.run_to(State::Running);
        assert_eq!(rig.backend.with(|s| s.listener_rebuilds), restarts);
    }
    // System events work again.
    rig.backend.with(|s| {
        s.devices
            .push(FakeBackend::device(8, "new", Transport::Usb));
        s.default_input = Some(8);
    });
    rig.events(event::DEFAULT_INPUT);
    rig.supervisor.tick();
    rig.run_to(State::Running);
    assert_eq!(rig.opened().last(), Some(&8));
}

#[test]
fn a_restart_is_noticed_in_every_state() {
    // Between resolution and startup.
    let mut rig = Rig::usb();
    assert_eq!(rig.supervisor.tick(), State::Starting);
    rig.backend.restart_service();
    assert_eq!(rig.supervisor.tick(), State::Resolving);
    assert!(rig.opened().is_empty());
    rig.run_to(State::Running);
    assert_eq!(rig.backend.with(|s| s.listener_rebuilds), 1);

    // Together with a wake-up, which faults first.
    rig.backend.restart_service();
    rig.clock.sleep_ns(5_000 * MS);
    assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
    // And again while backing off.
    assert!(matches!(rig.supervisor.tick(), State::Backoff { .. }));
    rig.backend.restart_service();
    rig.run_to(State::Running);
    assert_eq!(rig.backend.with(|s| s.listener_rebuilds), 2);
}

#[test]
fn failed_listener_registration_is_reported_and_retried() {
    let mut rig = Rig::usb();
    rig.run_to(State::Running);
    rig.backend.with(|s| {
        s.listener_errors
            .extend([BackendError::Os(-7), BackendError::Os(-7)]);
    });
    rig.backend.restart_service();
    for _ in 0..2 {
        rig.run_to(State::Resolving);
        assert_eq!(rig.supervisor.tick(), State::Fault(Fault::Lost));
        let error = rig.supervisor.stats().last_error.clone();
        assert!(error.is_some_and(|e| e.contains("listeners") && e.contains("-7")));
        assert_eq!(rig.opened().len(), 1, "captured without listeners");
    }
    rig.run_to(State::Running);
    assert_eq!(rig.backend.with(|s| s.listener_rebuilds), 1);
    assert_eq!(rig.supervisor.stats().faults, 3);
}

#[test]
fn startup_never_changes_the_rate_of_a_stale_device() {
    let devices = vec![
        FakeBackend::device(1, "a", Transport::Usb),
        FakeBackend::device(2, "b", Transport::Usb),
    ];
    let mut rig = Rig::new(devices, CaptureConfig::default());
    rig.backend.with(|s| s.devices[0].sample_rate = 44_100.);
    assert_eq!(rig.supervisor.tick(), State::Starting);
    rig.backend.with(|s| s.default_input = Some(2));
    rig.run_to(State::Running);
    assert_eq!(rig.opened(), [2]);
    assert!(rig.rate_writes().is_empty());
}
