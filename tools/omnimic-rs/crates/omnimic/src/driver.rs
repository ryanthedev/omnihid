//! `omnimic driver`: build, sign, inspect, install, and uninstall `OmniMic.driver`.
use crate::{
    audio::{
        backend::{AudioBackend, Direction},
        hal::HalBackend,
    },
    config::Config,
    ops::{Call, Identity, Input, Ops, quote, remote_path, utf8, workspace_root},
    sink::{RingDriverBridge, find_omnimic_driver},
};
use omnimic_ring::{DRIVER_BUNDLE_ID, RATE};
use serde_json::{Value, json};
use std::{
    fs::{self, Permissions},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const HAL_DIR: &str = "/Library/Audio/Plug-Ins/HAL";
pub const INSTALLED_BUNDLE: &str = "/Library/Audio/Plug-Ins/HAL/OmniMic.driver";
pub const BACKUP_DIR: &str = "/Library/Application Support/OmniMic/backup";
pub const STAGE_DIR: &str = "/Library/Application Support/OmniMic/stage";
pub const DRIVER_TEAM_ID: &str = "L766335HP7";
pub const DRIVER_TARGET: &str = "aarch64-apple-darwin";
pub const COREAUDIOD_SERVICE: &str = "system/com.apple.audio.coreaudiod";
pub const DRIVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);
const VERIFY_POLL: Duration = Duration::from_millis(150);

/// Render `Info.plist` from `Info.plist.template`, substituting version and producer UID.
pub fn render_info_plist(template: &str, version: &str, producer_uid: u32) -> io::Result<String> {
    if version.is_empty() || version.contains('<') || version.contains('>') || version.contains('&')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bundle version {version:?}"),
        ));
    }
    let rendered = template
        .replace("__VERSION__", version)
        .replace("__PRODUCER_UID__", &producer_uid.to_string());
    if rendered.contains("__VERSION__") || rendered.contains("__PRODUCER_UID__") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsubstituted placeholder remained in Info.plist",
        ));
    }
    Ok(rendered)
}

/// Pure-Rust SHA-256 (FIPS 180-4) so `omnimic` needs no extra Cargo dependency.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, bytes) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

/// Deterministic SHA-256 fingerprint of an `OmniMic.driver` bundle (binary + Info.plist).
pub fn bundle_sha256(bundle: &Path) -> io::Result<String> {
    let bin = fs::read(bundle.join("Contents/MacOS/OmniMic"))?;
    let plist = fs::read(bundle.join("Contents/Info.plist"))?;
    let mut combined = Vec::with_capacity(bin.len() + plist.len() + 16);
    combined.extend_from_slice(&(bin.len() as u64).to_le_bytes());
    combined.extend_from_slice(&bin);
    combined.extend_from_slice(&(plist.len() as u64).to_le_bytes());
    combined.extend_from_slice(&plist);
    Ok(sha256_hex(&combined))
}

