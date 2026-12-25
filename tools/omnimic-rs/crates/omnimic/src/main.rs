#[cfg(test)]
#[test]
fn embedded_plist() {
    let out = std::process::Command::new("otool")
        .arg("-l")
        .arg(std::env::current_exe().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success());
    let lines = String::from_utf8(out.stdout).unwrap();
    assert!(
        lines
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .windows(2)
            .any(|p| p == ["sectname __info_plist", "segname __TEXT"])
    );
}
use clap::{Parser, Subcommand, ValueEnum};
use omnimic::{
    alloc_count::Counting,
    audio::{
        backend::{AudioBackend, MicAuthorization},
        hal::HalBackend,
        tcc::{REQUEST_TIMEOUT, authorization_status, request_access},
    },
    bench,
    config::{self, Config, DenoiserKind, OverloadPolicy},
    control,
    denoise::DenoiserConfig,
    deploy, devices, diag, driver, install, net,
    ops::{self, Layout, Ops, System, Timing},
    process,
    router::{self, Router},
    selftest::{self, Wiring},
    sink::{self, replay},
};
use std::{
    fs::File,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

/// The DSP path must not use the heap, and `omnimic bench --offline` proves it.
#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DenoiserArg {
    Off,
    Rnnoise,
    Dfn3,
}
impl From<DenoiserArg> for DenoiserKind {
    fn from(arg: DenoiserArg) -> Self {
        match arg {
            DenoiserArg::Off => Self::Off,
            DenoiserArg::Rnnoise => Self::Rnnoise,
            DenoiserArg::Dfn3 => Self::Dfn3,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OverloadArg {
    /// Unfiltered voice.
    #[value(alias = "delayed_dry")]
    DelayedDry,
    /// Nothing at all.
    Silence,
}
impl From<OverloadArg> for OverloadPolicy {
    fn from(arg: OverloadArg) -> Self {
        match arg {
            OverloadArg::DelayedDry => Self::DelayedDry,
            OverloadArg::Silence => Self::Silence,
        }
    }
}

/// Routes the microphone to whichever Mac OmniHID is controlling.
#[derive(Parser)]
#[command(name = "omnimic", version = ops::VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    Status {
        /// Print text instead of JSON.
        #[arg(long)]
        pretty: bool,
        /// Print again after every change, and at least every 5 s, until interrupted.
        #[arg(long)]
        watch: bool,
    },
    Mute,
    Unmute,
    ToggleMute,
    /// Keep the microphone on one slot, wherever the keyboard is.
    #[command(alias = "lock")]
    Pin {
        /// The slot's number or name.
        target: String,
    },
    /// Let the microphone follow the keyboard again.
    #[command(alias = "unlock")]
    Follow,
    Logs,
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Route the microphone to the active slot.
    Run {
        /// Send a calibrated sine wave of this frequency instead of the microphone.
        #[arg(long, value_name = "HZ", value_parser = clap::value_parser!(u32).range(20..=20_000))]
        test_tone: Option<u32>,
    },
    /// Remote end, started by the router over SSH.
    Sink(SinkArgs),
    /// List audio devices.
    Devices,
    /// Build a release and copy it to every remote. Never touches v1's omnimic-sink.
    Deploy(Signing),
    /// Install and start the router on this Mac Studio, after backing up v1.
    Install(Signing),
    /// Stop and remove the router. Keeps the config and the v1 backup.
    Uninstall,
    Start,
    Stop,
    /// Play a tone on each remote in turn and measure all of them. Stop the router first.
    ///
    /// Exits with 0 if everything passed, with 2 if playback is right but macOS withheld the
    /// loopback recording, and with 1 for any other failure.
    Selftest,
    /// Check the config, signature, consent, logs, and every remote.
    #[command(alias = "doctor")]
    Diag,
    /// Measure each remote's UDP connection, or the DSP cost with --offline.
    Bench {
        /// Measure only processing time and heap use, without any remote.
        #[arg(long, conflicts_with = "duration")]
        offline: bool,
        /// Denoiser mode to benchmark with --offline (defaults to config.json).
        #[arg(long, value_enum, requires = "offline")]
        denoiser: Option<DenoiserArg>,
        /// Seconds to watch the running router.
        #[arg(long, value_name = "SECS", default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=3600))]
        duration: u64,
    },
    /// Process a WAV file offline through the DSP chain, or render an A/B suite.
    Process {
        /// Input 48 kHz mono or stereo WAV file.
        input: PathBuf,
        /// Output mono float32 WAV file (optional when --ab-dir is set).
        #[arg(required_unless_present = "ab_dir")]
        output: Option<PathBuf>,
        /// Denoiser mode (defaults to config.json).
        #[arg(long, value_enum)]
        denoiser: Option<DenoiserArg>,
        /// DFN3 attenuation limit in dB (0..=60) or "unlimited".
        #[arg(long, value_name = "DB|unlimited", value_parser = process::parse_attenuation_limit)]
        attenuation_limit_db: Option<process::AttenuationLimit>,
        /// Wet/dry mix in 0..=1.
        #[arg(long, value_name = "0..1")]
        mix: Option<f64>,
        /// Output gain in dB (-12..=18).
        #[arg(long, value_name = "DB", allow_hyphen_values = true)]
        gain_db: Option<f64>,
        /// High-pass filter cutoff in Hz (0 or 20..=300).
        #[arg(long, value_name = "HZ")]
        hpf_hz: Option<f64>,
        /// Limiter ceiling in dBFS (-6..=-0.1).
        #[arg(long, value_name = "DB", allow_hyphen_values = true)]
        ceiling_dbfs: Option<f64>,
        /// Render latency-compensated off.wav, rnnoise.wav, dfn3.wav, and report.json here.
        #[arg(long, value_name = "DIR")]
        ab_dir: Option<PathBuf>,
        /// Print machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Play a recording over a link with known delays, and measure what an app would hear.
    Replay {
        /// Input 48 kHz mono or stereo WAV file.
        input: PathBuf,
        /// Output mono float32 WAV file.
        output: PathBuf,
        /// CSV file with a row for each 10 ms packet: its delay in ms, or "lost".
        #[arg(long, value_name = "CSV")]
        link: PathBuf,
        /// Print the measurements as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Configure the live denoiser in config.json.
    Denoiser {
        /// Denoiser mode.
        #[arg(value_enum)]
        mode: DenoiserArg,
        /// DFN3 attenuation limit in dB (0..=60) or "unlimited".
        #[arg(long, value_name = "DB|unlimited", value_parser = process::parse_attenuation_limit)]
        attenuation_limit_db: Option<process::AttenuationLimit>,
        /// Wet/dry mix in 0..=1.
        #[arg(long, value_name = "0..1")]
        mix: Option<f64>,
        /// What to send while DFN3 is late.
        #[arg(long, value_enum, value_name = "POLICY")]
        overload_policy: Option<OverloadArg>,
    },
    /// Build, inspect, install, or uninstall the OmniMic.driver CoreAudio HAL plug-in.
    Driver {
        #[command(subcommand)]
        action: DriverAction,
    },
    /// Stop v2 and return to the backed-up v1. Needs no network.
    RollbackV1,
}
#[derive(Subcommand)]
enum DriverAction {
    /// Compile and sign OmniMic.driver for a target producer UID.
    Build {
        /// Output directory for OmniMic.driver.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Target producer UID embedded in Info.plist (defaults to current UID).
        #[arg(long, value_name = "UID")]
        producer_uid: Option<u32>,
        /// Sign ad hoc if no Developer ID Application certificate is available.
        #[arg(long)]
        allow_adhoc: bool,
    },
    /// Show OmniMic.driver installation and live HAL status.
    Status {
        /// Output JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Query a remote alias, or "all" configured remotes.
        #[arg(long, value_name = "ALIAS|all")]
        remote: Option<String>,
    },
    /// Install OmniMic.driver locally or on remote Macs.
    Install {
        /// Prebuilt OmniMic.driver bundle to install instead of building from source.
        #[arg(long, value_name = "PATH")]
        bundle: Option<PathBuf>,
        /// Install on a remote alias, or "all" configured remotes.
        #[arg(long, value_name = "ALIAS|all")]
        remote: Option<String>,
        /// Reinstall even when the installed bundle SHA-256 and live HAL already match.
        #[arg(long)]
        force: bool,
        /// Sign ad hoc if no Developer ID Application certificate is available.
        #[arg(long)]
        allow_adhoc: bool,
    },
    /// Transactional root-only bundle installation (invoked via sudo).
    #[command(hide = true)]
    ApplyRoot {
        /// Staged OmniMic.driver bundle to install.
        #[arg(long, value_name = "PATH")]
        bundle: PathBuf,
        /// Expected OmniMicProducerUID in the staged bundle's Info.plist.
        #[arg(long, value_name = "UID")]
        expected_uid: u32,
        /// Permit ad-hoc signed driver bundles when explicitly authorized.
        #[arg(long)]
        allow_adhoc: bool,
    },
    /// Transactional root-only bundle uninstallation (invoked via sudo).
    #[command(hide = true)]
    UninstallRoot,
    /// Uninstall OmniMic.driver locally or on remote Macs.
    Uninstall {
        /// Uninstall on a remote alias, or "all" configured remotes.
        #[arg(long, value_name = "ALIAS|all")]
        remote: Option<String>,
    },
}
#[derive(clap::Args)]
struct Signing {
    /// Without a Developer ID, sign ad hoc. macOS then forgets microphone access at every
    /// build.
    #[arg(long)]
    allow_adhoc: bool,
}
#[derive(clap::Args)]
struct SinkArgs {
    #[command(flatten)]
    mode: SinkMode,
    /// Output/input device name, or "auto" (OmniMic if live, else BlackHole 2ch).
    #[arg(long, value_name = "NAME", default_value = sink::AUTO_DEVICE)]
    device: String,
}
#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct SinkMode {
    /// Serve one router over stdin and stdout.
    #[arg(long)]
    udp: bool,
    /// Report whether this output device is usable.
    #[arg(long, value_name = "NAME")]
    check_device: Option<String>,
    /// Record the loopback device for this long and report its level.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=60))]
    probe_input: Option<u64>,
}
#[derive(Subcommand)]
enum ConfigAction {
    Migrate,
}
fn hal() -> io::Result<HalBackend> {
    HalBackend::new().map_err(io::Error::other)
}
fn status(socket: &Path, pretty: bool, watch: bool) -> io::Result<()> {
    let mut out = io::stdout();
    let redraw = watch && pretty && out.is_terminal();
    let mut show = |reply: &serde_json::Value| {
        if let Some(error) = reply.get("error") {
            return Err(io::Error::other(error.to_string()));
        }
        if redraw {
            // Clear the screen and return to its top-left corner.
            write!(out, "\x1b[2J\x1b[H")?;
        }
        if pretty {
            writeln!(out, "{}", control::pretty(reply))
        } else {
            writeln!(out, "{reply}")
        }
    };
    if watch {
        control::watch(socket, show)
    } else {
        show(&control::request(socket, "status")?)
    }
}
fn run(dir: PathBuf, test_tone: Option<u32>) -> io::Result<()> {
    let path = dir.join("config.json");
    let mut config = Config::load(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot load {}: {e}", path.display())))?;
    let log = router::file_log(dir.join("omnimic.log"), std::mem::take(&mut config.logging));
    let options = router::Options::new(dir, config, test_tone, log.clone());
    // Runs on the capture thread, so an unanswered prompt does not hold up the router,
    // and wakes promptly on SIGTERM so Router::drop fences the local shm writer without
    // blocking up to 30s on an unanswered TCC prompt.
    let backend = || {
        if authorization_status() == MicAuthorization::NotDetermined {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(request_access(REQUEST_TIMEOUT));
            });
            let deadline = std::time::Instant::now() + REQUEST_TIMEOUT;
            while !router::shutdown_signaled() && std::time::Instant::now() < deadline {
                if rx.recv_timeout(Duration::from_millis(50)).is_ok() {
                    break;
                }
            }
            if router::shutdown_signaled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "shutdown signaled while waiting for microphone access",
                ));
            }
        }
        hal()
    };
    router::install_signal_handlers();
    let router = Router::start(options, backend, log.clone())?;
    let outcome = router.wait_for_shutdown();
    drop(router);
    match outcome {
        Ok(()) => {
            log("router stopped cleanly on shutdown signal");
            Ok(())
        }
        Err(error) => {
            log(&error.to_string());
            Err(error)
        }
    }
}
fn serve(dir: &Path, args: SinkArgs) -> io::Result<()> {
    if args.mode.udp {
        // Most sinks have no config. The router then supplies what they need.
        let config = Config::load_optional(&dir.join("config.json"))?;
        let ips = config.map(|c| c.network.overlay_ips).unwrap_or_default();
        let options = sink::Options {
            lock_path: dir.join("sink.lock"),
            device: args.device,
            discover: std::sync::Arc::new(net::discover),
            overlay: net::overlay_v4(ips.values()),
        };
        return sink::serve(hal()?, io::stdin(), io::stdout(), options);
    }
    let report = if let Some(name) = args.mode.check_device {
        sink::check_device(&hal()?, &name)
    } else {
        let secs = args.mode.probe_input.unwrap_or(1);
        request_access(REQUEST_TIMEOUT);
        let backend = hal()?;
        eprintln!("microphone access: {:?}", backend.mic_authorization());
        sink::probe_input(backend, &args.device, Duration::from_secs(secs))
    };
    writeln!(io::stdout(), "{report}")?;
    if report["ok"] != true {
        std::process::exit(1);
    }
    Ok(())
}
/// Measure, print, and tell whether the result is acceptable.
fn bench(
    layout: &Layout,
    offline: bool,
    denoiser: Option<DenoiserArg>,
    duration: u64,
) -> io::Result<bool> {
    let mut out = io::stdout();
    if offline {
        let mut config = Config::load_optional(&layout.config())?.unwrap_or_default();
        if let Some(d) = denoiser {
            config.dsp.denoiser = d.into();
        }
        let denoiser_cfg = DenoiserConfig::from(&config.dsp);
        let result = bench::offline_with_denoiser((&config.dsp).into(), denoiser_cfg, 20_000)?;
        if cfg!(debug_assertions) {
            writeln!(out, "debug build: times are not representative")?;
        }
        writeln!(
            out,
            "denoiser {}  ns/frame {}  (a frame is 10 ms)  offline_worker_wait_us_max {}  missed_deadlines {}  faulted {}",
            config.dsp.denoiser,
            result.ns_per_frame,
            result.worker_wait_us_max,
            result.missed_deadlines,
            result.faulted
        )?;
        match result.heap_calls {
            Some(calls) => writeln!(out, "heap calls {calls}")?,
            None => writeln!(out, "heap calls were not counted")?,
        }
        let playback = sink::cost::measure();
        let calls = playback.heap_calls;
        writeln!(
            out,
            "playback with {} ms waiting: slowest callback {:.0} us, heap calls {}",
            omnimic::proto::jitter::CEILING_FRAMES * 10,
            playback.worst_us,
            calls.map_or("not counted".into(), |n| n.to_string()),
        )?;
        return Ok(calls == Some(0)
            && result.heap_calls == Some(0)
            && result.missed_deadlines == 0
            && !result.faulted);
    }
    let remotes = bench::live(&layout.socket(), Duration::from_secs(duration))?;
    for (name, quality) in &remotes {
        writeln!(out, "{name}\n{}", quality.report())?;
    }
    Ok(!remotes.is_empty() && remotes.values().all(bench::Quality::answered))
}

