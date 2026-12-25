//! `omnimic diag`: check every link of the chain, and say what to do about a broken one.
use crate::{
    audio::{backend::MicAuthorization, tcc::Requirement},
    config::{Config, LocalMode},
    control, driver,
    ops::{Call, Ops, remote_path, utf8},
    sink::{AUTO_DEVICE, DeviceHealth, authorization_name},
};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Warn,
    Fail,
}
#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub verdict: Verdict,
    pub detail: String,
    /// What to do about it.
    pub next: Option<String>,
}
impl Check {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            verdict: Verdict::Ok,
            detail: detail.into(),
            next: None,
        }
    }
    fn bad(
        verdict: Verdict,
        name: impl Into<String>,
        detail: impl Into<String>,
        next: impl Into<String>,
    ) -> Self {
        Self {
            verdict,
            next: Some(next.into()),
            ..Self::ok(name, detail)
        }
    }
    fn fail(name: impl Into<String>, detail: impl Into<String>, next: impl Into<String>) -> Self {
        Self::bad(Verdict::Fail, name, detail, next)
    }
    fn warn(name: impl Into<String>, detail: impl Into<String>, next: impl Into<String>) -> Self {
        Self::bad(Verdict::Warn, name, detail, next)
    }
}
impl std::fmt::Display for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mark = match self.verdict {
            Verdict::Ok => "ok  ",
            Verdict::Warn => "WARN",
            Verdict::Fail => "FAIL",
        };
        write!(f, "{mark} {}: {}", self.name, self.detail)?;
        if let Some(next) = &self.next {
            write!(f, "\n     next: {next}")?;
        }
        Ok(())
    }
}