fn find_workspace(running: &Path) -> io::Result<PathBuf> {
    if let Some(root) = workspace_root(running)
        && root
            .join("crates/omnimic-driver/Info.plist.template")
            .exists()
    {
        return Ok(root);
    }
    if let Ok(cwd) = std::env::current_dir() {
        for dir in cwd.ancestors() {
            if dir
                .join("crates/omnimic-driver/Info.plist.template")
                .exists()
            {
                return Ok(dir.to_path_buf());
            }
            let nested = dir.join("tools/omnimic-rs");
            if nested
                .join("crates/omnimic-driver/Info.plist.template")
                .exists()
            {
                return Ok(nested);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cannot locate omnimic-rs workspace containing crates/omnimic-driver/Info.plist.template",
    ))
}

/// Build and sign `OmniMic.driver` into `out_dir/OmniMic.driver`.
pub fn build(
    ops: &Ops<'_>,
    running: &Path,
    out_dir: Option<&Path>,
    producer_uid: Option<u32>,
    allow_adhoc: bool,
) -> io::Result<PathBuf> {
    let root = find_workspace(running)?;
    let uid = producer_uid.unwrap_or(ops.layout.uid);
    let manifest = root.join("Cargo.toml");
    let target_dir = root.join("target");
    ops.say(format!(
        "building omnimic-driver ({DRIVER_TARGET}, producer_uid={uid}) in {}",
        root.display()
    ));
    let args = [
        "build",
        "--release",
        "--locked",
        "--target",
        DRIVER_TARGET,
        "--package",
        "omnimic-driver",
        "--manifest-path",
        utf8(&manifest)?,
        "--target-dir",
        utf8(&target_dir)?,
    ];
    ops.check(&Call {
        timeout: Duration::from_secs(900),
        ..Call::new("cargo", args)
    })?;

    let dylib = target_dir
        .join(DRIVER_TARGET)
        .join("release/libomnimic_driver.dylib");
    let template_path = root.join("crates/omnimic-driver/Info.plist.template");
    let default_out = target_dir.join(DRIVER_TARGET).join("release");
    let out = out_dir.unwrap_or(&default_out);
    assemble_and_sign(ops, &dylib, &template_path, out, uid, allow_adhoc)
}

/// Assemble `OmniMic.driver` from a compiled dylib + `Info.plist.template`, strip xattrs,
/// sign with Developer ID `L766335HP7` (or ad-hoc if allowed), and verify.
pub fn assemble_and_sign(
    ops: &Ops<'_>,
    dylib: &Path,
    template_path: &Path,
    out_dir: &Path,
    producer_uid: u32,
    allow_adhoc: bool,
) -> io::Result<PathBuf> {
    let template = fs::read_to_string(template_path)?;
    let plist_xml = render_info_plist(&template, DRIVER_VERSION, producer_uid)?;

    let bundle = out_dir.join("OmniMic.driver");
    let contents = bundle.join("Contents");
    let macos = contents.join("MacOS");
    if bundle.exists() {
        fs::remove_dir_all(&bundle)?;
    }
    fs::create_dir_all(&macos)?;
    fs::set_permissions(&bundle, Permissions::from_mode(0o755))?;
    fs::set_permissions(&contents, Permissions::from_mode(0o755))?;
    fs::set_permissions(&macos, Permissions::from_mode(0o755))?;

    let plist_path = contents.join("Info.plist");
    fs::write(&plist_path, plist_xml)?;
    fs::set_permissions(&plist_path, Permissions::from_mode(0o644))?;

    let exec_path = macos.join("OmniMic");
    fs::copy(dylib, &exec_path)?;
    fs::set_permissions(&exec_path, Permissions::from_mode(0o755))?;

    ops.check(&Call::new("/usr/bin/xattr", ["-cr", utf8(&bundle)?]))?;

    let identity = ops.identity_for(allow_adhoc, Some(DRIVER_TEAM_ID))?;
    let bundle_str = utf8(&bundle)?;
    let sign_args: Vec<&str> = match &identity {
        Some(Identity { hash, name }) => {
            ops.say(format!("signing OmniMic.driver as {name}"));
            vec![
                "--force",
                "--timestamp",
                "--options",
                "runtime",
                "-i",
                DRIVER_BUNDLE_ID,
                "-s",
                hash,
                bundle_str,
            ]
        }
        None => {
            ops.say("WARNING: --allow-adhoc: signing OmniMic.driver ad hoc without Developer ID.");
            vec![
                "--force",
                "--timestamp=none",
                "-i",
                DRIVER_BUNDLE_ID,
                "-s",
                "-",
                bundle_str,
            ]
        }
    };
    let reply = ops.runner.run(&Call {
        timeout: Duration::from_secs(60),
        ..Call::new("/usr/bin/codesign", sign_args)
    })?;
    if !reply.ok() {
        return Err(io::Error::other(format!(
            "codesign failed for OmniMic.driver: {}",
            reply.explain()
        )));
    }

    ops.check(&Call::new(
        "/usr/bin/codesign",
        ["--verify", "--deep", "--strict", bundle_str],
    ))?;
    ops.check(&Call::new("/usr/bin/plutil", ["-lint", utf8(&plist_path)?]))?;

    Ok(bundle)
}

#[derive(Debug, Clone)]
pub struct HalProbeResult {
    pub live: bool,
    pub input_channels: u32,
    pub output_channels: u32,
    pub sample_rate: f64,
    pub driver_clients: u32,
    pub attached: bool,
    pub session_id: u64,
    pub poisoned: bool,
}
impl HalProbeResult {
    pub fn healthy(&self) -> bool {
        self.live
            && !self.poisoned
            && self.input_channels == 1
            && self.output_channels == 0
            && (self.sample_rate - f64::from(RATE)).abs() < 0.5
    }
}

/// Probe the live CoreAudio HAL for `OmniMic_UID`.
pub fn probe_live_hal() -> Result<HalProbeResult, String> {
    let hal = HalBackend::new().map_err(|e| e.to_string())?;
    let Some(dev) = find_omnimic_driver(&hal) else {
        return Ok(HalProbeResult {
            live: false,
            input_channels: 0,
            output_channels: 0,
            sample_rate: 0.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        });
    };
    hal.check_format(dev.id, Direction::Input)
        .map_err(|e| e.to_string())?;
    let status = hal.driver_status(dev.id).map_err(|e| e.to_string())?;
    Ok(HalProbeResult {
        live: true,
        input_channels: dev.input_channels,
        output_channels: dev.output_channels,
        sample_rate: dev.sample_rate,
        driver_clients: status.client_count,
        attached: status.attached,
        session_id: status.session_id,
        poisoned: status.poisoned,
    })
}

/// Read installed bundle metadata and live HAL status on this machine.
pub fn local_status(
    ops: &Ops<'_>,
    bundle_path: &Path,
    hal: Result<HalProbeResult, String>,
) -> Value {
    let installed = bundle_path.exists();
    let sha256 = if installed {
        bundle_sha256(bundle_path).ok()
    } else {
        None
    };
    let (version, producer_uid) = if installed {
        read_plist_fields(ops, &bundle_path.join("Contents/Info.plist"))
    } else {
        (None, None)
    };
    let (
        hal_live,
        hal_healthy,
        in_ch,
        out_ch,
        rate,
        clients,
        attached,
        session_id,
        poisoned,
        hal_err,
    ) = match hal {
        Ok(h) => (
            h.live,
            h.healthy(),
            h.input_channels,
            h.output_channels,
            h.sample_rate,
            h.driver_clients,
            h.attached,
            h.session_id,
            h.poisoned,
            None,
        ),
        Err(e) => (false, false, 0, 0, 0.0, 0, false, 0, false, Some(e)),
    };
    json!({
        "installed": installed,
        "bundle_path": bundle_path.display().to_string(),
        "sha256": sha256,
        "version": version,
        "producer_uid": producer_uid,
        "hal_live": hal_live,
        "hal_healthy": hal_healthy,
        "input_channels": in_ch,
        "output_channels": out_ch,
        "sample_rate": rate,
        "driver_clients": clients,
        "attached": attached,
        "session_id": session_id,
        "poisoned": poisoned,
        "hal_error": hal_err,
    })
}

fn read_plist_fields(ops: &Ops<'_>, plist: &Path) -> (Option<String>, Option<u64>) {
    let Ok(path_str) = utf8(plist) else {
        return (None, None);
    };
    let Ok(reply) = ops.runner.run(&Call::new(
        "/usr/bin/plutil",
        ["-convert", "json", "-o", "-", path_str],
    )) else {
        return (None, None);
    };
    if !reply.ok() {
        return (None, None);
    }
    let Ok(val) = serde_json::from_str::<Value>(&reply.stdout) else {
        return (None, None);
    };
    let version = val["CFBundleShortVersionString"].as_str().map(String::from);
    let uid = val["OmniMicProducerUID"].as_u64();
    (version, uid)
}

fn resolve_remote_aliases(config: &Config, target: &str) -> io::Result<Vec<String>> {
    if target == "all" {
        let mut aliases: Vec<String> = config
            .slots
            .values()
            .filter_map(|s| s.ssh.clone())
            .collect();
        aliases.sort();
        aliases.dedup();
        if aliases.is_empty() {
            return Err(io::Error::other(
                "no remote slots configured in config.json",
            ));
        }
        return Ok(aliases);
    }
    if let Some(slot) = config
        .slots
        .values()
        .find(|s| s.name == target || s.ssh.as_deref() == Some(target))
    {
        if let Some(ssh) = &slot.ssh {
            return Ok(vec![ssh.clone()]);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("slot {target:?} is local, not a remote SSH host"),
        ));
    }
    Ok(vec![target.to_owned()])
}

