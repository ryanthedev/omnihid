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
use omnimic::{config, control};
use std::{fs::File, io, path::PathBuf};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    Status,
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
    Run,
    Sink,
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
#[derive(Subcommand)]
enum ConfigAction {
    Migrate,
}
fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let dir =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?)
            .join(".config/omnimic");
    let command = match cli.command {
        Cmd::Status => "status".into(),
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
                "command not implemented in Wave 1",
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
