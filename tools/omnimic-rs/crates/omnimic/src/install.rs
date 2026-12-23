//! The LaunchAgent on the Mac Studio: install, control, and return to v1.
use crate::{
    config::Config,
    control,
    ops::{Call, LABEL, Ops, utf8},
    router,
    state::{atomic_json, atomic_write},
};
use serde_json::Value;
use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// Exit status of `launchctl print` for a service that does not exist.
const NOT_FOUND: i32 = 113;
const V1_SCRIPT: &str = "omnimic.py";
const PLIST_BACKUP: &str = "com.omnihid.omnimic.plist";
/// The backed-up `~/.local/bin/omnimic`, itself a symlink with the same target.
const LINK_BACKUP: &str = "omnimic";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Nobody,
    V1,
    V2,
}
fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
/// The LaunchAgent. launchd expands no `~`, so its paths are absolute.
pub fn plist(binary: &Path, dir: &Path) -> io::Result<String> {
    let binary = escape(utf8(binary)?);
    let errors = dir.join("launchd-panic.log");
    let errors = escape(utf8(&errors)?);
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{binary}</string>
		<string>run</string>
	</array>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>KeepAlive</key>
	<true/>
	<key>RunAtLoad</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>2</integer>
	<key>StandardErrorPath</key>
	<string>{errors}</string>
</dict>
</plist>
"#
    ))
}
/// Replace a symlink, or create it, without a moment in which it is missing.
fn atomic_symlink(target: &Path, link: &Path) -> io::Result<()> {
    let parent = link
        .parent()
        .ok_or_else(|| io::Error::other("link has no parent"))?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".omnimic.")
        .tempdir_in(parent)?;
    let staged = staging.path().join("link");
    symlink(target, &staged)?;
    fs::rename(staged, link)
}