/// `omnimic driver status [--json] [--remote <alias|all>]`
pub fn status(ops: &Ops<'_>, config: Option<&Config>, remote: Option<&str>) -> io::Result<Value> {
    let Some(remote) = remote else {
        return Ok(local_status(
            ops,
            Path::new(INSTALLED_BUNDLE),
            probe_live_hal(),
        ));
    };
    let config = config.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "config.json is required for --remote",
        )
    })?;
    let aliases = resolve_remote_aliases(config, remote)?;
    let bin = remote_path(&config.remote_bin);
    let mut map = serde_json::Map::new();
    for alias in aliases {
        let call = Call::ssh(
            &alias,
            format!("exec {bin} driver status --json"),
            Duration::from_secs(20),
        );
        let entry = match ops.runner.run(&call) {
            Ok(r) if r.ok() => serde_json::from_str::<Value>(r.stdout.trim()).unwrap_or_else(
                |e| json!({"ok": false, "error": format!("invalid json from {alias}: {e}")}),
            ),
            Ok(r) => json!({"ok": false, "error": r.explain()}),
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        };
        map.insert(alias, entry);
    }
    Ok(Value::Object(map))
}

pub fn format_status(value: &Value, is_remote: bool) -> String {
    if is_remote {
        let mut lines = Vec::new();
        for (alias, entry) in value.as_object().into_iter().flatten() {
            lines.push(format!("{alias}: {}", format_one_status(entry)));
        }
        return lines.join("\n");
    }
    format_one_status(value)
}

