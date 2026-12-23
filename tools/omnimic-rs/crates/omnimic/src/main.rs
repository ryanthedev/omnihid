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
    audio::{
        backend::AudioBackend,
        hal::HalBackend,
        tcc::{REQUEST_TIMEOUT, request_access},
    },
    config::{self, Config},
    control, devices, net,
    router::{self, Router},
    sink,
};
use std::{
    fs::File,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Parser)]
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
    Deploy,
    Install,
    Uninstall,
    Start,
    Stop,
    Selftest,
    Diag,
    Doctor,
    Bench,
    RollbackV1,
}
#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct SinkArgs {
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
    // Runs on the capture thread, so an unanswered prompt does not hold up the router.
    let backend = || {
        request_access(REQUEST_TIMEOUT);
        hal()
    };
    let router = Router::start(options, backend, log.clone())?;
    let error = router.wait();
    log(&error.to_string());
    Err(error)
}
fn serve(dir: &Path, args: SinkArgs) -> io::Result<()> {
    if args.udp {
        // Most sinks have no config. The router then supplies what they need.
        let config = Config::load_optional(&dir.join("config.json"))?;
        let ips = config.map(|c| c.network.overlay_ips).unwrap_or_default();
        let options = sink::Options {
            lock_path: dir.join("sink.lock"),
            device: sink::DEVICE.into(),
            discover: std::sync::Arc::new(net::discover),
            overlay: net::overlay_v4(ips.values()),
        };
        return sink::serve(hal()?, io::stdin(), io::stdout(), options);
    }
    let report = if let Some(name) = args.check_device {
        sink::check_device(&hal()?, &name)
    } else {
        let secs = args.probe_input.unwrap_or(1);
        request_access(REQUEST_TIMEOUT);
        let backend = hal()?;
        eprintln!("microphone access: {:?}", backend.mic_authorization());
        sink::probe_input(backend, sink::DEVICE, Duration::from_secs(secs))
    };
    writeln!(io::stdout(), "{report}")?;
    if report["ok"] != true {
        std::process::exit(1);
    }
    Ok(())
}
fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let dir =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?)
            .join(".config/omnimic");
    let command = match cli.command {
        Cmd::Status { pretty, watch } => {
            return status(&dir.join("control.sock"), pretty, watch);
        }
        Cmd::Run { test_tone } => return run(dir, test_tone),
        Cmd::Sink(args) => return serve(&dir, args),
        Cmd::Devices => {
            let devices = devices::list(&hal()?).map_err(io::Error::other)?;
            return writeln!(io::stdout(), "{devices:#}");
        }
        Cmd::Mute => "mute".into(),
        Cmd::Unmute => "unmute".into(),
        Cmd::ToggleMute => "toggle-mute".into(),
        Cmd::Unlock => "unlock".into(),
        Cmd::Lock { target } => format!("lock {target}"),
        Cmd::Logs => {
            io::copy(&mut File::open(dir.join("omnimic.log"))?, &mut io::stdout())?;
            return Ok(());
        }
        Cmd::Config {
            action: ConfigAction::Migrate,
        } => return config::migrate(&dir.join("config.json")),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "command not implemented yet",
            ));
        }
    };
    let reply = control::request(&dir.join("control.sock"), &command)?;
    println!("{reply}");
    if reply.get("error").is_some() {
        std::process::exit(1)
    }
    Ok(())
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
            "omnimic sink --check-device BlackHole",
            "omnimic sink --probe-input 3",
        ] {
            assert!(accepts(args), "{args}");
        }
        for args in [
            "omnimic run --test-tone 0",
            "omnimic sink",
            "omnimic sink --udp --probe-input 3",
            "omnimic sink --probe-input 0",
        ] {
            assert!(!accepts(args), "{args}");
        }
    }
}