impl Ops<'_> {
    fn require_studio(&self) -> io::Result<()> {
        let args = ["SPHardwareDataType", "-json"];
        let reply = self.check(&Call::new("/usr/sbin/system_profiler", args))?;
        let info: Value = serde_json::from_str(&reply.stdout)?;
        match info["SPHardwareDataType"][0]["machine_name"].as_str() {
            Some("Mac Studio") => Ok(()),
            found => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the router belongs on the Mac Studio, but this is {}",
                    found.unwrap_or("an unknown Mac")
                ),
            )),
        }
    }
    fn plist_owner(&self) -> io::Result<Owner> {
        let path = self.layout.plist();
        let Some(bytes) = optional(fs::read(&path))? else {
            return Ok(Owner::Nobody);
        };
        let text = String::from_utf8_lossy(&bytes);
        let ours = escape(utf8(&self.layout.binary())?);
        if text.contains(&format!("<string>{ours}</string>")) {
            Ok(Owner::V2)
        } else if text.contains(&format!("/{V1_SCRIPT}</string>")) {
            Ok(Owner::V1)
        } else {
            Err(io::Error::other(format!(
                "{} belongs to neither OmniMic version. Move it away and try again",
                path.display()
            )))
        }
    }
    fn link_owner(&self) -> io::Result<Owner> {
        let path = self.layout.link();
        let Some(meta) = optional(fs::symlink_metadata(&path))? else {
            return Ok(Owner::Nobody);
        };
        if meta.is_symlink() {
            let target = fs::read_link(&path)?;
            if target == self.layout.binary() {
                return Ok(Owner::V2);
            }
            if target.file_name().is_some_and(|n| n == V1_SCRIPT) {
                return Ok(Owner::V1);
            }
        }
        Err(io::Error::other(format!(
            "refusing to replace {}, which belongs to neither OmniMic version",
            path.display()
        )))
    }
    /// Save whatever of v1 is installed. Files of v2 never get into the backup.
    fn back_up_v1(&self) -> io::Result<()> {
        let (plist, link) = (self.plist_owner()?, self.link_owner()?);
        if plist != Owner::V1 && link != Owner::V1 {
            return Ok(());
        }
        let dir = self.layout.backup();
        fs::create_dir_all(&dir)?;
        if link == Owner::V1 {
            let target = fs::read_link(self.layout.link())?;
            atomic_symlink(&target, &dir.join(LINK_BACKUP))?;
        }
        if plist == Owner::V1 {
            let bytes = fs::read(self.layout.plist())?;
            atomic_write(&dir.join(PLIST_BACKUP), &bytes, 0o600)?;
        }
        self.say(format!("backed up v1 to {}", dir.display()));
        Ok(())
    }
    fn loaded(&self) -> io::Result<bool> {
        let args = ["print".into(), self.layout.service()];
        let reply = self.runner.run(&Call::new("/bin/launchctl", args))?;
        match reply.code {
            Some(0) => Ok(true),
            Some(NOT_FOUND) => Ok(false),
            _ => Err(io::Error::other(format!(
                "launchctl print failed: {}",
                reply.explain()
            ))),
        }
    }
    fn router_running(&self) -> io::Result<bool> {
        match router::acquire(&self.layout.router_lock()) {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(e) => Err(e),
        }
    }
    /// Stop the service, of either version, and wait until it is really gone.
    fn unload(&self) -> io::Result<()> {
        fs::create_dir_all(self.layout.dir())?;
        let mut complaint = String::new();
        if self.loaded()? {
            let args = ["bootout".into(), self.layout.service()];
            let reply = self.runner.run(&Call::new("/bin/launchctl", args))?;
            // It may complain that this is still in progress, so the polls below decide.
            if !reply.ok() {
                complaint = format!(". bootout said {}", reply.explain());
            }
        }
        let deadline = Instant::now() + self.timing.unload;
        loop {
            let (loaded, running) = (self.loaded()?, self.router_running()?);
            if !loaded && !running {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let what = if loaded {
                    format!("launchd still has {}", self.layout.service())
                } else {
                    format!(
                        "a router outside launchd holds {}. Stop it",
                        self.layout.router_lock().display()
                    )
                };
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "not stopped after {:?}: {what}{complaint}",
                        self.timing.unload
                    ),
                ));
            }
            thread::sleep(self.timing.poll);
        }
    }
    fn bootstrap(&self) -> io::Result<Value> {
        let plist = self.layout.plist();
        let domain = self.layout.domain();
        let args = ["bootstrap", &domain, utf8(&plist)?];
        self.check(&Call::new("/bin/launchctl", args))?;
        self.wait_ready()
    }
    fn wait_ready(&self) -> io::Result<Value> {
        let deadline = Instant::now() + self.timing.ready;
        loop {
            let error = match control::request(&self.layout.socket(), "status") {
                Ok(status) if status.get("error").is_none() => return Ok(status),
                Ok(status) => status["error"].to_string(),
                Err(e) => e.to_string(),
            };
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the router did not answer on {} within {:?}: {error}. See the logs in {}",
                        self.layout.socket().display(),
                        self.timing.ready,
                        self.layout.dir().display()
                    ),
                ));
            }
            thread::sleep(self.timing.poll);
        }
    }
    /// Say so when the router answers but does not hear the microphone yet.
    fn report_capture(&self, mut status: Value) {
        let deadline = Instant::now() + self.timing.ready.min(Duration::from_secs(2));
        while status["capture"]["running"] != true && Instant::now() < deadline {
            thread::sleep(self.timing.poll);
            match control::request(&self.layout.socket(), "status") {
                Ok(next) => status = next,
                Err(e) => return self.say(format!("WARNING: the router stopped answering: {e}")),
            }
        }
        let capture = &status["capture"];
        if capture["running"] == true {
            return self.say(format!("capturing from {}", capture["input_device"]));
        }
        self.say(format!(
            "WARNING: the router runs but does not capture yet (microphone access {}, last \
             error {}). Answer the microphone prompt, or turn on omnimic in System Settings > \
             Privacy & Security > Microphone. Then check with: omnimic diag",
            capture["microphone_access"], capture["last_error"]
        ));
    }
}