fn format_one_status(v: &Value) -> String {
    if let Some(err) = v["error"].as_str() {
        return format!("error: {err}");
    }
    format!(
        "installed={} hal_live={} version={} producer_uid={} clients={} attached={} poisoned={} sha256={}",
        v["installed"],
        v["hal_live"],
        v["version"].as_str().unwrap_or("-"),
        v["producer_uid"]
            .as_u64()
            .map_or_else(|| "-".into(), |u| u.to_string()),
        v["driver_clients"],
        v["attached"],
        v["poisoned"],
        v["sha256"]
            .as_str()
            .map(|s| &s[..s.len().min(12)])
            .unwrap_or("-"),
    )
}

/// Whether `installed_status` already matches `candidate_sha256` with a healthy live HAL device.
pub fn is_idempotent_match(installed_status: &Value, candidate_sha256: &str) -> bool {
    installed_status["installed"] == true
        && installed_status["hal_healthy"] == true
        && installed_status["poisoned"] != true
        && installed_status["sha256"].as_str() == Some(candidate_sha256)
}

pub struct InstallOpts {
    pub bundle: Option<PathBuf>,
    pub remote: Option<String>,
    pub force: bool,
    pub allow_adhoc: bool,
    pub is_tty: bool,
}

fn run_interactive(program: &str, args: &[String]) -> io::Result<()> {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{program} exited with status {:?}",
            status.code()
        )))
    }
}

/// Probe `sudo -n true` locally; run via `sudo -n` if permitted, interactive `sudo` if TTY,
/// or fail immediately with the exact runnable command if headless.
pub fn run_local_sudo(ops: &Ops<'_>, sudo_args: &[String], is_tty: bool) -> io::Result<()> {
    let exact = format!(
        "sudo {}",
        sudo_args
            .iter()
            .map(|a| quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let probe = ops
        .runner
        .run(&Call::new("/usr/bin/sudo", ["-n", "true"]))?;
    if probe.ok() {
        let mut args = vec!["-n".to_owned()];
        args.extend(sudo_args.iter().cloned());
        ops.check(&Call {
            timeout: Duration::from_secs(60),
            ..Call::new("/usr/bin/sudo", args)
        })?;
        return Ok(());
    }
    if is_tty {
        return run_interactive("/usr/bin/sudo", sudo_args);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("sudo requires a password in non-interactive mode. Run interactively:\n  {exact}"),
    ))
}

/// Probe `sudo -n true` on `alias`; run via `ssh -oBatchMode=yes` if permitted, interactive
/// `ssh -t` if TTY, or fail immediately with the exact runnable command if headless.
pub fn run_remote_sudo(
    ops: &Ops<'_>,
    alias: &str,
    remote_cmd: &str,
    is_tty: bool,
) -> io::Result<()> {
    let exact = format!(
        "ssh -t {} {}",
        quote(alias),
        quote(&format!("sudo {remote_cmd}"))
    );
    let probe = ops.runner.run(&Call::ssh(
        alias,
        "sudo -n true".into(),
        Duration::from_secs(15),
    ))?;
    if probe.ok() {
        ops.check(&Call::ssh(
            alias,
            format!("sudo -n {remote_cmd}"),
            Duration::from_secs(60),
        ))?;
        return Ok(());
    }
    if is_tty {
        let args = vec![
            "-t".to_owned(),
            alias.to_owned(),
            format!("sudo {remote_cmd}"),
        ];
        return run_interactive("/usr/bin/ssh", &args);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "remote sudo on {alias} requires a password in non-interactive mode. Run interactively:\n  {exact}"
        ),
    ))
}

/// `omnimic driver install [--bundle <path>] [--remote <alias|all>] [--force] [--allow-adhoc]`
pub fn install(
    ops: &Ops<'_>,
    config: Option<&Config>,
    running: &Path,
    opts: InstallOpts,
) -> io::Result<()> {
    if let Some(remote) = opts.remote.as_deref() {
        let config = config.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "config.json is required for --remote",
            )
        })?;
        return install_remote(ops, config, running, remote, &opts);
    }
    install_local(
        ops,
        running,
        &opts,
        Path::new(INSTALLED_BUNDLE),
        probe_live_hal(),
    )
}

