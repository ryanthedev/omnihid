//! The LaunchAgent on the Mac Studio: install, control, and return to v1.
use crate::{
    config::Config,
    control,
    ops::{Call, Input, LABEL, Layout, Ops, utf8},
    router,
    state::{atomic_json, atomic_write},
};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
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
impl Owner {
    /// Whether `status` is an answer of this version's router.
    fn answers(self, status: &Value) -> bool {
        // Only v2 reports a generation.
        let v2 = status["route_gen"].is_u64();
        match self {
            Self::Nobody => false,
            Self::V2 => v2,
            Self::V1 => {
                !v2 && ["slot", "locked", "active"]
                    .iter()
                    .all(|key| status.get(key).is_some())
                    && status["muted"].is_boolean()
                    && status["capturing"].is_boolean()
                    && status["connected"].is_array()
            }
        }
    }
}
/// A backup in which the LaunchAgent and the symlink are both v1's and name the same script.
struct V1 {
    plist: Vec<u8>,
    /// The target of the symlink, as it was.
    link: PathBuf,
    interpreter: PathBuf,
    script: PathBuf,
}
fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn at(path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}
fn require_executable(path: &Path) -> io::Result<()> {
    let meta = fs::metadata(path).map_err(at(path))?;
    if meta.is_file() && meta.len() > 0 && meta.permissions().mode() & 0o111 != 0 {
        return Ok(());
    }
    Err(invalid(format!("{} is not executable", path.display())))
}
fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}
/// Serialize config and installation changes across concurrent `omnimic` commands.
pub fn acquire_operation_lock(layout: &Layout, say: impl Fn(&str)) -> io::Result<File> {
    fs::create_dir_all(layout.dir())?;
    let path = layout.operation_lock();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(at(&path))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            say("waiting for another omnimic command to finish");
            file.lock()?;
        }
        Err(TryLockError::Error(e)) => return Err(e),
    }
    Ok(file)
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
    /// Keep other commands from changing the installation until the result is dropped. Every
    /// process that the holder waits for has a deadline, so this ends.
    fn exclusive(&self) -> io::Result<File> {
        acquire_operation_lock(self.layout, |msg| self.say(msg))
    }
    /// Which version a LaunchAgent starts, or `None` if it is neither.
    fn agent_owner(&self, plist: &[u8]) -> io::Result<Option<Owner>> {
        let text = String::from_utf8_lossy(plist);
        let ours = escape(utf8(&self.layout.binary())?);
        Ok(if text.contains(&format!("<string>{ours}</string>")) {
            Some(Owner::V2)
        } else if text.contains(&format!("/{V1_SCRIPT}</string>")) {
            Some(Owner::V1)
        } else {
            None
        })
    }
    fn plist_owner(&self) -> io::Result<Owner> {
        let path = self.layout.plist();
        let Some(bytes) = optional(fs::read(&path))? else {
            return Ok(Owner::Nobody);
        };
        self.agent_owner(&bytes)?.ok_or_else(|| {
            io::Error::other(format!(
                "{} belongs to neither OmniMic version. Move it away and try again",
                path.display()
            ))
        })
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
    /// Read the backup and verify that it is a complete v1. Whether that v1 can still run is
    /// up to [`Self::require_runnable`].
    fn v1_backup(&self) -> io::Result<V1> {
        let dir = self.layout.backup();
        let (saved, saved_link) = (dir.join(PLIST_BACKUP), dir.join(LINK_BACKUP));
        let plist = fs::read(&saved).map_err(at(&saved))?;
        let link = fs::read_link(&saved_link).map_err(at(&saved_link))?;
        let foreign = |why: &str| invalid(format!("{} {why}", saved.display()));
        if self.agent_owner(&plist)? != Some(Owner::V1) {
            return Err(foreign("is not v1's LaunchAgent"));
        }
        // From memory, so that what is checked here is exactly what gets restored.
        let reply = self.runner.run(&Call {
            stdin: Input::Bytes(plist.clone()),
            ..Call::new("/usr/bin/plutil", ["-convert", "json", "-o", "-", "-"])
        })?;
        if !reply.ok() {
            return Err(foreign(&format!("is unreadable: {}", reply.explain())));
        }
        let agent: Value = serde_json::from_str(&reply.stdout)?;
        if agent["Label"] != LABEL {
            return Err(foreign(&format!("has the label {}", agent["Label"])));
        }
        let args = &agent["ProgramArguments"];
        let words: Option<Vec<_>> = args
            .as_array()
            .map(|args| args.iter().filter_map(Value::as_str).collect());
        let (interpreter, script) = match words.as_deref() {
            Some([interpreter, script, "run"])
                if args.as_array().is_some_and(|args| args.len() == 3)
                    && Path::new(interpreter).is_absolute()
                    && Path::new(script).is_absolute()
                    && Path::new(script)
                        .file_name()
                        .is_some_and(|n| n == V1_SCRIPT) =>
            {
                (PathBuf::from(interpreter), PathBuf::from(script))
            }
            _ => return Err(foreign(&format!("does not start v1, but {args}"))),
        };
        // launchd runs `Program`, if there is one, instead of the first argument. Compare the raw
        // strings: as a `Path`, `python3/.` equals `python3`, but launchd cannot run it.
        if let Some(program) = agent.get("Program")
            && program != &args[0]
        {
            return Err(foreign(&format!(
                "has the Program {program} instead of {}",
                interpreter.display()
            )));
        }
        // A relative target counts from the directory of the original link.
        let original = self.layout.link();
        let linked = original.parent().unwrap_or(Path::new("/")).join(&link);
        let same = linked == script
            || matches!(
                (fs::canonicalize(&linked), fs::canonicalize(&script)),
                (Ok(a), Ok(b)) if a == b
            );
        if !same {
            return Err(foreign(&format!(
                "starts {}, but the saved symlink names {}",
                script.display(),
                linked.display()
            )));
        }
        Ok(V1 {
            plist,
            link,
            interpreter,
            script,
        })
    }
    /// Verify that launchd could run this v1 and that v1 could capture.
    fn require_runnable(&self, v1: &V1) -> io::Result<()> {
        // v1 looks for its capture program next to the real script.
        let script = fs::canonicalize(&v1.script).map_err(at(&v1.script))?;
        require_executable(&v1.interpreter)?;
        let capture = script.with_file_name("build").join("omnimic-capture");
        require_executable(&capture)?;
        // It may still not launch, for example if it was built for another Mac. This neither
        // records nor needs microphone access.
        self.check(&Call {
            timeout: Duration::from_secs(5),
            ..Call::new(utf8(&capture)?, ["--list-devices"])
        })?;
        // Loads all of v1, but exits before it reads or changes anything.
        let args = [utf8(&v1.script)?, "--help"];
        let help = self.check(&Call {
            timeout: Duration::from_secs(5),
            ..Call::new(utf8(&v1.interpreter)?, args)
        })?;
        if !help.stdout.contains("OmniHID microphone router") {
            return Err(invalid(format!("{} is not v1", v1.script.display())));
        }
        Ok(())
    }
    /// Save whatever of v1 is installed. Files of v2 never get into the backup, and the first
    /// complete backup stays.
    fn back_up_v1(&self) -> io::Result<()> {
        let (plist, link) = (self.plist_owner()?, self.link_owner()?);
        if plist != Owner::V1 && link != Owner::V1 {
            return Ok(());
        }
        let dir = self.layout.backup();
        let saved = match self.v1_backup() {
            Ok(v1) => {
                self.say(format!("keeping the v1 backup in {}", dir.display()));
                Ok(v1)
            }
            Err(e) => {
                use io::ErrorKind::{InvalidData, InvalidInput, NotFound};
                // Anything else, such as missing permission, says nothing about its content.
                if !matches!(e.kind(), InvalidData | InvalidInput | NotFound) {
                    return Err(e);
                }
                self.save_v1(plist, link)?;
                self.v1_backup()
            }
        };
        if let Err(e) = saved.and_then(|v1| self.require_runnable(&v1)) {
            self.say(format!(
                "WARNING: rollback-v1 will not work with the backup in {}: {e}",
                dir.display()
            ));
        }
        Ok(())
    }
    fn save_v1(&self, plist: Owner, link: Owner) -> io::Result<()> {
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
    /// Start the installed LaunchAgent and wait for the router of `version` to answer.
    fn bootstrap(&self, version: Owner) -> io::Result<Value> {
        let plist = self.layout.plist();
        let domain = self.layout.domain();
        let args = ["bootstrap", &domain, utf8(&plist)?];
        self.check(&Call::new("/bin/launchctl", args))?;
        self.wait_ready(version)
    }
    fn wait_ready(&self, version: Owner) -> io::Result<Value> {
        let deadline = Instant::now() + self.timing.ready;
        let name = format!("{version:?}").to_lowercase();
        loop {
            let error = match control::request(&self.layout.socket(), "status") {
                Ok(status) if version.answers(&status) => return Ok(status),
                Ok(status) => format!("something else said {status}"),
                Err(e) => e.to_string(),
            };
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "no answer from {name} on {} within {:?}: {error}. See the logs in {}",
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
    let _lock = ops.exclusive()?;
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
    let status = ops.bootstrap(Owner::V2).map_err(|e| {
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
    let _lock = ops.exclusive()?;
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
    let _lock = ops.exclusive()?;
    let version = ops.plist_owner()?;
    if version == Owner::Nobody {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "not installed. Run `omnimic install`",
        ));
    }
    if ops.loaded()? {
        ops.wait_ready(version)?;
        ops.say("already running");
        return Ok(());
    }
    let status = ops.bootstrap(version)?;
    ops.say("started");
    if version == Owner::V2 {
        ops.report_capture(status);
    }
    Ok(())
}
pub fn stop(ops: &Ops<'_>) -> io::Result<()> {
    ops.require_studio()?;
    let _lock = ops.exclusive()?;
    ops.unload()?;
    ops.say("stopped");
    Ok(())
}
/// Return to v1 from local files alone. Refuses before stopping v2 if v1 cannot run.
pub fn rollback_v1(ops: &Ops<'_>) -> io::Result<()> {
    ops.require_studio()?;
    let _lock = ops.exclusive()?;
    // Neither may be something that is not ours to replace.
    ops.plist_owner()?;
    ops.link_owner()?;
    let v1 = ops
        .v1_backup()
        .and_then(|v1| ops.require_runnable(&v1).map(|()| v1))
        .map_err(|e| io::Error::new(e.kind(), format!("cannot return to v1: {e}")))?;

    ops.unload()?;
    atomic_symlink(&v1.link, &ops.layout.link())?;
    atomic_write(&ops.layout.plist(), &v1.plist, 0o644)?;
    ops.bootstrap(Owner::V1).map_err(|e| {
        let help = "v1 is restored but does not work. To return to v2, run `omnimic install` \
                    from its release build";
        io::Error::new(e.kind(), format!("{e}. {help}"))
    })?;
    ops.say(format!(
        "v1 is running again from {}. Check its `capturing` with: omnimic status",
        v1.script.display()
    ));
    Ok(())
}