/// Install `source` and start it. Everything that can be refused is, before v1 stops.
pub fn install(ops: &Ops<'_>, source: &Path, allow_adhoc: bool) -> io::Result<()> {
    ops.require_studio()?;
    let layout = ops.layout;
    let (dir, binary, agent) = (layout.dir(), layout.binary(), layout.plist());
    for path in [&dir.join("x"), &binary, &agent] {
        fs::create_dir_all(path.parent().expect("these paths have parents"))?;
    }
    let config = layout.config();
    if Config::load_optional(&config)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", config.display())))?
        .is_none()
    {
        atomic_json(&config, &Config::default())?;
        ops.say(format!("wrote defaults to {}", config.display()));
    }
    let bin_dir = binary.parent().expect("the binary has a parent");
    let staged = ops.stage(source, bin_dir, allow_adhoc)?;
    let version = ops.version(&staged)?;
    ops.back_up_v1()?;

    ops.unload()?;
    staged.persist(&binary)?;
    atomic_symlink(&binary, &layout.link())?;
    atomic_write(&agent, plist(&binary, &dir)?.as_bytes(), 0o644)?;
    let status = ops.bootstrap().map_err(|e| {
        let help = "Fix the cause and run `omnimic start`, or return with `omnimic rollback-v1`";
        io::Error::new(e.kind(), format!("{e}. {help}"))
    })?;
    ops.say(format!("installed and started {version}"));
    ops.report_capture(status);
    Ok(())
}
/// Remove v2. The config and the v1 backup stay.
pub fn uninstall(ops: &Ops<'_>) -> io::Result<()> {
    ops.require_studio()?;
    if ops.plist_owner()? == Owner::V1 || ops.link_owner()? == Owner::V1 {
        return Err(io::Error::other(
            "v1 is installed. Remove it with its own `omnimic.py uninstall`",
        ));
    }
    ops.unload()?;
    let layout = ops.layout;
    for path in [layout.plist(), layout.link(), layout.binary()] {
        optional(fs::remove_file(path))?;
    }
    ops.say("uninstalled");
    if layout.backup().join(PLIST_BACKUP).exists() {
        ops.say(format!(
            "the v1 backup stays in {}",
            layout.backup().display()
        ));
    }
    Ok(())
}
pub fn start(ops: &Ops<'_>) -> io::Result<()> {
    ops.require_studio()?;
    if ops.plist_owner()? == Owner::Nobody {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "not installed. Run `omnimic install`",
        ));
    }
    if ops.loaded()? {
        ops.wait_ready()?;
        ops.say("already running");
        return Ok(());
    }
    let status = ops.bootstrap()?;
    ops.say("started");
    ops.report_capture(status);
    Ok(())
}
pub fn stop(ops: &Ops<'_>) -> io::Result<()> {
    ops.require_studio()?;
    ops.unload()?;
    ops.say("stopped");
    Ok(())
}
/// Return to v1 from local files alone. Refuses before stopping v2 if v1 cannot run.
pub fn rollback_v1(ops: &Ops<'_>) -> io::Result<()> {
    ops.require_studio()?;
    let backup = ops.layout.backup();
    let missing = |what: PathBuf| {
        move |e: io::Error| {
            io::Error::new(
                e.kind(),
                format!("cannot return to v1: {}: {e}", what.display()),
            )
        }
    };
    let saved_plist = backup.join(PLIST_BACKUP);
    let bytes = fs::read(&saved_plist).map_err(missing(saved_plist))?;
    let saved_link = backup.join(LINK_BACKUP);
    let script = fs::read_link(&saved_link).map_err(missing(saved_link))?;
    let link = ops.layout.link();
    // A relative target counts from the directory of the original link.
    let resolved = link.parent().unwrap_or(Path::new("/")).join(&script);
    fs::metadata(&resolved).map_err(missing(resolved.clone()))?;

    ops.unload()?;
    atomic_symlink(&script, &link)?;
    atomic_write(&ops.layout.plist(), &bytes, 0o644)?;
    ops.bootstrap()?;
    ops.say(format!("v1 is running again from {}", resolved.display()));
    Ok(())
}