fn set_denoiser(
    layout: &Layout,
    mode: DenoiserArg,
    attenuation_limit_db: Option<process::AttenuationLimit>,
    mix: Option<f64>,
    overload_policy: Option<OverloadArg>,
) -> io::Result<()> {
    let _lock = install::acquire_operation_lock(layout, |msg| eprintln!("{msg}"))?;
    let path = layout.config();
    let mut config = Config::load_optional(&path)?.unwrap_or_default();
    config.dsp.denoiser = mode.into();
    if let Some(atten) = attenuation_limit_db {
        config.dsp.attenuation_limit_db = atten.0;
    }
    if let Some(m) = mix {
        config.dsp.mix = m;
    }
    if let Some(policy) = overload_policy {
        config.dsp.overload_policy = policy.into();
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    config.save(&path)?;
    drop(_lock);
    let atten = config
        .dsp
        .attenuation_limit_db
        .map_or_else(|| "unlimited".to_string(), |v| format!("{v:.1} dB"));
    let updated = format!(
        "updated {} (denoiser={}, attenuation_limit_db={atten}, mix={:.2}, overload_policy={})",
        path.display(),
        config.dsp.denoiser,
        config.dsp.mix,
        config.dsp.overload_policy.as_str()
    );
    let restart = "restart with `omnimic stop && omnimic start`";
    match control::request(&layout.socket(), "status") {
        Ok(v) if v.get("error").is_none() => {
            println!("{updated}; router is running — {restart} to apply");
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            println!("{updated}");
        }
        Ok(v) => println!(
            "{updated}; router status indeterminate ({}) — {restart} if running to apply",
            v["error"]
        ),
        Err(e) => println!(
            "{updated}; could not confirm router status ({e}) — {restart} if running to apply"
        ),
    }
    Ok(())
}
/// The commands that change or examine the installation.
fn operate(command: Cmd, layout: &Layout) -> io::Result<ExitCode> {
    let say = |line: &str| println!("{line}");
    let ops = Ops {
        runner: &System,
        layout,
        timing: Timing::default(),
        say: &say,
    };
    let running = || std::env::current_exe()?.canonicalize();
    let config = || {
        let path = layout.config();
        Config::load(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot load {}: {e}", path.display())))
    };
    let done = |ok| {
        if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    };
    match command {
        Cmd::Deploy(Signing { allow_adhoc }) => {
            let config = config()?;
            let binary = ops::release_binary(&ops, &running()?)?;
            deploy::deploy(&ops, &config, &binary, allow_adhoc)?;
        }
        Cmd::Install(Signing { allow_adhoc }) => {
            let binary = ops::release_binary(&ops, &running()?)?;
            install::install(&ops, &binary, allow_adhoc)?;
        }
        Cmd::Uninstall => install::uninstall(&ops)?,
        Cmd::Start => install::start(&ops)?,
        Cmd::Stop => install::stop(&ops)?,
        Cmd::RollbackV1 => install::rollback_v1(&ops)?,
        Cmd::Selftest => {
            let config = config()?;
            let log: omnimic::transport::Log = Arc::new(|line| eprintln!("{line}"));
            let wiring = Wiring::real(&config, Arc::clone(&log));
            let outcome = selftest::selftest(&ops, config, wiring, log)?;
            return Ok(ExitCode::from(outcome as u8));
        }
        Cmd::Diag => {
            let checks = diag::diagnose(&ops, &running()?, authorization_status());
            return Ok(done(diag::report(&ops, &checks)));
        }
        Cmd::Bench {
            offline,
            denoiser,
            duration,
        } => {
            return bench(layout, offline, denoiser, duration).map(done);
        }
        Cmd::Driver { action } => {
            let is_tty = io::stdin().is_terminal();
            match action {
                DriverAction::Build {
                    out,
                    producer_uid,
                    allow_adhoc,
                } => {
                    let bundle = driver::build(
                        &ops,
                        &running()?,
                        out.as_deref(),
                        producer_uid,
                        allow_adhoc,
                    )?;
                    println!("{}", bundle.display());
                }
                DriverAction::Status { json, remote } => {
                    let cfg = Config::load_optional(&layout.config())?;
                    let report = driver::status(&ops, cfg.as_ref(), remote.as_deref())?;
                    if json {
                        println!("{report}");
                    } else {
                        println!("{}", driver::format_status(&report, remote.is_some()));
                    }
                }
                DriverAction::Install {
                    bundle,
                    remote,
                    force,
                    allow_adhoc,
                } => {
                    let cfg = Config::load_optional(&layout.config())?;
                    driver::install(
                        &ops,
                        cfg.as_ref(),
                        &running()?,
                        driver::InstallOpts {
                            bundle,
                            remote,
                            force,
                            allow_adhoc,
                            is_tty,
                        },
                    )?;
                }
                DriverAction::ApplyRoot {
                    bundle,
                    expected_uid,
                    allow_adhoc,
                } => {
                    driver::apply_root(
                        &ops,
                        &bundle,
                        expected_uid,
                        allow_adhoc,
                        &driver::ApplyPaths::system(),
                        &driver::probe_live_hal,
                    )?;
                }
                DriverAction::UninstallRoot => {
                    driver::uninstall_root(
                        &ops,
                        &driver::ApplyPaths::system(),
                        &driver::probe_live_hal,
                    )?;
                }
                DriverAction::Uninstall { remote } => {
                    let cfg = Config::load_optional(&layout.config())?;
                    driver::uninstall(&ops, cfg.as_ref(), &running()?, remote.as_deref(), is_tty)?;
                }
            }
        }
        _ => unreachable!("handled by the caller"),
    }
    Ok(ExitCode::SUCCESS)
}
fn main() -> ExitCode {
    match execute(Cli::parse().command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("omnimic: {error}");
            ExitCode::FAILURE
        }
    }
}
fn execute(command: Cmd) -> io::Result<ExitCode> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?;
    let layout = Layout {
        home: home.into(),
        // SAFETY: always succeeds and takes no arguments.
        uid: unsafe { libc::getuid() },
    };
    let dir = layout.dir();
    let request = match command {
        Cmd::Status { pretty, watch } => {
            status(&layout.socket(), pretty, watch)?;
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Run { test_tone } => {
            run(dir, test_tone)?;
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Sink(args) => {
            serve(&dir, args)?;
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Devices => {
            let devices = devices::list(&hal()?).map_err(io::Error::other)?;
            writeln!(io::stdout(), "{devices:#}")?;
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Mute => "mute".into(),
        Cmd::Unmute => "unmute".into(),
        Cmd::ToggleMute => "toggle-mute".into(),
        Cmd::Follow => "follow".into(),
        Cmd::Pin { target } => format!("pin {target}"),
        Cmd::Logs => {
            io::copy(&mut File::open(dir.join("omnimic.log"))?, &mut io::stdout())?;
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Config {
            action: ConfigAction::Migrate,
        } => {
            config::migrate(&layout.config())?;
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Process {
            input,
            output,
            denoiser,
            attenuation_limit_db,
            mix,
            gain_db,
            hpf_hz,
            ceiling_dbfs,
            ab_dir,
            json,
        } => {
            let base = Config::load_optional(&layout.config())?
                .map(|c| c.dsp)
                .unwrap_or_default();
            let overrides = process::Overrides {
                denoiser: denoiser.map(Into::into),
                attenuation_limit_db: attenuation_limit_db.map(|a| a.0),
                mix,
                gain_db,
                hpf_hz,
                limiter_ceiling_dbfs: ceiling_dbfs,
            };
            let dsp = overrides.apply(base)?;
            let rendered = process::run_cli(&input, output.as_ref(), ab_dir.as_ref(), &dsp, json)?;
            println!("{rendered}");
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Replay {
            input,
            output,
            link,
            json,
        } => {
            println!("{}", replay::run_cli(&input, &link, &output, json)?);
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Denoiser {
            mode,
            attenuation_limit_db,
            mix,
            overload_policy,
        } => {
            set_denoiser(&layout, mode, attenuation_limit_db, mix, overload_policy)?;
            return Ok(ExitCode::SUCCESS);
        }
        operation @ (Cmd::Deploy(_)
        | Cmd::Install(_)
        | Cmd::Uninstall
        | Cmd::Start
        | Cmd::Stop
        | Cmd::Selftest
        | Cmd::Diag
        | Cmd::Bench { .. }
        | Cmd::Driver { .. }
        | Cmd::RollbackV1) => return operate(operation, &layout),
    };
    let reply = control::request(&layout.socket(), &request)?;
    println!("{reply}");
    Ok(if reply.get("error").is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepts(args: &str) -> bool {
        Cli::try_parse_from(args.split(' ')).is_ok()
    }
    #[test]
    fn arguments() {
        for args in [
            "omnimic run",
            "omnimic run --test-tone 440",
            "omnimic status --pretty --watch",
            "omnimic pin vana",
            "omnimic lock 2",
            "omnimic follow",
            "omnimic unlock",
            "omnimic devices",
            // The router runs exactly this over SSH.
            "omnimic sink --udp",
            "omnimic sink --udp --device auto",
            "omnimic sink --udp --device BlackHole",
            "omnimic sink --check-device auto",
            "omnimic sink --check-device BlackHole",
            "omnimic sink --probe-input 3",
            "omnimic driver build --out /tmp/out --producer-uid 501 --allow-adhoc",
            "omnimic driver status --json --remote all",
            "omnimic driver install --remote ska --force --allow-adhoc",
            "omnimic driver apply-root --bundle /tmp/OmniMic.driver --expected-uid 501",
            "omnimic driver uninstall-root",
            "omnimic driver uninstall --remote all",
            "omnimic deploy --allow-adhoc",
            "omnimic install --allow-adhoc",
            "omnimic rollback-v1",
            "omnimic selftest",
            "omnimic diag",
            "omnimic doctor",
            "omnimic bench",
            "omnimic bench --offline",
            "omnimic bench --offline --denoiser off",
            "omnimic bench --offline --denoiser rnnoise",
            "omnimic bench --offline --denoiser dfn3",
            "omnimic bench --duration 5",
            "omnimic process in.wav out.wav",
            "omnimic process in.wav out.wav --denoiser dfn3 --attenuation-limit-db unlimited --mix 0.8 --gain-db -3 --hpf-hz 80 --ceiling-dbfs -1.5 --json",
            "omnimic process in.wav --ab-dir /tmp/ab",
            "omnimic replay in.wav --link delays.csv out.wav",
            "omnimic replay in.wav --link delays.csv out.wav --json",
            "omnimic denoiser off",
            "omnimic denoiser rnnoise --mix 0.7",
            "omnimic denoiser dfn3 --attenuation-limit-db 12 --mix 1.0",
            "omnimic denoiser dfn3 --attenuation-limit-db unlimited",
            "omnimic denoiser dfn3 --overload-policy delayed-dry",
            "omnimic denoiser dfn3 --overload-policy delayed_dry",
            "omnimic denoiser dfn3 --overload-policy silence",
        ] {
            assert!(accepts(args), "{args}");
        }
        for args in [
            "omnimic run --test-tone 0",
            "omnimic pin",
            "omnimic follow vana",
            "omnimic sink",
            "omnimic sink --udp --probe-input 3",
            "omnimic sink --probe-input 0",
            "omnimic bench --offline --duration 5",
            "omnimic bench --denoiser rnnoise",
            "omnimic bench --duration 0",
            "omnimic process in.wav",
            "omnimic replay in.wav out.wav",
            "omnimic replay in.wav --link delays.csv",
            "omnimic denoiser invalid",
            "omnimic denoiser dfn3 --overload-policy drop",
            "omnimic denoiser dfn3 --attenuation-limit-db 99",
        ] {
            assert!(!accepts(args), "{args}");
        }
    }
}