pub fn install_local(
    ops: &Ops<'_>,
    running: &Path,
    opts: &InstallOpts,
    installed_bundle: &Path,
    hal: Result<HalProbeResult, String>,
) -> io::Result<()> {
    let _tmp_dir;
    let bundle = match &opts.bundle {
        Some(path) => path.clone(),
        None => {
            _tmp_dir = tempfile::tempdir()?;
            build(
                ops,
                running,
                Some(_tmp_dir.path()),
                Some(ops.layout.uid),
                opts.allow_adhoc,
            )?
        }
    };
    let candidate_sha = bundle_sha256(&bundle)?;
    if !opts.force {
        let current = local_status(ops, installed_bundle, hal);
        if is_idempotent_match(&current, &candidate_sha) {
            ops.say(format!(
                "OmniMic.driver is already installed and live ({})",
                &candidate_sha[..12]
            ));
            return Ok(());
        }
    }
    let sudo_args = vec![
        utf8(running)?.to_owned(),
        "driver".to_owned(),
        "apply-root".to_owned(),
        "--bundle".to_owned(),
        utf8(&bundle)?.to_owned(),
    ];
    run_local_sudo(ops, &sudo_args, opts.is_tty)?;
    ops.say("OmniMic.driver installed and verified");
    Ok(())
}