fn plist_check(ops: &Ops<'_>, binary: &Path) -> io::Result<Check> {
    let name = "embedded Info.plist";
    // Read-only: prints the __TEXT,__info_plist section.
    let reply = ops
        .runner
        .run(&Call::new("/bin/launchctl", ["plist", utf8(binary)?]))?;
    let has = |key: &str| reply.stdout.contains(&format!("\"{key}\" = "));
    Ok(
        if reply.ok() && has("NSMicrophoneUsageDescription") && has("CFBundleIdentifier") {
            Check::ok(name, "present with a microphone usage description")
        } else {
            Check::fail(
                name,
                "missing, so macOS kills the router when it asks for the microphone",
                "rebuild with cargo build --release and run omnimic install",
            )
        },
    )
}
fn signature_check(ops: &Ops<'_>, binary: &Path) -> io::Result<Check> {
    let name = "code signature";
    let next = "add a Developer ID Application certificate and run omnimic install again";
    Ok(match ops.requirement(binary)? {
        Requirement::Stable(requirement) => Check::ok(name, requirement),
        Requirement::CdhashOnly => Check::fail(
            name,
            "ad hoc: the requirement is only a cdhash, so every build loses microphone access",
            next,
        ),
        Requirement::Unsigned => Check::fail(name, "the binary is not signed", next),
    })
}
/// The router's own consent if it runs. Asking from here only tells about this terminal.
fn microphone_check(status: Option<&Value>, own: MicAuthorization) -> Check {
    let name = "microphone access";
    let settings = "turn on omnimic in System Settings > Privacy & Security > Microphone, \
                    then run omnimic stop && omnimic start";
    let own = authorization_name(own);
    let Some(capture) = status.map(|s| &s["capture"]) else {
        return Check::warn(
            name,
            format!("unknown: the router is not running. For this terminal it is {own}"),
            "run omnimic start, then omnimic diag",
        );
    };
    match capture["microphone_access"].as_str() {
        Some("authorized") if capture["running"] == true => Check::ok(
            name,
            format!("authorized, capturing {}", capture["input_device"]),
        ),
        Some("authorized") => Check::fail(
            name,
            format!("authorized, but not capturing: {}", capture["last_error"]),
            "connect the microphone, or fix input_device using the names in omnimic devices",
        ),
        Some(access) => Check::fail(name, format!("{access} for the router"), settings),
        None => Check::warn(
            name,
            format!(
                "the router has not opened it yet (state {})",
                capture["state"]
            ),
            "answer the microphone prompt if there is one, then run omnimic diag again",
        ),
    }
}
/// The serial logger points `latest.log` at the file that it is writing.
fn serial_log_check(path: &Path) -> Check {
    let name = "serial log";
    let logger = "check the logger: launchctl print gui/$(id -u)/com.omnihid.serial-log";
    let describe = |e: io::Error| Check::fail(name, format!("{}: {e}", path.display()), logger);
    let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified());
    let inspect = || -> io::Result<Check> {
        if !fs::symlink_metadata(path)?.is_symlink() {
            return Ok(Check::fail(
                name,
                format!(
                    "{} is a plain file, not the logger's symlink",
                    path.display()
                ),
                "set log_path to the latest.log that tools/serial_log.py maintains",
            ));
        }
        let target = fs::canonicalize(path)?;
        let written = modified(&target)?;
        let mut newer: Option<(PathBuf, SystemTime)> = None;
        for entry in fs::read_dir(target.parent().unwrap_or(Path::new("/")))? {
            let other = entry?.path();
            if other.extension() != target.extension()
                || other == target
                || fs::symlink_metadata(&other)?.is_symlink()
            {
                continue;
            }
            let at = modified(&other)?;
            if at > newer.as_ref().map_or(written, |(_, best)| *best) {
                newer = Some((other, at));
            }
        }
        if let Some((other, _)) = newer {
            let detail = format!(
                "stale: it names {}, but {} is newer",
                target.display(),
                other.display()
            );
            return Ok(Check::fail(name, detail, logger));
        }
        let age = written.elapsed().unwrap_or_default();
        let detail = format!("{}, last written {} s ago", target.display(), age.as_secs());
        Ok(if age > Duration::from_secs(3600) {
            Check::warn(
                name,
                detail,
                format!("press a key on OmniHID. If nothing arrives, {logger}"),
            )
        } else {
            Check::ok(name, detail)
        })
    };
    inspect().unwrap_or_else(describe)
}
fn remote_checks(ops: &Ops<'_>, config: &Config, alias: &str, version: &str) -> Vec<Check> {
    let bin = remote_path(&config.remote_bin);
    let limit = Duration::from_secs(20);
    let ask = |args: &str| {
        let call = Call::ssh(alias, format!("exec {bin} {args}"), limit);
        ops.runner.run(&call)
    };
    let deploy = "run omnimic deploy";
    let name = format!("{alias} binary");
    let parity = match ask("--version") {
        Ok(r) if r.ok() && r.stdout.trim() == version => Check::ok(name, version),
        Ok(r) if r.ok() => {
            let detail = format!("{} there, but {version} here", r.stdout.trim());
            Check::fail(name, detail, deploy)
        }
        // 255 is ssh's own failure, and 126 and 127 are the shell's.
        Ok(r) if r.code == Some(255) => {
            let next = format!("make `ssh -oBatchMode=yes {alias} true` work");
            return vec![Check::fail(name, r.explain(), next)];
        }
        Ok(r) => return vec![Check::fail(name, r.explain(), deploy)],
        Err(e) => {
            let next = format!("check that {alias} is awake and reachable");
            return vec![Check::fail(name, e.to_string(), next)];
        }
    };
    let name = format!("{alias} virtual mic");
    let install = format!(
        "install OmniMic.driver (`omnimic driver install --remote {alias}`) or BlackHole 2ch on {alias}, or restart its coreaudiod"
    );
    let device = match ask(&format!(
        "sink --check-device {}",
        crate::ops::quote(AUTO_DEVICE)
    )) {
        Err(e) => Check::fail(name, e.to_string(), install),
        Ok(r) if !r.ok() => Check::fail(name, r.explain(), install),
        Ok(r) => match serde_json::from_str::<Value>(r.stdout.trim()) {
            Err(e) => Check::fail(name, format!("unclear report: {e}"), deploy),
            Ok(report) => match DeviceHealth::of(&report) {
                DeviceHealth::Ready => {
                    let backend = report["backend"].as_str().unwrap_or("unknown");
                    let dev_name = report["name"].as_str().unwrap_or("device");
                    Check::ok(name, format!("usable ({backend}: {dev_name})"))
                }
                DeviceHealth::WrongRate(error) => Check::warn(
                    name,
                    error,
                    "the sink corrects the rate when it opens the device. Set 48000 Hz in Audio \
                     MIDI Setup if this stays",
                ),
                DeviceHealth::Unusable(error) => Check::fail(name, error, install),
            },
        },
    };
    vec![parity, device]
}
fn dsp_budget_check(config: &Config, status: Option<&Value>) -> Check {
    let name = "denoiser & DSP budget";
    let Some(s) = status else {
        return Check::warn(
            name,
            format!(
                "router not running (configured denoiser={})",
                config.dsp.denoiser.as_str()
            ),
            "run omnimic start, then omnimic diag",
        );
    };
    let denoiser = s.get("denoiser").and_then(Value::as_str);
    let p50 = s.get("dsp_us_p50").and_then(Value::as_u64);
    let p95 = s.get("dsp_us_p95").and_then(Value::as_u64);
    let max = s.get("dsp_us_max").and_then(Value::as_u64);
    let overloads = s.get("dsp_overloads").and_then(Value::as_u64);
    let missed = s.get("denoiser_missed_deadlines").and_then(Value::as_u64);
    let fault = s.get("denoiser_fault").and_then(Value::as_bool);

    // Evaluate any present failure indicators FIRST so partial telemetry carrying a real
    // fault or budget overrun returns Fail rather than Warn.
    if fault == Some(true) || p95.is_some_and(|v| v >= 8_500) {
        let fmt_opt = |v: Option<u64>| v.map_or_else(|| "?".to_string(), |n| n.to_string());
        let detail = format!(
            "denoiser {}  p50 {} us  p95 {} us  max {} us  overloads {}  missed {}  fault {}",
            denoiser.unwrap_or("?"),
            fmt_opt(p50),
            fmt_opt(p95),
            fmt_opt(max),
            fmt_opt(overloads),
            fmt_opt(missed),
            fault.map_or("?", |b| if b { "true" } else { "false" }),
        );
        return Check::fail(
            name,
            detail,
            "switch to a lighter denoiser (e.g. `omnimic denoiser rnnoise` or `off`) and check CPU load",
        );
    }

    let (
        Some(denoiser),
        Some(p50),
        Some(p95),
        Some(max),
        Some(overloads),
        Some(missed),
        Some(fault),
    ) = (denoiser, p50, p95, max, overloads, missed, fault)
    else {
        return Check::warn(
            name,
            format!(
                "router status missing denoiser telemetry (configured denoiser={})",
                config.dsp.denoiser.as_str()
            ),
            "restart the router (`omnimic stop && omnimic start`) or upgrade it so it reports denoiser telemetry",
        );
    };
    let detail = format!(
        "denoiser {denoiser}  p50 {p50} us  p95 {p95} us  max {max} us  overloads {overloads}  missed {missed}  fault {fault}"
    );
    if p95 > 5_000 || overloads > 0 {
        Check::warn(
            name,
            detail,
            "monitor DSP headroom or switch to a lighter denoiser (`omnimic denoiser rnnoise`)",
        )
    } else {
        Check::ok(name, detail)
    }
}
fn studio_virtual_mic_check(config: &Config, status: Option<&Value>) -> Check {
    let name = "studio virtual mic";
    if config.privacy.local_mode == LocalMode::Off {
        return Check::ok(name, "disabled (local_mode=off)");
    }
    let mode = serde_json::to_value(config.privacy.local_mode)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "follow".into());
    match driver::probe_live_hal() {
        Ok(h) if h.healthy() => {
            let active = status
                .and_then(|s| s["local_active"].as_bool())
                .map_or("unknown", |b| if b { "true" } else { "false" });
            Check::ok(
                name,
                format!(
                    "OmniMic_UID live (48 kHz, 1 in / 0 out, clients {}, mode {mode}, active {active})",
                    h.driver_clients
                ),
            )
        }
        Ok(h) if h.live && h.poisoned => Check::fail(
            name,
            "OmniMic.driver is poisoned",
            "run omnimic driver install --force",
        ),
        Ok(_) => Check::warn(
            name,
            format!("OmniMic.driver not installed or not live (local_mode={mode})"),
            "run omnimic driver install",
        ),
        Err(e) => Check::warn(
            name,
            format!("could not probe local HAL: {e}"),
            "check CoreAudio and run omnimic driver status",
        ),
    }
}
fn path_check(config: &Config, name: &str, status: Option<&Value>) -> Check {
    let title = format!("{name} UDP");
    let Some(status) = status else {
        return Check::warn(
            title,
            "not measured: only the running router can probe",
            "run omnimic start, then omnimic diag",
        );
    };
    let remote = &status["remotes"][name];
    if remote["connected"] != true {
        let detail = format!("not connected: {}", remote["last_error"]);
        return Check::fail(title, detail, "see omnimic logs");
    }
    let rtt = |key: &str| remote[key].as_f64();
    let text = |rtt: Option<f64>| rtt.map_or("no reply".into(), |ms| format!("{ms:.1} ms"));
    let (lan, overlay) = (rtt("lan_rtt_ms"), rtt("overlay_rtt_ms"));
    let configured = config.network.overlay_ips.contains_key(name);
    let detail = format!(
        "LAN {}, overlay {}, using {}",
        text(lan),
        if configured {
            text(overlay)
        } else {
            "not configured".into()
        },
        remote["path_kind"].as_str().unwrap_or("nothing"),
    );
    if lan.is_none() && overlay.is_none() {
        let next =
            format!("allow omnimic in the firewall of {name}, and local network access here");
        Check::fail(title, detail, next)
    } else if lan.is_none() {
        Check::warn(
            title,
            detail,
            format!("expected away from home. Else check the LAN of {name}"),
        )
    } else if configured && overlay.is_none() {
        Check::warn(
            title,
            detail,
            "there is no fallback path. Check the overlay on both Macs",
        )
    } else {
        Check::ok(title, detail)
    }
}
/// What the last hour's dropouts of one receiver point to. `recent` comes from `status`, and
/// so does the latency of a remote.
fn dropout_check(name: &str, recent: &Value, latency_ms: Option<f64>) -> Option<Check> {
    let title = format!("{name} dropouts");
    let n = |key: &str| recent[key].as_u64().unwrap_or(0);
    // Absent if the router is of an older build, which the version check reports.
    let intervals = recent["intervals"].as_u64()?;
    let latency = latency_ms.map_or(String::new(), |ms| {
        format!(
            ". {} ms were played faster to catch up. The latency in the sink is {ms:.0} ms now",
            n("caught_up_ms")
        )
    });
    if intervals == 0 {
        return Some(Check::ok(title, format!("none in the last hour{latency}")));
    }
    let detail = format!(
        "in {intervals} intervals of 10 s during the last hour, the last one {} s ago, {} ms \
         concealed, {} ms discarded. They point to: sender {}, link {}, sink {}, unclear \
         {}{latency}",
        n("last_s_ago"),
        n("concealed_ms"),
        n("discarded_ms"),
        n("sender"),
        n("link"),
        n("sink"),
        n("unclear"),
    );
    let advice = [
        (
            "sender",
            "on this Mac: compare the load in the dropouts lines of omnimic logs, and try \
             omnimic denoiser rnnoise if the denoiser missed deadlines",
        ),
        (
            "link",
            "the network: run omnimic bench, then compare Wi-Fi with a cable",
        ),
        (
            "sink",
            "the remote Mac: look for what keeps it busy while audio drops out",
        ),
        (
            "unclear",
            "the dropouts lines of omnimic logs, which have every counter",
        ),
    ];
    // The most frequent first.
    let mut advice: Vec<_> = advice.into_iter().filter(|(key, _)| n(key) > 0).collect();
    advice.sort_by_key(|(key, _)| std::cmp::Reverse(n(key)));
    let next: Vec<_> = advice
        .iter()
        .map(|(key, what)| format!("({key}) check {what}"))
        .collect();
    Some(Check::warn(title, detail, next.join("; ")))
}
/// Run every check. `running` is this executable and `own` is its microphone access.
pub fn diagnose(ops: &Ops<'_>, running: &Path, own: MicAuthorization) -> Vec<Check> {
    let mut checks = Vec::new();
    let path = ops.layout.config();
    let config = match Config::load(&path) {
        Ok(config) => {
            checks.push(Check::ok("config", path.display().to_string()));
            Some(config)
        }
        Err(e) => {
            let detail = format!("{}: {e}", path.display());
            checks.push(Check::fail(
                "config",
                detail,
                "fix the file, or omnimic install writes one",
            ));
            None
        }
    };
    let installed = ops.layout.binary();
    let binary = if installed.exists() {
        checks.push(Check::ok(
            "installed binary",
            installed.display().to_string(),
        ));
        installed
    } else {
        let detail = format!("none, so the checks below are about {}", running.display());
        checks.push(Check::warn(
            "installed binary",
            detail,
            "run omnimic install",
        ));
        running.into()
    };
    let failed = |name: &str, e: io::Error| Check::fail(name, e.to_string(), "run omnimic install");
    checks.push(plist_check(ops, &binary).unwrap_or_else(|e| failed("embedded Info.plist", e)));
    checks.push(signature_check(ops, &binary).unwrap_or_else(|e| failed("code signature", e)));

    let status =
        control::request(&ops.layout.socket(), "status").and_then(|s| match s.get("error") {
            Some(e) => Err(io::Error::other(e.to_string())),
            None => Ok(s),
        });
    checks.push(match &status {
        // Only v2 reports a generation.
        Ok(s) if s.get("route_gen").is_some() => Check::ok("control socket", "the router answers"),
        Ok(_) => Check::fail("control socket", "v1 is running", "run omnimic install"),
        Err(e) => Check::fail(
            "control socket",
            format!("{}: {e}", ops.layout.socket().display()),
            "run omnimic start. If it is started, see omnimic logs and launchd-panic.log",
        ),
    });
    let status = status.ok().filter(|s| s.get("route_gen").is_some());
    checks.push(microphone_check(status.as_ref(), own));
    let Some(config) = config else {
        return checks;
    };
    checks.push(dsp_budget_check(&config, status.as_ref()));
    checks.push(studio_virtual_mic_check(&config, status.as_ref()));
    checks.extend(
        status
            .as_ref()
            .and_then(|s| dropout_check("studio virtual mic", &s["local_recent_dropouts"], None)),
    );
    checks.push(serial_log_check(Path::new(&config.log_path)));
    if let Some(error) = status.as_ref().and_then(|s| s["slot_log_error"].as_str()) {
        checks.push(Check::fail(
            "slot tracking",
            error,
            "fix the serial log above",
        ));
    }
    let version = match ops.version(&binary) {
        Ok(version) => version,
        Err(e) => {
            checks.push(failed("version", e));
            return checks;
        }
    };
    let remotes = config
        .slots
        .values()
        .filter_map(|s| Some((&s.name, s.ssh.as_ref()?)));
    let remotes: Vec<_> = remotes.collect();
    thread::scope(|scope| {
        let (config, version, status) = (&config, &version, status.as_ref());
        let started: Vec<_> = remotes
            .iter()
            .map(|(name, alias)| {
                scope.spawn(move || {
                    let mut checks = remote_checks(ops, config, alias, version);
                    checks.push(path_check(config, name, status));
                    checks.extend(status.and_then(|s| {
                        let remote = &s["remotes"][name.as_str()];
                        let latency = remote["latency_ms"].as_f64();
                        let latency = latency.filter(|_| remote["connected"] == true);
                        dropout_check(name, &remote["recent_dropouts"], latency)
                    }));
                    checks
                })
            })
            .collect();
        for thread in started {
            checks.extend(thread.join().expect("diag thread panicked"));
        }
    });
    checks
}
/// Print the checks. Returns whether none failed.
pub fn report(ops: &Ops<'_>, checks: &[Check]) -> bool {
    for check in checks {
        ops.say(check.to_string());
    }
    let count = |v| checks.iter().filter(|c| c.verdict == v).count();
    let (failed, warned) = (count(Verdict::Fail), count(Verdict::Warn));
    ops.say(format!("{failed} failed, {warned} warnings"));
    failed == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dropouts_are_reported_by_origin_with_advice() {
        assert!(dropout_check("ska", &Value::Null, None).is_none());
        let quiet = json!({"intervals": 0, "last_s_ago": null});
        assert_eq!(
            dropout_check("ska", &quiet, None).unwrap().verdict,
            Verdict::Ok
        );
        let caught_up = json!({"intervals": 0, "last_s_ago": null, "caught_up_ms": 1500});
        let check = dropout_check("ska", &caught_up, Some(31.2)).unwrap();
        assert_eq!(check.verdict, Verdict::Ok);
        for part in ["1500 ms were played faster", "is 31 ms now"] {
            assert!(check.detail.contains(part), "{check}");
        }
        let recent = json!({"intervals": 5, "concealed_ms": 700, "discarded_ms": 90, "last_s_ago": 42,
            "sender": 1, "link": 4, "sink": 0, "unclear": 0});
        let check = dropout_check("ska", &recent, None).unwrap();
        assert!(
            check.detail.contains("700 ms concealed, 90 ms discarded"),
            "{check}"
        );
        assert_eq!(check.verdict, Verdict::Warn);
        assert!(check.detail.contains("sender 1, link 4"), "{check}");
        let next = check.next.unwrap();
        assert!(
            next.starts_with("(link)") && next.contains("(sender)"),
            "{next}"
        );
        assert!(!next.contains("(sink)"), "{next}");
    }
    #[test]
    fn dsp_budget_check_verdicts() {
        let cfg = Config::default();
        assert_eq!(dsp_budget_check(&cfg, None).verdict, Verdict::Warn);

        let ok = json!({
            "denoiser": "dfn3",
            "dsp_us_p50": 1200,
            "dsp_us_p95": 5000,
            "dsp_us_max": 6000,
            "dsp_overloads": 0,
            "denoiser_missed_deadlines": 0,
            "denoiser_fault": false,
        });
        assert_eq!(dsp_budget_check(&cfg, Some(&ok)).verdict, Verdict::Ok);

        let warn_p95 = json!({
            "denoiser": "dfn3",
            "dsp_us_p50": 3000,
            "dsp_us_p95": 5001,
            "dsp_us_max": 7000,
            "dsp_overloads": 0,
            "denoiser_missed_deadlines": 0,
            "denoiser_fault": false,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&warn_p95)).verdict,
            Verdict::Warn
        );

        let warn_overload = json!({
            "denoiser": "dfn3",
            "dsp_us_p50": 1000,
            "dsp_us_p95": 2000,
            "dsp_us_max": 8200,
            "dsp_overloads": 1,
            "denoiser_missed_deadlines": 0,
            "denoiser_fault": false,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&warn_overload)).verdict,
            Verdict::Warn
        );

        let fail_p95 = json!({
            "denoiser": "dfn3",
            "dsp_us_p50": 4000,
            "dsp_us_p95": 8500,
            "dsp_us_max": 9000,
            "dsp_overloads": 0,
            "denoiser_missed_deadlines": 0,
            "denoiser_fault": false,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&fail_p95)).verdict,
            Verdict::Fail
        );

        let fail_fault = json!({
            "denoiser": "dfn3",
            "dsp_us_p50": 500,
            "dsp_us_p95": 1000,
            "dsp_us_max": 1200,
            "dsp_overloads": 0,
            "denoiser_missed_deadlines": 1,
            "denoiser_fault": true,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&fail_fault)).verdict,
            Verdict::Fail
        );

        let legacy_status = json!({
            "route_gen": 1,
            "muted": false,
            "capturing": true,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&legacy_status)).verdict,
            Verdict::Warn
        );

        let malformed_status = json!({
            "denoiser": "dfn3",
            "dsp_us_p50": 100,
            "dsp_us_p95": "not-a-number",
            "dsp_us_max": 200,
            "dsp_overloads": 0,
            "denoiser_missed_deadlines": 0,
            "denoiser_fault": false,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&malformed_status)).verdict,
            Verdict::Warn
        );

        let partial_fault = json!({
            "denoiser_fault": true,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&partial_fault)).verdict,
            Verdict::Fail
        );

        let partial_overrun = json!({
            "dsp_us_p95": 9000,
        });
        assert_eq!(
            dsp_budget_check(&cfg, Some(&partial_overrun)).verdict,
            Verdict::Fail
        );
    }
}
