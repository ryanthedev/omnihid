//! `omnimic selftest`: prove that the tone reaches exactly the selected remote.
//!
//! Tier 1 measures what each sink's render callback writes to BlackHole. It needs no consent
//! from macOS. Tier 2 records BlackHole's input, as a meeting app does, which does need it.
use crate::{
    audio::hal::HalBackend,
    config::{Config, LocalMode},
    control,
    denoise::{Denoiser, DenoiserConfig, DenoiserKind},
    driver,
    dsp::{
        BLOCK, Frame, RATE,
        pipeline::{Pipeline, Settings},
    },
    ops::{Call, Ops, VERSION, remote_path},
    router::{self, Router},
    sink::{self, AUTO_DEVICE},
    transport::{Energy, Launch, Log, Remote},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub const TONE_HZ: u32 = 440;
pub const TCC_ZEROED: &str = "PLAYOUT_OK_LOOPBACK_TCC_ZEROED";
const CONNECT: Duration = Duration::from_secs(30);
const SWITCH: Duration = Duration::from_secs(10);
/// Lets the first blocks after a switch fade in.
const SETTLE: Duration = Duration::from_millis(300);
const WINDOW: Duration = Duration::from_secs(1);
/// The remote may wait 30 s for an answer to its prompt, and then records.
const PROBE: Duration = Duration::from_secs(48);

/// The process exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Outcome {
    /// Both tiers passed on every remote.
    Passed = 0,
    /// Something was not routed, leaked, or could not be measured.
    Failed = 1,
    /// Tier 1 passed everywhere, but macOS kept the recording from Tier 2.
    TccZeroed = 2,
}
/// Whether `rms` is what a remote should play or record while the tone goes to one of them.
fn level_ok(active: bool, rms: f64) -> bool {
    if active {
        (0.14..=0.21).contains(&rms)
    } else {
        (0. ..0.001).contains(&rms)
    }
}
/// The report of `omnimic sink --probe-input`.
#[derive(Debug, Clone, Deserialize)]
pub struct Probe {
    pub ok: bool,
    pub authorization: String,
    pub rms: f64,
    pub peak: f64,
    pub samples: u64,
    pub error: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loopback {
    Passed,
    TccZeroed,
    Failed(String),
}
impl Probe {
    /// Zeros are blamed on consent only when macOS says that consent is missing. With
    /// consent they mean that BlackHole really is silent, which is a routing failure.
    pub fn judge(&self, active: bool) -> Loopback {
        if self.authorization != "authorized" && self.rms == 0. && self.peak == 0. {
            return Loopback::TccZeroed;
        }
        if !self.ok || self.samples == 0 {
            let error = self.error.as_deref().unwrap_or("nothing was recorded");
            return Loopback::Failed(error.into());
        }
        if level_ok(active, self.rms) {
            return Loopback::Passed;
        }
        Loopback::Failed(if active && self.peak == 0. {
            "Virtual mic input is silent although microphone access is granted. Check its \
             volume and mute in Audio MIDI Setup"
                .into()
        } else {
            format!("rms {:.5} is out of range", self.rms)
        })
    }
}

/// The remotes under test, by name.
pub trait Stage {
    /// Send the tone to `name` only, and return once it plays there and nowhere else.
    fn activate(&mut self, name: &str) -> io::Result<()>;
    /// Tier 1: the RMS that each sink's callback writes to its device.
    fn rendered(&mut self) -> BTreeMap<String, io::Result<f64>>;
    /// Tier 2: what each remote records from the device.
    fn recorded(&mut self) -> BTreeMap<String, io::Result<Probe>>;
}
/// Send the tone to each remote in turn, and measure all of them every time.
pub fn judge(stage: &mut impl Stage, names: &[String], say: &dyn Fn(&str)) -> Outcome {
    let (mut failed, mut zeroed) = (names.is_empty(), BTreeMap::new());
    for active in names {
        if let Err(e) = stage.activate(active) {
            say(&format!("FAIL tone to {active}: {e}"));
            failed = true;
            continue;
        }
        let (rendered, recorded) = (stage.rendered(), stage.recorded());
        for name in names {
            let is_active = name == active;
            let what = if is_active { "active" } else { "inactive" };
            let mut report = |tier: &str, verdict: Result<String, String>| {
                failed |= verdict.is_err();
                let (mark, detail) = match verdict {
                    Ok(detail) => ("ok  ", detail),
                    Err(detail) => ("FAIL", detail),
                };
                say(&format!(
                    "{mark} {tier} tone to {active}: {name} ({what}): {detail}"
                ));
            };
            report(
                "tier 1",
                match rendered.get(name) {
                    Some(Ok(rms)) if level_ok(is_active, *rms) => Ok(format!("rms {rms:.5}")),
                    Some(Ok(rms)) => Err(format!("rms {rms:.5} is out of range")),
                    Some(Err(e)) => Err(e.to_string()),
                    None => Err("not measured".into()),
                },
            );
            let verdict = match recorded.get(name) {
                Some(Ok(probe)) => match probe.judge(is_active) {
                    Loopback::Passed => Ok(format!("rms {:.5}", probe.rms)),
                    Loopback::Failed(why) => Err(why),
                    Loopback::TccZeroed => {
                        say(&format!(
                            "TCC  tier 2 tone to {active}: {name} ({what}): microphone access is {}",
                            probe.authorization
                        ));
                        zeroed.insert(name.clone(), probe.authorization.clone());
                        continue;
                    }
                },
                Some(Err(e)) => Err(e.to_string()),
                None => Err("not measured".into()),
            };
            report("tier 2", verdict);
        }
    }
    for (name, authorization) in &zeroed {
        say(&tcc_help(name, authorization));
    }
    if failed {
        Outcome::Failed
    } else if zeroed.is_empty() {
        Outcome::Passed
    } else {
        say(&format!(
            "{TCC_ZEROED}: every remote plays correctly, but the loopback is unverified"
        ));
        Outcome::TccZeroed
    }
}
/// How to give a remote's SSH sessions microphone access.
pub fn tcc_help(name: &str, authorization: &str) -> String {
    let fix = match authorization {
        "not_determined" => {
            "Run this selftest again and answer the microphone prompt on that Mac's own screen"
        }
        "restricted" => {
            "A device management profile forbids it, so only its administrator can allow it"
        }
        _ => {
            "On that Mac, open System Settings > Privacy & Security > Microphone and turn on \
             sshd-keygen-wrapper, which SSH sessions run under. Then run this selftest again"
        }
    };
    format!(
        "{name}: microphone access for SSH sessions is {authorization}, so macOS withholds the \
         recording. {fix}."
    )
}

/// Voice-like harmonics under a syllable-like envelope.
fn speech(n: usize) -> f32 {
    let t = n as f64 / f64::from(RATE);
    let wave: f64 = (1..=12)
        .map(|k| (std::f64::consts::TAU * 140. * f64::from(k) * t).sin() / f64::from(k))
        .sum();
    let envelope = 0.55 - 0.45 * (std::f64::consts::TAU * 4. * t).cos();
    (0.25 * wave * envelope) as f32
}
/// Verify a denoiser passes the route-generation privacy wipe contract and reports
/// accurate end-to-end pipeline latency.
pub fn denoiser_contract(settings: Settings, denoiser: DenoiserConfig) -> Result<(), String> {
    let kind = denoiser.kind;
    // 1. Verify reported latency accuracy with an impulse through a unity-gain pipeline.
    let mut latency_pipe = Pipeline::with_processor(
        Settings::default(),
        Denoiser::new(denoiser).map_err(|e| format!("{kind:?}: {e}"))?,
    )
    .map_err(|e| format!("{kind:?}: {e}"))?;
    let reported_latency = latency_pipe.latency_frames();
    let expected_latency = match kind {
        DenoiserKind::Off => latency_pipe.limiter().latency_frames(),
        DenoiserKind::Rnnoise => BLOCK + latency_pipe.limiter().latency_frames(),
        DenoiserKind::Dfn3 => 4 * BLOCK + latency_pipe.limiter().latency_frames(),
    };
    if reported_latency != expected_latency {
        return Err(format!(
            "{kind:?}: reported latency {reported_latency} != expected {expected_latency}"
        ));
    }
    let total_hops = (19 + reported_latency).div_ceil(BLOCK) + 2;
    let mut impulse_audio = vec![0.0_f32; total_hops * BLOCK];
    impulse_audio[19] = 0.8;
    for hop in impulse_audio.as_chunks_mut::<BLOCK>().0 {
        latency_pipe.process(hop);
        if let Denoiser::Dfn3(worker) = latency_pipe.processor() {
            worker
                .wait_offline()
                .map_err(|e| format!("{kind:?} latency wait: {e}"))?;
        }
    }
    let (peak_idx, peak_val) = impulse_audio
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .ok_or_else(|| format!("{kind:?}: empty impulse buffer"))?;
    if peak_idx != 19 + reported_latency || peak_val.abs() <= 0.001 {
        return Err(format!(
            "{kind:?}: impulse peak at {peak_idx} (val {peak_val}) != expected {}",
            19 + reported_latency
        ));
    }
    let health = latency_pipe.processor().health();
    if health.faulted || health.missed_deadlines != 0 {
        return Err(format!(
            "{kind:?}: unhealthy during latency check: {health:?}"
        ));
    }

    // 2. Verify route-generation privacy wipe under the caller's `settings`: loud audio on
    // route_gen=1 must produce exact zero leakage after bumping to route_gen=2.
    let mut pipeline = Pipeline::with_processor(
        settings,
        Denoiser::new(denoiser).map_err(|e| format!("{kind:?}: {e}"))?,
    )
    .map_err(|e| format!("{kind:?}: {e}"))?;
    if pipeline.latency_frames() != reported_latency {
        return Err(format!("{kind:?}: latency mismatch under settings"));
    }
    for block in 0..8 {
        let mut frame = Frame {
            route_gen: 1,
            pcm: std::array::from_fn(|i| speech(block * BLOCK + i)),
            ..Frame::default()
        };
        pipeline.process_frame(&mut frame);
        if let Denoiser::Dfn3(worker) = pipeline.processor() {
            worker
                .wait_offline()
                .map_err(|e| format!("{kind:?} route 1 wait: {e}"))?;
        }
    }
    for hop in 0..8 {
        let mut frame = Frame {
            route_gen: 2,
            pcm: [0.0; BLOCK],
            ..Frame::default()
        };
        pipeline.process_frame(&mut frame);
        if let Denoiser::Dfn3(worker) = pipeline.processor() {
            worker
                .wait_offline()
                .map_err(|e| format!("{kind:?} route 2 wait: {e}"))?;
        }
        if frame.pcm.iter().any(|x| x.to_bits() != 0) {
            return Err(format!(
                "{kind:?}: audio crossed the route_gen fence on hop {hop}"
            ));
        }
    }
    let health = pipeline.processor().health();
    if health.faulted || health.missed_deadlines != 0 {
        return Err(format!(
            "{kind:?}: unhealthy after route_gen wipe: {health:?}"
        ));
    }
    Ok(())
}

/// Check the processing chain with the configured settings, without any device: speech
/// passes undamaged, silence stays silent, and a new route never hears the previous one.
pub fn dsp_contract(settings: Settings) -> Result<(), String> {
    let mut pipeline = Pipeline::new(settings);
    let mut run = |route_gen, input: &dyn Fn(usize) -> f32| {
        let mut frame = Frame {
            route_gen,
            ..Frame::default()
        };
        for (i, x) in frame.pcm.iter_mut().enumerate() {
            *x = input(i);
        }
        pipeline.process_frame(&mut frame);
        frame.pcm
    };
    let power = |pcm: &[f32]| pcm.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>();
    let ceiling = 10_f64.powf(settings.limiter_ceiling_dbfs / 20.) + 1e-4;
    let (mut heard, mut spoken) = (0., 0.);
    for block in 0..100 {
        let input = |i| speech(block * BLOCK + i);
        spoken += power(&std::array::from_fn::<_, BLOCK, _>(input));
        let out = run(1, &input);
        if !out.iter().all(|x| f64::from(x.abs()) <= ceiling) {
            return Err("speech exceeds the limiter ceiling".into());
        }
        heard += power(&out);
    }
    // The settings may lower the level by 12 dB and remove the lowest harmonics.
    if heard < spoken * 0.005 {
        return Err("speech does not get through".into());
    }
    // The fence comes in the middle of loud audio, which the limiter still holds.
    if run(2, &|_| 0.) != [0.; BLOCK] {
        return Err("audio crossed the route_gen fence".into());
    }
    for _ in 0..100 {
        if run(2, &|_| 0.) != [0.; BLOCK] {
            return Err("silence is not silent".into());
        }
    }
    for kind in [DenoiserKind::Rnnoise, DenoiserKind::Dfn3] {
        denoiser_contract(
            settings,
            DenoiserConfig {
                kind,
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// The real thing: a router of our own that sends the tone, and SSH for the recordings.
struct Remotes<'a> {
    ops: &'a Ops<'a>,
    router: Router,
    socket: PathBuf,
    /// SSH alias by name.
    aliases: BTreeMap<String, String>,
    /// Local Studio slot name when `OmniMic.driver` is installed on Studio.
    local_name: Option<String>,
    remote_bin: String,
}
impl Remotes<'_> {
    /// Wait until every remote satisfies `done`, or say which one does not and why.
    fn until(&self, limit: Duration, done: impl Fn(&Remote) -> bool) -> io::Result<()> {
        let deadline = Instant::now() + limit;
        loop {
            let waiting: Vec<_> = self.router.remotes().iter().filter(|r| !done(r)).collect();
            if waiting.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let why: Vec<_> = waiting
                    .iter()
                    .map(|r| {
                        let s = r.status();
                        let error = s.last_error.unwrap_or_else(|| "no error reported".into());
                        format!("{} (connected {}, {error})", r.name, s.connected)
                    })
                    .collect();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("not ready after {limit:?}: {}", why.join(", ")),
                ));
            }
            thread::sleep(self.ops.timing.poll);
        }
    }
}
impl Stage for Remotes<'_> {
    fn activate(&mut self, name: &str) -> io::Result<()> {
        self.until(CONNECT, |r| r.status().connected)?;
        let reply = control::request(&self.socket, &format!("lock {name}"))?;
        let generation = reply["route_gen"].as_u64().ok_or_else(|| {
            io::Error::other(format!("the test router refused the route: {reply}"))
        })?;
        self.until(SWITCH, |r| {
            let s = r.status();
            s.connected
                && s.playout_alive == (r.name == name)
                && u64::from(s.remote_route_gen) >= generation
        })?;
        if let Some(local) = &self.local_name {
            let want_local = local == name;
            let deadline = Instant::now() + SWITCH;
            loop {
                let ls = self.router.local_status();
                if ls.driver_installed
                    && ls.local_active == want_local
                    && u64::from(ls.local_route_gen) >= generation
                {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "Studio local virtual mic ({local}) did not reach active={want_local} at gen {generation}"
                        ),
                    ));
                }
                thread::sleep(self.ops.timing.poll);
            }
        }
        thread::sleep(SETTLE);
        Ok(())
    }
    fn rendered(&mut self) -> BTreeMap<String, io::Result<f64>> {
        let read = |r: &Arc<Remote>| Ok((r.energy(SWITCH)?, r.status().reconnects));
        let remotes = self.router.remotes();
        let before: Vec<io::Result<_>> = remotes.iter().map(read).collect();
        let local_before = self.local_name.as_ref().map(|_| self.router.local_energy());
        thread::sleep(WINDOW);
        let level = |(r, before): (&Arc<Remote>, io::Result<(Energy, u64)>)| {
            let (from, connection) = before?;
            let (to, same) = read(r)?;
            let samples = to.samples.saturating_sub(from.samples);
            if connection != same || samples < u64::from(RATE) / 2 {
                return Err(io::Error::other(format!(
                    "its output was interrupted: {samples} samples in {WINDOW:?}"
                )));
            }
            Ok(((to.power - from.power) / samples as f64).max(0.).sqrt())
        };
        let mut results: BTreeMap<String, io::Result<f64>> = remotes
            .iter()
            .zip(before)
            .map(|pair| (pair.0.name.clone(), level(pair)))
            .collect();
        if let (Some(local_name), Some((from_power, from_samples))) =
            (&self.local_name, local_before)
        {
            let (to_power, to_samples) = self.router.local_energy();
            let samples = to_samples.saturating_sub(from_samples);
            let res = if samples < u64::from(RATE) / 2 {
                Err(io::Error::other(format!(
                    "Studio local output was interrupted: {samples} samples in {WINDOW:?}"
                )))
            } else {
                Ok(((to_power - from_power) / samples as f64).max(0.).sqrt())
            };
            results.insert(local_name.clone(), res);
        }
        results
    }
    fn recorded(&mut self) -> BTreeMap<String, io::Result<Probe>> {
        let command = format!(
            "exec {} sink --probe-input 1",
            remote_path(&self.remote_bin)
        );
        let probe = |alias: &str| {
            let reply = self
                .ops
                .runner
                .run(&Call::ssh(alias, command.clone(), PROBE))?;
            // It exits with 1 when macOS denies access, but still reports what happened.
            serde_json::from_str(reply.stdout.trim())
                .map_err(|_| io::Error::other(format!("probe failed: {}", reply.explain())))
        };
        thread::scope(|scope| {
            let started: Vec<_> = self
                .aliases
                .iter()
                .map(|(name, alias)| (name.clone(), scope.spawn(|| probe(alias))))
                .collect();
            let local_probe = self.local_name.as_ref().map(|local_name| {
                (
                    local_name.clone(),
                    scope.spawn(|| {
                        let backend = HalBackend::new().map_err(io::Error::other)?;
                        let val = sink::probe_input(backend, AUTO_DEVICE, WINDOW);
                        serde_json::from_value::<Probe>(val).map_err(io::Error::other)
                    }),
                )
            });
            let mut map: BTreeMap<String, io::Result<Probe>> = started
                .into_iter()
                .map(|(name, t)| (name, t.join().expect("probe thread panicked")))
                .collect();
            if let Some((local_name, t)) = local_probe {
                map.insert(local_name, t.join().expect("local probe thread panicked"));
            }
            map
        })
    }
}
/// How the test router reaches the sinks. Tests replace this.
pub struct Wiring {
    pub launch: Launch,
    pub discover: crate::net::Discover,
}
impl Wiring {
    pub fn real(config: &Config, log: Log) -> Self {
        Self {
            launch: crate::transport::ssh(config.remote_bin.clone(), log),
            discover: Arc::new(crate::net::discover),
        }
    }
}
/// Run everything. The installed router must be stopped, and stays unable to start.
pub fn selftest(
    ops: &Ops<'_>,
    mut config: Config,
    wiring: Wiring,
    log: Log,
) -> io::Result<Outcome> {
    std::fs::create_dir_all(ops.layout.dir())?;
    let _lock = router::acquire(&ops.layout.router_lock()).map_err(|e| {
        let help = match e.kind() {
            io::ErrorKind::WouldBlock => ". Stop it first: omnimic stop",
            _ => "",
        };
        io::Error::new(e.kind(), format!("{e}{help}"))
    })?;
    if let Err(why) = dsp_contract((&config.dsp).into()) {
        ops.say(format!("FAIL DSP contract: {why}"));
        return Ok(Outcome::Failed);
    }
    ops.say("ok   DSP contract: speech, silence and route fence");
    let expected = format!("omnimic {VERSION}");

    let aliases: BTreeMap<_, _> = config
        .slots
        .values()
        .filter_map(|s| Some((s.name.clone(), s.ssh.clone()?)))
        .collect();
    if aliases.is_empty() {
        return Err(io::Error::other("no slot in the config has an ssh host"));
    }
    // Different versions may not understand each other, which would look like a dead link.
    for (name, alias) in &aliases {
        let command = format!("exec {} --version", remote_path(&config.remote_bin));
        let call = Call::ssh(alias, command, Duration::from_secs(20));
        let found = match ops.runner.run(&call) {
            Ok(r) if r.ok() && r.stdout.trim() == expected => continue,
            Ok(r) => r.explain(),
            Err(e) => e.to_string(),
        };
        ops.say(format!(
            "FAIL {name} does not run {expected}: {found}. Run omnimic deploy"
        ));
        return Ok(Outcome::Failed);
    }
    // A directory of its own, so that a saved mute cannot silence the tone and the test
    // leaves no state behind. The empty log keeps the firmware from moving the route.
    let dir = tempfile::Builder::new().prefix("omnimic").tempdir()?;
    let slots = dir.path().join("slots.log");
    std::fs::write(&slots, "")?;
    config.log_path = crate::ops::utf8(&slots)?.into();
    config.privacy = crate::config::Privacy {
        local_mode: LocalMode::Follow,
        ..crate::config::Privacy::default()
    };
    let local_slot_name = config
        .slots
        .values()
        .find(|s| s.ssh.is_none())
        .map(|s| s.name.clone());
    let local_name = match plan_local_driver(
        local_slot_name,
        std::path::Path::new(driver::INSTALLED_BUNDLE).exists(),
        driver::probe_live_hal(),
    ) {
        LocalDriverPlan::SkipNotInstalled => None,
        LocalDriverPlan::Verify(local) => {
            ops.say(format!(
                "OmniMic.driver live on Studio: verifying 3-Mac isolation including local slot {local}"
            ));
            Some(local)
        }
        LocalDriverPlan::Fail(reason) => {
            ops.say(format!("FAIL Studio local virtual mic: {reason}"));
            return Ok(Outcome::Failed);
        }
    };
    let remote_bin = config.remote_bin.clone();
    let options = router::Options {
        launch: wiring.launch,
        discover: wiring.discover,
        ..router::Options::new(dir.path().into(), config, Some(TONE_HZ), Arc::clone(&log))
    };
    let no_microphone = || Err::<crate::audio::hal::HalBackend, _>(io::Error::other("unused"));
    let mut names: Vec<_> = aliases.keys().cloned().collect();
    if let Some(local) = &local_name {
        names.push(local.clone());
    }
    let mut stage = Remotes {
        ops,
        router: Router::start(options, no_microphone, log)?,
        socket: dir.path().join("control.sock"),
        remote_bin,
        aliases,
        local_name,
    };
    Ok(judge(&mut stage, &names, &|line| ops.say(line)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalDriverPlan {
    SkipNotInstalled,
    Verify(String),
    Fail(String),
}

fn plan_local_driver(
    local_slot_name: Option<String>,
    bundle_installed: bool,
    hal_probe: Result<driver::HalProbeResult, String>,
) -> LocalDriverPlan {
    let live = matches!(&hal_probe, Ok(h) if h.live);
    if !bundle_installed && !live {
        return LocalDriverPlan::SkipNotInstalled;
    }
    let Some(name) = local_slot_name else {
        return LocalDriverPlan::Fail(
            "OmniMic.driver is installed or live on Studio, but no local slot (ssh: null) is configured in config.json".into(),
        );
    };
    match hal_probe {
        Ok(h) if h.healthy() => LocalDriverPlan::Verify(name),
        Ok(h) => LocalDriverPlan::Fail(format!(
            "OmniMic.driver is installed on Studio but unhealthy (live={}, rate={}, in={}, out={}, poisoned={})",
            h.live, h.sample_rate, h.input_channels, h.output_channels, h.poisoned
        )),
        Err(e) => LocalDriverPlan::Fail(format!(
            "OmniMic.driver is installed on Studio but HAL probe failed: {e}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_driver_plan_distinguishes_absent_healthy_unhealthy_and_probe_error() {
        let healthy = driver::HalProbeResult {
            live: true,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        };
        let not_live = driver::HalProbeResult {
            live: false,
            ..healthy.clone()
        };
        let poisoned = driver::HalProbeResult {
            poisoned: true,
            ..healthy.clone()
        };

        // Absent installation -> skip (with or without a local slot).
        assert_eq!(
            plan_local_driver(Some("mac".into()), false, Ok(not_live.clone())),
            LocalDriverPlan::SkipNotInstalled
        );
        assert_eq!(
            plan_local_driver(None, false, Ok(not_live.clone())),
            LocalDriverPlan::SkipNotInstalled
        );
        // Installed or live with no local slot configured -> fail (never silently skip).
        assert!(matches!(
            plan_local_driver(None, true, Ok(healthy.clone())),
            LocalDriverPlan::Fail(msg) if msg.contains("no local slot")
        ));
        assert!(matches!(
            plan_local_driver(None, false, Ok(healthy.clone())),
            LocalDriverPlan::Fail(msg) if msg.contains("no local slot")
        ));
        // Installed and healthy -> verify local slot.
        assert_eq!(
            plan_local_driver(Some("mac".into()), true, Ok(healthy)),
            LocalDriverPlan::Verify("mac".into())
        );
        // Installed but not live -> fail (must NOT silently skip).
        assert!(matches!(
            plan_local_driver(Some("mac".into()), true, Ok(not_live)),
            LocalDriverPlan::Fail(msg) if msg.contains("unhealthy")
        ));
        // Installed and poisoned -> fail.
        assert!(matches!(
            plan_local_driver(Some("mac".into()), true, Ok(poisoned)),
            LocalDriverPlan::Fail(msg) if msg.contains("unhealthy")
        ));
        // Installed and HAL probe error -> fail.
        assert!(matches!(
            plan_local_driver(Some("mac".into()), true, Err("coreaudio error".into())),
            LocalDriverPlan::Fail(msg) if msg.contains("HAL probe failed")
        ));
    }

    #[test]
    fn the_dsp_contract_holds_for_all_allowed_settings() {
        for gain_db in [-12., 0., 18.] {
            for hpf_hz in [0., 80., 300.] {
                for limiter_ceiling_dbfs in [-6., -0.1] {
                    let settings = Settings {
                        gain_db,
                        hpf_hz,
                        limiter_ceiling_dbfs,
                    };
                    assert_eq!(dsp_contract(settings), Ok(()), "{settings:?}");
                }
            }
        }
    }
    #[test]
    fn levels_have_exact_limits() {
        assert!(level_ok(true, 0.14) && level_ok(true, 0.21) && level_ok(true, 0.177));
        assert!(!level_ok(true, 0.139) && !level_ok(true, 0.211));
        assert!(level_ok(false, 0.) && !level_ok(false, 0.001));
        assert!(!level_ok(true, f64::NAN) && !level_ok(false, f64::NAN));
    }
}