fn install_remote(
    ops: &Ops<'_>,
    config: &Config,
    running: &Path,
    target: &str,
    opts: &InstallOpts,
) -> io::Result<()> {
    let aliases = resolve_remote_aliases(config, target)?;
    let bin = remote_path(&config.remote_bin);
    let mut failed = Vec::new();
    for alias in aliases {
        let result = (|| -> io::Result<()> {
            let uid_reply =
                ops.check(&Call::ssh(&alias, "id -u".into(), Duration::from_secs(15)))?;
            let remote_uid: u32 = uid_reply.stdout.trim().parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{alias}: invalid uid {:?}: {e}", uid_reply.stdout.trim()),
                )
            })?;

            let _tmp_dir;
            let bundle = match &opts.bundle {
                Some(path) => path.clone(),
                None => {
                    _tmp_dir = tempfile::tempdir()?;
                    build(
                        ops,
                        running,
                        Some(_tmp_dir.path()),
                        Some(remote_uid),
                        opts.allow_adhoc,
                    )?
                }
            };
            let candidate_sha = bundle_sha256(&bundle)?;
            if !opts.force {
                let st_call = Call::ssh(
                    &alias,
                    format!("exec {bin} driver status --json"),
                    Duration::from_secs(20),
                );
                if let Ok(reply) = ops.runner.run(&st_call)
                    && reply.ok()
                    && let Ok(val) = serde_json::from_str::<Value>(reply.stdout.trim())
                    && is_idempotent_match(&val, &candidate_sha)
                {
                    ops.say(format!(
                        "{alias}: OmniMic.driver already installed and live ({})",
                        &candidate_sha[..12]
                    ));
                    return Ok(());
                }
            }

            let tar_dir = tempfile::tempdir()?;
            let tar_path = tar_dir.path().join("driver.tar");
            let parent = bundle.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "bundle path has no parent")
            })?;
            let file_name = bundle.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "bundle path has no name")
            })?;
            ops.check(&Call::new(
                "/usr/bin/tar",
                [
                    "-C",
                    utf8(parent)?,
                    "-cf",
                    utf8(&tar_path)?,
                    file_name.to_string_lossy().as_ref(),
                ],
            ))?;

            let remote_stage = format!("/tmp/omnimic-driver-stage-{}", std::process::id());
            let upload_cmd = format!(
                "rm -rf {s} && mkdir -p {s} && tar -C {s} -xf -",
                s = quote(&remote_stage)
            );
            let mut upload = Call::ssh(&alias, upload_cmd, Duration::from_secs(60));
            upload.stdin = Input::File(tar_path);
            ops.check(&upload)?;

            let remote_bundle = format!("{remote_stage}/{}", file_name.to_string_lossy());
            let apply_cmd = format!("{bin} driver apply-root --bundle {}", quote(&remote_bundle));
            run_remote_sudo(ops, &alias, &apply_cmd, opts.is_tty)?;
            let _ = ops.runner.run(&Call::ssh(
                &alias,
                format!("rm -rf {}", quote(&remote_stage)),
                Duration::from_secs(15),
            ));
            ops.say(format!("{alias}: OmniMic.driver installed and verified"));
            Ok(())
        })();
        if let Err(e) = result {
            ops.say(format!("{alias}: FAILED: {e}"));
            failed.push(format!("{alias}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failed.join("; ")))
    }
}

/// Paths used by `apply_root`. Parameterized for deterministic unit testing.
pub struct ApplyPaths {
    pub hal_bundle: PathBuf,
    pub backup_dir: PathBuf,
    pub stage_dir: PathBuf,
    pub require_root: bool,
    pub verify_timeout: Duration,
    pub verify_poll: Duration,
}
impl ApplyPaths {
    pub fn system() -> Self {
        Self {
            hal_bundle: PathBuf::from(INSTALLED_BUNDLE),
            backup_dir: PathBuf::from(BACKUP_DIR),
            stage_dir: PathBuf::from(STAGE_DIR),
            require_root: true,
            verify_timeout: VERIFY_TIMEOUT,
            verify_poll: VERIFY_POLL,
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    fs::set_permissions(dst, Permissions::from_mode(0o755))?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
            let mode = if to.ends_with("Contents/MacOS/OmniMic") {
                0o755
            } else {
                0o644
            };
            fs::set_permissions(&to, Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

fn coreaudiod_pid(ops: &Ops<'_>) -> Option<u32> {
    let reply = ops
        .runner
        .run(&Call::new("/usr/bin/pgrep", ["-x", "coreaudiod"]))
        .ok()?;
    if !reply.ok() {
        return None;
    }
    let mut lines = reply.stdout.lines().filter(|l| !l.trim().is_empty());
    let first = lines.next()?.trim().parse::<u32>().ok()?;
    if lines.next().is_some() {
        return None;
    }
    Some(first)
}

/// Hidden transactional root installer: `omnimic driver apply-root --bundle <path>`.
pub fn apply_root(
    ops: &Ops<'_>,
    candidate: &Path,
    paths: &ApplyPaths,
    hal_probe: &dyn Fn() -> Result<HalProbeResult, String>,
) -> io::Result<()> {
    if paths.require_root {
        // SAFETY: always succeeds and takes no arguments.
        if unsafe { libc::geteuid() } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "omnimic driver apply-root must be run as root (via sudo)",
            ));
        }
    }
    if paths.backup_dir.starts_with(HAL_DIR) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup_dir must be outside /Library/Audio/Plug-Ins/HAL/",
        ));
    }
    let plist_rel = Path::new("Contents/Info.plist");
    let exec_rel = Path::new("Contents/MacOS/OmniMic");
    if !candidate.join(plist_rel).is_file() || !candidate.join(exec_rel).is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a valid OmniMic.driver bundle",
                candidate.display()
            ),
        ));
    }

    // 1. Stage outside HAL, set root:wheel + 0755/0644, clear xattrs, verify codesign + plist.
    let staged_root = paths.stage_dir.join(format!("pid-{}", std::process::id()));
    if staged_root.exists() {
        fs::remove_dir_all(&staged_root)?;
    }
    let staged_bundle = staged_root.join("OmniMic.driver");
    copy_dir_recursive(candidate, &staged_bundle)?;
    if paths.require_root {
        ops.check(&Call::new(
            "/usr/sbin/chown",
            ["-R", "root:wheel", utf8(&staged_bundle)?],
        ))?;
    }
    ops.check(&Call::new("/usr/bin/xattr", ["-cr", utf8(&staged_bundle)?]))?;
    ops.check(&Call::new(
        "/usr/bin/codesign",
        ["--verify", "--deep", "--strict", utf8(&staged_bundle)?],
    ))?;
    ops.check(&Call::new(
        "/usr/bin/plutil",
        ["-lint", utf8(&staged_bundle.join(plist_rel))?],
    ))?;

    // 2. Stage backup OUTSIDE /Library/Audio/Plug-Ins/HAL/.
    fs::create_dir_all(&paths.backup_dir)?;
    let backup_bundle = paths.backup_dir.join("OmniMic.driver");
    if backup_bundle.exists() {
        fs::remove_dir_all(&backup_bundle)?;
    }
    let had_previous = paths.hal_bundle.exists();
    if had_previous {
        fs::rename(&paths.hal_bundle, &backup_bundle)?;
    }

    // 3. Atomic swap into /Library/Audio/Plug-Ins/HAL/OmniMic.driver.
    if let Some(parent) = paths.hal_bundle.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(e) = fs::rename(&staged_bundle, &paths.hal_bundle) {
        if had_previous && backup_bundle.exists() {
            let _ = fs::rename(&backup_bundle, &paths.hal_bundle);
        }
        let _ = fs::remove_dir_all(&staged_root);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&staged_root);

    // 4. Kickstart coreaudiod and verify stable PID + live OmniMic_UID within 5s.
    let verify = (|| -> io::Result<()> {
        ops.check(&Call::new(
            "/bin/launchctl",
            ["kickstart", "-kp", COREAUDIOD_SERVICE],
        ))?;
        let deadline = Instant::now() + paths.verify_timeout;
        let mut stable_pid: Option<(u32, u32)> = None;
        let mut last_reason = String::from("coreaudiod did not stabilize");
        while Instant::now() < deadline {
            if let Some(pid) = coreaudiod_pid(ops) {
                match stable_pid {
                    Some((prev, count)) if prev == pid => stable_pid = Some((pid, count + 1)),
                    _ => stable_pid = Some((pid, 1)),
                }
            } else {
                stable_pid = None;
                last_reason = "coreaudiod not running".into();
            }
            if stable_pid.is_some_and(|(_, count)| count >= 2) {
                match hal_probe() {
                    Ok(h) if h.healthy() => return Ok(()),
                    Ok(h) => {
                        last_reason = format!(
                            "OmniMic_UID not healthy (live={}, rate={}, in={}, out={}, poisoned={})",
                            h.live, h.sample_rate, h.input_channels, h.output_channels, h.poisoned
                        );
                    }
                    Err(e) => last_reason = format!("HAL probe failed: {e}"),
                }
            }
            thread::sleep(paths.verify_poll);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "driver verification failed after {:?}: {last_reason}",
                paths.verify_timeout
            ),
        ))
    })();

    if let Err(err) = verify {
        ops.say(format!(
            "apply-root verification failed ({err}); rolling back"
        ));
        let _ = fs::remove_dir_all(&paths.hal_bundle);
        if had_previous && backup_bundle.exists() {
            let _ = fs::rename(&backup_bundle, &paths.hal_bundle);
        }
        let _ = ops.runner.run(&Call::new(
            "/bin/launchctl",
            ["kickstart", "-kp", COREAUDIOD_SERVICE],
        ));
        return Err(err);
    }
    Ok(())
}

