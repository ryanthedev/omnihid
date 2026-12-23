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
use clap::{Parser, Subcommand};
use omnimic::{
    alloc_count::Counting,
    audio::{
        backend::{AudioBackend, MicAuthorization},
        hal::HalBackend,
        tcc::{REQUEST_TIMEOUT, authorization_status, request_access},
    },
    bench,
    config::{self, Config},
    control, deploy, devices, diag, driver, install, net,
    ops::{self, Layout, Ops, System, Timing},
    router::{self, Router},
    selftest::{self, Wiring},
    sink,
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
        /// Print again every second until interrupted.
        #[arg(long)]
        watch: bool,
    },
    Mute,
    Unmute,
    ToggleMute,
    Lock {
        target: String,
    },
    Unlock,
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
        /// Seconds to watch the running router.
        #[arg(long, value_name = "SECS", default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=3600))]
        duration: u64,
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
    loop {
        let reply = control::request(socket, "status")?;
        if redraw {
            // Clear the screen and return to its top-left corner.
            write!(out, "\x1b[2J\x1b[H")?;
        }
        if let Some(error) = reply.get("error") {
            return Err(io::Error::other(error.to_string()));
        }
        if pretty {
            writeln!(out, "{}", control::pretty(&reply))?;
        } else {
            writeln!(out, "{reply}")?;
        }
        if !watch {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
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
fn bench(layout: &Layout, offline: bool, duration: u64) -> io::Result<bool> {
    let mut out = io::stdout();
    if offline {
        let config = Config::load_optional(&layout.config())?.unwrap_or_default();
        let result = bench::offline((&config.dsp).into(), 20_000);
        if cfg!(debug_assertions) {
            writeln!(out, "debug build: times are not representative")?;
        }
        writeln!(out, "ns/frame {}  (a frame is 10 ms)", result.ns_per_frame)?;
        match result.heap_calls {
            Some(calls) => writeln!(out, "heap calls {calls}")?,
            None => writeln!(out, "heap calls were not counted")?,
        }
        return Ok(result.heap_calls == Some(0));
    }
    let remotes = bench::live(&layout.socket(), Duration::from_secs(duration))?;
    for (name, quality) in &remotes {
        writeln!(out, "{name}\n{}", quality.report())?;
    }
    Ok(!remotes.is_empty() && remotes.values().all(bench::Quality::answered))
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
        Cmd::Bench { offline, duration } => {
            return bench(layout, offline, duration).map(done);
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
        Cmd::Unlock => "unlock".into(),
        Cmd::Lock { target } => format!("lock {target}"),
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
            "omnimic bench --duration 5",
        ] {
            assert!(accepts(args), "{args}");
        }
        for args in [
            "omnimic run --test-tone 0",
            "omnimic sink",
            "omnimic sink --udp --probe-input 3",
            "omnimic sink --probe-input 0",
            "omnimic bench --offline --duration 5",
            "omnimic bench --duration 0",
        ] {
            assert!(!accepts(args), "{args}");
        }
    }
}