/// `omnimic driver uninstall [--remote <alias|all>]`
pub fn uninstall(
    ops: &Ops<'_>,
    config: Option<&Config>,
    remote: Option<&str>,
    is_tty: bool,
) -> io::Result<()> {
    let cmd = format!(
        "rm -rf {} && /bin/launchctl kickstart -kp {}",
        quote(INSTALLED_BUNDLE),
        quote(COREAUDIOD_SERVICE),
    );
    if let Some(remote) = remote {
        let config = config.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "config.json is required for --remote",
            )
        })?;
        let aliases = resolve_remote_aliases(config, remote)?;
        let mut failed = Vec::new();
        for alias in aliases {
            let remote_cmd = format!("/bin/sh -c {}", quote(&cmd));
            if let Err(e) = run_remote_sudo(ops, &alias, &remote_cmd, is_tty) {
                ops.say(format!("{alias}: FAILED: {e}"));
                failed.push(format!("{alias}: {e}"));
            } else {
                ops.say(format!("{alias}: OmniMic.driver uninstalled"));
            }
        }
        return if failed.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failed.join("; ")))
        };
    }
    uninstall_local(ops, Path::new(INSTALLED_BUNDLE), is_tty)
}

pub fn uninstall_local(ops: &Ops<'_>, installed_bundle: &Path, is_tty: bool) -> io::Result<()> {
    if !installed_bundle.exists() {
        ops.say("OmniMic.driver is not installed");
        return Ok(());
    }
    let cmd = format!(
        "rm -rf {} && /bin/launchctl kickstart -kp {}",
        quote(utf8(installed_bundle)?),
        quote(COREAUDIOD_SERVICE),
    );
    let args = vec!["/bin/sh".to_owned(), "-c".to_owned(), cmd];
    run_local_sudo(ops, &args, is_tty)?;
    ops.say("OmniMic.driver uninstalled");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{Layout, Reply, Runner, Timing};
    use std::sync::Mutex;

    type MockHandler = Box<dyn Fn(&Call) -> io::Result<Reply> + Sync + Send>;
    struct MockRunner {
        calls: Mutex<Vec<Call>>,
        handler: MockHandler,
    }
    impl MockRunner {
        fn new(handler: impl Fn(&Call) -> io::Result<Reply> + Sync + Send + 'static) -> Self {
            Self {
                calls: Mutex::default(),
                handler: Box::new(handler),
            }
        }
    }
    impl Runner for MockRunner {
        fn run(&self, call: &Call) -> io::Result<Reply> {
            self.calls.lock().unwrap().push(call.clone());
            (self.handler)(call)
        }
    }

    fn ok_reply(stdout: &str) -> Reply {
        Reply {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }
    fn fail_reply(code: i32, stderr: &str) -> Reply {
        Reply {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    fn make_bundle(dir: &Path, version: &str, uid: u32, bin_bytes: &[u8]) -> PathBuf {
        let bundle = dir.join("OmniMic.driver");
        let macos = bundle.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let template = include_str!("../../omnimic-driver/Info.plist.template");
        let plist = render_info_plist(template, version, uid).unwrap();
        fs::write(bundle.join("Contents/Info.plist"), plist).unwrap();
        fs::write(macos.join("OmniMic"), bin_bytes).unwrap();
        bundle
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn plist_rendering_substitutes_version_and_uid() {
        let template = include_str!("../../omnimic-driver/Info.plist.template");
        let rendered = render_info_plist(template, "0.1.0", 502).unwrap();
        assert!(rendered.contains("<string>0.1.0</string>"));
        assert!(rendered.contains("<integer>502</integer>"));
        assert!(!rendered.contains("__VERSION__"));
        assert!(!rendered.contains("__PRODUCER_UID__"));
        assert!(render_info_plist(template, "bad<ver>", 501).is_err());
        assert!(render_info_plist(template, "", 501).is_err());
    }

    #[test]
    fn install_is_idempotent_when_sha_and_hal_match() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate_dir = tmp.path().join("cand");
        let hal_dir = tmp.path().join("hal");
        let candidate = make_bundle(&candidate_dir, "0.1.0", 501, b"driver-bytes");
        let installed = make_bundle(&hal_dir, "0.1.0", 501, b"driver-bytes");

        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/plutil" {
                return Ok(ok_reply(
                    r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#,
                ));
            }
            panic!("should not invoke sudo when idempotent: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let said = Mutex::new(Vec::<String>::new());
        let say = |s: &str| said.lock().unwrap().push(s.to_owned());
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let hal = Ok(HalProbeResult {
            live: true,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        });
        let opts = InstallOpts {
            bundle: Some(candidate),
            remote: None,
            force: false,
            allow_adhoc: false,
            is_tty: false,
        };
        install_local(&ops, Path::new("/bin/omnimic"), &opts, &installed, hal).unwrap();
        assert!(
            said.lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("already installed and live"))
        );
    }

    #[test]
    fn non_tty_sudo_fails_fast_with_exact_command() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/sudo" && call.args == ["-n", "true"] {
                return Ok(fail_reply(1, "sudo: a password is required"));
            }
            if call.program == "/usr/bin/ssh"
                && call.args.last().map(String::as_str) == Some("sudo -n true")
            {
                return Ok(fail_reply(1, "sudo: a password is required"));
            }
            panic!("unexpected call in non-tty sudo test: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };

        let local_err = run_local_sudo(
            &ops,
            &[
                "/usr/local/bin/omnimic".into(),
                "driver".into(),
                "apply-root".into(),
                "--bundle".into(),
                "/tmp/OmniMic.driver".into(),
            ],
            false,
        )
        .unwrap_err();
        assert_eq!(local_err.kind(), io::ErrorKind::PermissionDenied);
        let msg = local_err.to_string();
        assert!(
            msg.contains("sudo '/usr/local/bin/omnimic' 'driver' 'apply-root'"),
            "{msg}"
        );

        let remote_err = run_remote_sudo(
            &ops,
            "ska",
            "~/.local/bin/omnimic driver apply-root --bundle '/tmp/OmniMic.driver'",
            false,
        )
        .unwrap_err();
        assert_eq!(remote_err.kind(), io::ErrorKind::PermissionDenied);
        let rmsg = remote_err.to_string();
        assert!(rmsg.contains("ssh -t 'ska'"), "{rmsg}");
        assert!(rmsg.contains("apply-root"), "{rmsg}");
    }

    #[test]
    fn apply_root_swaps_and_rolls_back_on_verification_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let old_dir = tmp.path().join("hal");
        let installed = make_bundle(&old_dir, "0.1.0", 501, b"old-driver");
        let cand_dir = tmp.path().join("cand");
        let candidate = make_bundle(&cand_dir, "0.1.0", 501, b"new-driver");

        let runner = MockRunner::new(|call| match call.program.as_str() {
            "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" | "/bin/launchctl" => {
                Ok(ok_reply(""))
            }
            "/usr/bin/pgrep" => Ok(ok_reply("1234\n")),
            _ => panic!("unexpected call: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = ApplyPaths {
            hal_bundle: installed.clone(),
            backup_dir: tmp.path().join("backup"),
            stage_dir: tmp.path().join("stage"),
            require_root: false,
            verify_timeout: Duration::from_millis(80),
            verify_poll: Duration::from_millis(10),
        };

        // Fail HAL verification -> must auto-rollback to old-driver.
        let err =
            apply_root(&ops, &candidate, &paths, &|| Err("driver missing".into())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"old-driver"
        );

        // Succeed HAL verification -> must leave new-driver in place and backup outside HAL.
        apply_root(&ops, &candidate, &paths, &|| {
            Ok(HalProbeResult {
                live: true,
                input_channels: 1,
                output_channels: 0,
                sample_rate: 48_000.0,
                driver_clients: 0,
                attached: false,
                session_id: 0,
                poisoned: false,
            })
        })
        .unwrap();
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"new-driver"
        );
        assert_eq!(
            fs::read(
                paths
                    .backup_dir
                    .join("OmniMic.driver/Contents/MacOS/OmniMic")
            )
            .unwrap(),
            b"old-driver"
        );
    }
}
