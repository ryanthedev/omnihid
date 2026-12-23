//! The operator commands against a fake Mac Studio and fake remotes.
//!
//! Nothing here reaches launchd, the keychain, codesign or the network: [`World`] answers
//! every process call. It runs the script that `deploy` sends over SSH for real, but in a
//! local shell whose home is a temporary directory. It also runs `plutil`, a fake Python and
//! a fake capture program for real, on data in that directory.
use omnimic::{
    audio::backend::{BackendError, FakeBackend, FakeState, MicAuthorization, Transport},
    config::Config,
    deploy, diag, install,
    ops::{self, Call, Input, Layout, Ops, Reply, Runner, Timing, VERSION},
    selftest::{self, Outcome, Probe, Stage, TCC_ZEROED, Wiring},
    sink,
};
use std::{
    collections::BTreeMap,
    fs::{self, File, Permissions},
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{PermissionsExt, symlink},
            net::UnixListener,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

const DEVELOPER_ID: &str =
    "  1) 3472E0CAF2774FBF592BF88B6A5F0727579A42EE \"Developer ID Application: A B (TEAM)\"\n";
const OTHER_ID: &str = "  1) 90DCCA24BBD1B0443E92825E8CA948E35D9CD689 \"Apple Development: A\"\n";
const STABLE: &str = "designated => identifier \"com.omnihid.omnimic\" and anchor apple generic\n";
const CDHASH: &str = "# designated => cdhash H\"0123\"\n";
const HOSTS: [&str; 2] = ["ska", "vana"];

struct World {
    root: tempfile::TempDir,
    layout: Layout,
    machine: &'static str,
    identities: &'static str,
    requirement: &'static str,
    calls: Mutex<Vec<Call>>,
    said: Mutex<Vec<String>>,
    loaded: AtomicBool,
    /// How many more times `launchctl print` finds the service after `bootout`.
    lingers: AtomicU32,
    /// Counts down from `lingers` once `bootout` was called.
    leaving: Mutex<Option<u32>>,
    /// `router.lock`, as the running router holds it.
    lock: Arc<Mutex<Option<File>>>,
    /// How long the router keeps it after `bootout`.
    release_after: Duration,
    /// For a new router to answer.
    ready: Duration,
    /// What v1 answers to `status`.
    v1_status: &'static str,
    /// The next `bootout` reports here, and then waits.
    pause: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}
const V1_STATUS: &str =
    r#"{"slot":null,"locked":null,"active":null,"muted":false,"connected":[],"capturing":false}"#;
const V2_STATUS: &str =
    r#"{"route_gen":1,"capture":{"running":true,"microphone_access":"authorized"}}"#;
/// A LaunchAgent as v1 writes it.
fn v1_plist(label: &str, args: &[&str]) -> String {
    let args: String = args
        .iter()
        .map(|a| format!("<string>{a}</string>"))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array>{args}</array></dict></plist>
"#
    )
}
fn write_executable(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}
impl World {
    fn new() -> Self {
        // Not in TMPDIR, whose length may exceed what a socket path allows.
        let root = tempfile::Builder::new()
            .prefix("omt")
            // Resolved, because v1's capture program is called by its real path.
            .tempdir_in(fs::canonicalize("/tmp").unwrap())
            .unwrap();
        let layout = Layout {
            home: root.path().join("home"),
            uid: 501,
        };
        fs::create_dir_all(layout.dir()).unwrap();
        for host in HOSTS {
            fs::create_dir_all(root.path().join(host)).unwrap();
        }
        let world = Self {
            root,
            layout,
            machine: "Mac Studio",
            identities: DEVELOPER_ID,
            requirement: STABLE,
            calls: Mutex::default(),
            said: Mutex::default(),
            loaded: AtomicBool::new(false),
            lingers: AtomicU32::new(0),
            leaving: Mutex::default(),
            lock: Arc::default(),
            release_after: Duration::ZERO,
            ready: Duration::from_secs(2),
            v1_status: V1_STATUS,
            pause: Mutex::default(),
        };
        world.build("new");
        world
    }
    fn with<T>(&self, run: impl FnOnce(&Ops<'_>) -> T) -> T {
        let say = |line: &str| self.said.lock().unwrap().push(line.into());
        run(&Ops {
            runner: self,
            layout: &self.layout,
            timing: Timing {
                poll: Duration::from_millis(2),
                unload: Duration::from_millis(400),
                ready: self.ready,
            },
            say: &say,
        })
    }
    fn source(&self) -> PathBuf {
        self.root.path().join("release-omnimic")
    }
    /// Make a "release binary" that behaves differently on hosts with certain marker files.
    fn build(&self, mark: &str) {
        let script = format!(
            r#"#!/bin/sh
# {mark}
case "$1" in
--version) if [ -e "$HOME/runs-old" ]; then echo "omnimic old"; else echo "omnimic {VERSION}"; fi;;
sink)
  [ "$*" = "sink --check-device BlackHole 2ch" ] || exit 64
  if [ -e "$HOME/no-device" ]; then echo '{{"ok":false}}'; exit 1; fi
  if [ -e "$HOME/report" ]; then
    cat "$HOME/report"
    if grep -q '"ok":true' "$HOME/report"; then exit 0; else exit 1; fi
  fi
  echo '{{"ok":true,"format_error":null}}';;
*) exit 64;;
esac
"#
        );
        write_executable(&self.source(), &script);
    }
    fn calls(&self, program: &str, first: &str) -> Vec<Call> {
        let calls = self.calls.lock().unwrap();
        let wanted = |c: &&Call| {
            c.program.ends_with(program)
                && (first.is_empty() || c.args.first().is_some_and(|a| a == first))
        };
        calls.iter().filter(wanted).cloned().collect()
    }
    fn said(&self) -> String {
        self.said.lock().unwrap().join("\n")
    }
    fn hold_lock(&self) {
        let file = File::create(self.layout.router_lock()).unwrap();
        // SAFETY: the descriptor is open for the whole call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(locked, 0);
        *self.lock.lock().unwrap() = Some(file);
    }
    fn python(&self) -> PathBuf {
        self.layout.home.join("python/python3")
    }
    fn capture(&self) -> PathBuf {
        self.layout.home.join("repo/build/omnimic-capture")
    }
    /// A v1 that is installed and running. Returns its plist and script.
    fn install_v1(&self) -> (String, PathBuf) {
        let script = self.layout.home.join("repo/omnimic.py");
        write_executable(
            &self.capture(),
            "#!/bin/sh\n[ \"$*\" = --list-devices ] && echo Microphone\n",
        );
        fs::write(&script, "v1").unwrap();
        write_executable(
            &self.python(),
            "#!/bin/sh\n[ \"$2\" = --help ] && [ \"$(cat \"$1\")\" = v1 ] && echo OmniHID microphone router\n",
        );
        fs::create_dir_all(self.layout.link().parent().unwrap()).unwrap();
        symlink(&script, self.layout.link()).unwrap();
        let args = [&self.python(), &script].map(|p| p.to_str().unwrap().to_owned());
        let plist = v1_plist(ops::LABEL, &[&args[0], &args[1], "run"]);
        fs::create_dir_all(self.layout.plist().parent().unwrap()).unwrap();
        fs::write(self.layout.plist(), &plist).unwrap();
        self.loaded.store(true, Ordering::SeqCst);
        self.hold_lock();
        (plist, script)
    }
    fn install(&self) -> io::Result<()> {
        self.with(|ops| install::install(ops, &self.source(), false))
    }

    fn launchctl(&self, args: &[&str]) -> Reply {
        let service = format!("gui/501/{}", ops::LABEL);
        match args {
            ["print", name] => {
                assert_eq!(*name, service);
                let mut leaving = self.leaving.lock().unwrap();
                match leaving.as_mut() {
                    Some(0) => {
                        self.loaded.store(false, Ordering::SeqCst);
                        *leaving = None;
                    }
                    Some(left) => *left -= 1,
                    None => {}
                }
                reply(
                    if self.loaded.load(Ordering::SeqCst) {
                        0
                    } else {
                        113
                    },
                    "",
                )
            }
            ["bootout", name] => {
                assert_eq!(*name, service);
                let pause = self.pause.lock().unwrap().take();
                if let Some((reached, resume)) = pause {
                    reached.send(()).unwrap();
                    // Never blocks a `thread::scope` whose test has failed.
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                *self.leaving.lock().unwrap() = Some(self.lingers.load(Ordering::SeqCst));
                let _ = fs::remove_file(self.layout.socket());
                let (lock, after) = (Arc::clone(&self.lock), self.release_after);
                thread::spawn(move || {
                    thread::sleep(after);
                    lock.lock().unwrap().take();
                });
                // As launchd says while the service is still going away.
                reply(36, "Operation now in progress")
            }
            ["bootstrap", "gui/501", plist] => {
                assert_eq!(Path::new(plist), self.layout.plist());
                assert!(!self.loaded.swap(true, Ordering::SeqCst), "loaded twice");
                assert!(self.lock.lock().unwrap().is_none(), "two routers at once");
                self.hold_lock();
                let v1 = fs::read_to_string(plist).unwrap().contains("omnimic.py");
                let status = if v1 { self.v1_status } else { V2_STATUS };
                let listener = UnixListener::bind(self.layout.socket()).unwrap();
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        let mut stream = stream.unwrap();
                        let mut line = String::new();
                        BufReader::new(&stream).read_line(&mut line).unwrap();
                        // The client may be gone.
                        let _ = writeln!(stream, "{status}");
                    }
                });
                reply(0, "")
            }
            ["plist", _] => reply(
                0,
                "\"CFBundleIdentifier\" = \"x\";\n\"NSMicrophoneUsageDescription\" = \"y\";",
            ),
            _ => panic!("unexpected launchctl {args:?}"),
        }
    }
    /// Run the command as sshd would, with the remote's own home.
    fn ssh(&self, call: &Call) -> io::Result<Reply> {
        let [.., alias, command] = &*call.args else {
            panic!("no command: {call:?}")
        };
        let home = self.root.path().join(alias);
        let mut stdin = Stdio::null();
        if let Input::File(path) = &call.stdin {
            let mut bytes = fs::read(path)?;
            if home.join("drops-upload").exists() {
                bytes.truncate(bytes.len() / 2);
            }
            let sent = home.join("sent");
            fs::write(&sent, bytes)?;
            stdin = File::open(sent)?.into();
        }
        let output = Command::new("/bin/sh")
            .args(["-c", command])
            .env("HOME", home)
            .stdin(stdin)
            .output()?;
        Ok(Reply {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into(),
            stderr: String::from_utf8_lossy(&output.stderr).into(),
        })
    }
}
fn reply(code: i32, stdout: &str) -> Reply {
    Reply {
        code: Some(code),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}
impl Runner for World {
    fn run(&self, call: &Call) -> io::Result<Reply> {
        self.calls.lock().unwrap().push(call.clone());
        let args: Vec<_> = call.args.iter().map(String::as_str).collect();
        Ok(match &*call.program {
            "/usr/sbin/system_profiler" => reply(
                0,
                &format!(
                    r#"{{"SPHardwareDataType":[{{"machine_name":"{}"}}]}}"#,
                    self.machine
                ),
            ),
            "/usr/bin/security" => reply(0, self.identities),
            "/usr/bin/codesign" if args[0] == "-d" => reply(0, self.requirement),
            "/usr/bin/codesign" => reply(0, ""),
            "/bin/launchctl" => self.launchctl(&args),
            "/usr/bin/ssh" => return self.ssh(call),
            "cargo" => reply(0, ""),
            _ if args == ["--version"] => reply(0, &format!("omnimic {VERSION}\n")),
            "/usr/bin/plutil" => return ops::System.run(call),
            program if [self.python(), self.capture()].contains(&program.into()) => {
                return ops::System.run(call);
            }
            program => panic!("unexpected process {program} {args:?}"),
        })
    }
}

// Deploy

/// Put an old v2 and v1's sink on a remote. Returns the directory that holds them.
fn seed_remote(world: &World, host: &str) -> PathBuf {
    let bin = world.root.path().join(host).join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("omnimic"), "old v2").unwrap();
    fs::write(bin.join("omnimic-sink"), "v1 sink").unwrap();
    bin
}
fn names(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}
#[test]
fn deploy_replaces_every_remote_atomically() {
    let world = World::new();
    let bins = HOSTS.map(|host| seed_remote(&world, host));
    let open = File::open(bins[0].join("omnimic")).unwrap();
    world
        .with(|ops| deploy::deploy(ops, &Config::default(), &world.source(), false))
        .unwrap();

    let new = fs::read(world.source()).unwrap();
    for bin in &bins {
        assert_eq!(fs::read(bin.join("omnimic")).unwrap(), new);
        let mode = fs::metadata(bin.join("omnimic")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);
        assert_eq!(fs::read(bin.join("omnimic-sink")).unwrap(), b"v1 sink");
        assert_eq!(names(bin), ["omnimic", "omnimic-sink"]);
    }
    // Renamed over, not written into: a running sink keeps its own file.
    assert_eq!(io::read_to_string(open).unwrap(), "old v2");

    let calls = world.calls("ssh", "");
    assert_eq!(calls.len(), HOSTS.len());
    for call in calls {
        for option in ["-oBatchMode=yes", "-oControlPath=none"] {
            assert!(call.args.iter().any(|a| a == option), "{call:?}");
        }
        let command = call.args.last().unwrap();
        assert!(command.contains(".omnimic.XXXXXX"), "{command}");
    }
}
#[test]
fn a_binary_that_fails_its_checks_replaces_nothing() {
    for (marker, complaint) in [
        ("no-device", "\"ok\":false"),
        ("runs-old", "version mismatch"),
        ("drops-upload", "incomplete"),
    ] {
        let world = World::new();
        let [ska, vana] = HOSTS.map(|host| seed_remote(&world, host));
        fs::write(world.root.path().join("ska").join(marker), "").unwrap();
        let error = world
            .with(|ops| deploy::deploy(ops, &Config::default(), &world.source(), false))
            .unwrap_err()
            .to_string();
        assert!(error.contains("ska") && !error.contains("vana"), "{error}");
        assert!(world.said().contains(complaint), "{}", world.said());
        assert_eq!(fs::read(ska.join("omnimic")).unwrap(), b"old v2");
        assert_eq!(names(&ska), ["omnimic", "omnimic-sink"], "{marker}");
        // The other remote is not held up.
        assert_ne!(fs::read(vana.join("omnimic")).unwrap(), b"old v2");
    }
}
#[test]
fn deploy_never_targets_the_v1_sink() {
    let world = World::new();
    let config = Config {
        remote_bin: "~/.local/bin/omnimic-sink".into(),
        ..Config::default()
    };
    let result = world.with(|ops| deploy::deploy(ops, &config, &world.source(), false));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert!(world.calls("ssh", "").is_empty());
}
#[test]
fn deploy_recognizes_the_v1_sink_under_any_name() {
    // Known from the config alone.
    for (remote_bin, remote_sink) in [
        ("~/.local/bin/OmniMic-Sink", None),
        ("/opt/omnimic-sink/", None),
        ("~/bin/router", Some("~/bin/Router")),
    ] {
        let world = World::new();
        let config = Config {
            remote_bin: remote_bin.into(),
            remote_sink: remote_sink.map(String::from),
            ..Config::default()
        };
        let result = world.with(|ops| deploy::deploy(ops, &config, &world.source(), false));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(world.calls("ssh", "").is_empty(), "{remote_bin}");
    }
    // Known only to the remote's file system.
    type Arrange = fn(&Path);
    let v1_is_a_link: Arrange = |bin| {
        fs::remove_file(bin.join("omnimic-sink")).unwrap();
        symlink("omnimic", bin.join("omnimic-sink")).unwrap();
    };
    let v2_is_a_link: Arrange = |bin| {
        fs::remove_file(bin.join("omnimic")).unwrap();
        symlink("omnimic-sink", bin.join("omnimic")).unwrap();
    };
    let hard_link: Arrange = |bin| {
        fs::remove_file(bin.join("omnimic")).unwrap();
        fs::hard_link(bin.join("omnimic-sink"), bin.join("omnimic")).unwrap();
    };
    let linked_directory: Arrange = |bin| {
        fs::write(bin.join("legacy"), "v1 sink").unwrap();
        symlink(bin, bin.join("../alias")).unwrap();
    };
    let directory: Arrange = |bin| fs::create_dir(bin.join("folder")).unwrap();
    let bin = "~/.local/bin/omnimic";
    let cases: [(&str, Option<&str>, Arrange, &str); 5] = [
        (bin, None, v1_is_a_link, "same file"),
        (bin, None, v2_is_a_link, "same file"),
        (bin, None, hard_link, "same file"),
        (
            "~/.local/alias/legacy",
            Some("~/.local/bin/legacy"),
            linked_directory,
            "same file",
        ),
        ("~/.local/bin/folder", None, directory, "is a directory"),
    ];
    for (remote_bin, remote_sink, arrange, complaint) in cases {
        let world = World::new();
        let bins = HOSTS.map(|host| seed_remote(&world, host));
        arrange(&bins[0]);
        let look = || {
            let files = names(&bins[0]);
            let content = files.iter().map(|n| fs::read(bins[0].join(n)).ok());
            (content.collect::<Vec<_>>(), files)
        };
        let before = look();
        let config = Config {
            remote_bin: remote_bin.into(),
            remote_sink: remote_sink.map(String::from),
            ..Config::default()
        };
        let result = world.with(|ops| deploy::deploy(ops, &config, &world.source(), false));
        assert!(result.unwrap_err().to_string().contains("ska"));
        assert!(world.said().contains(complaint), "{}", world.said());
        assert_eq!(look(), before, "{remote_bin}");
    }
}
/// The report that a remote prints about a device in this state.
fn device_report(edit: impl FnOnce(&mut FakeState)) -> String {
    let device = FakeBackend::device(1, sink::DEVICE, Transport::Virtual);
    let backend = FakeBackend::new(vec![device], None);
    backend.with(edit);
    sink::check_device(&backend, sink::DEVICE).to_string()
}
#[test]
fn only_a_wrong_sample_rate_is_a_recoverable_device_error() {
    use diag::Verdict::{Fail, Ok as Good, Warn};
    let cases = [
        ("ready", Good, device_report(|_| {})),
        (
            "44100 Hz",
            Warn,
            device_report(|s| s.devices[0].sample_rate = 44_100.),
        ),
        ("Float32", Fail, device_report(|s| s.float_format = false)),
        // The rate must not hide what cannot be corrected.
        (
            "Float32",
            Fail,
            device_report(|s| {
                s.float_format = false;
                s.devices[0].sample_rate = 44_100.;
            }),
        ),
        (
            "CoreAudio status -50",
            Fail,
            device_report(|s| s.format_error = Some(BackendError::Os(-50))),
        ),
        (
            "disappeared",
            Fail,
            device_report(|s| s.format_error = Some(BackendError::Lost)),
        ),
        ("", Fail, device_report(|s| s.devices.clear())),
    ];
    let device_check = |world: &World| {
        let checks =
            world.with(|ops| diag::diagnose(ops, &world.source(), MicAuthorization::Authorized));
        let check = checks.into_iter().find(|c| c.name == "ska BlackHole 2ch");
        check.expect("the device was checked")
    };
    for (complaint, verdict, report) in cases {
        let world = World::new();
        world.install().unwrap();
        let bin = seed_remote(&world, "ska");
        fs::write(world.root.path().join("ska/report"), &report).unwrap();
        let result =
            world.with(|ops| deploy::deploy(ops, &Config::default(), &world.source(), false));
        assert_eq!(result.is_ok(), verdict != Fail, "{report}");
        let replaced = fs::read(bin.join("omnimic")).unwrap() != b"old v2";
        assert_eq!(replaced, verdict != Fail, "{report}");
        let warned = world.said().contains("ska: WARNING");
        assert_eq!(warned, verdict == Warn, "{report}");

        // Diagnose a binary that is there, whatever became of the deployment.
        fs::copy(world.source(), bin.join("omnimic")).unwrap();
        let check = device_check(&world);
        assert_eq!(check.verdict, verdict, "{check}");
        if verdict != Good {
            assert!(check.detail.contains(complaint), "{check}");
        }
    }
    // An older binary calls every format error ok.
    let world = World::new();
    world.install().unwrap();
    let bin = seed_remote(&world, "ska");
    fs::copy(world.source(), bin.join("omnimic")).unwrap();
    let old = r#"{"ok":true,"format_error":"device format is not native packed Float32"}"#;
    fs::write(world.root.path().join("ska/report"), old).unwrap();
    assert_eq!(device_check(&world).verdict, Fail);
}
#[test]
fn a_release_is_built_from_the_workspace_that_runs_it() {
    let world = World::new();
    let root = world.root.path();
    fs::write(root.join("Cargo.toml"), "").unwrap();
    let built = world.with(|ops| ops::release_binary(ops, &root.join("target/debug/omnimic")));
    assert_eq!(built.unwrap(), root.join("target/release/omnimic"));
    let calls = world.calls("cargo", "build");
    assert!(calls[0].args.iter().any(|a| a == "--release"));
}

// Signing

#[test]
fn without_a_developer_id_nothing_is_signed_or_changed() {
    let mut world = World::new();
    world.identities = OTHER_ID;
    let (plist, script) = world.install_v1();
    let install = world.install().unwrap_err().to_string();
    let deploy = world
        .with(|ops| deploy::deploy(ops, &Config::default(), &world.source(), false))
        .unwrap_err()
        .to_string();
    for error in [install, deploy] {
        assert!(error.contains("Developer ID Application"), "{error}");
        assert!(error.contains("--allow-adhoc"), "{error}");
    }
    assert!(world.calls("codesign", "").is_empty());
    assert!(world.calls("launchctl", "").is_empty());
    assert!(world.calls("ssh", "").is_empty());
    assert_eq!(fs::read_to_string(world.layout.plist()).unwrap(), plist);
    assert_eq!(fs::read_link(world.layout.link()).unwrap(), script);
    assert!(!world.layout.binary().exists());
}
#[test]
fn ad_hoc_signing_is_explicit_and_loud() {
    let mut world = World::new();
    (world.identities, world.requirement) = (OTHER_ID, CDHASH);
    world
        .with(|ops| install::install(ops, &world.source(), true))
        .unwrap();
    assert!(world.said().contains("WARNING: --allow-adhoc"));
    let args = &world.calls("codesign", "--force")[0].args;
    assert!(args.windows(2).any(|a| a == ["-s", "-"]), "{args:?}");

    // The flag permits ad hoc, but a Developer ID is still used when there is one.
    let world = World::new();
    world
        .with(|ops| install::install(ops, &world.source(), true))
        .unwrap();
    assert!(!world.said().contains("WARNING"), "{}", world.said());
}
#[test]
fn the_developer_id_must_end_up_in_the_signature() {
    let mut world = World::new();
    world.requirement = CDHASH;
    let error = world.install().unwrap_err().to_string();
    assert!(error.contains("not bound to the Developer ID"), "{error}");
    assert!(world.calls("launchctl", "").is_empty());
    assert!(!world.layout.binary().exists());
}

// Install, stop and roll back

#[test]
fn install_signs_links_and_starts() {
    let world = World::new();
    world.install().unwrap();
    let layout = &world.layout;
    assert_eq!(fs::read_link(layout.link()).unwrap(), layout.binary());
    assert_eq!(
        fs::read(layout.binary()).unwrap(),
        fs::read(world.source()).unwrap()
    );
    let hash = "3472E0CAF2774FBF592BF88B6A5F0727579A42EE";
    let args = &world.calls("codesign", "--force")[0].args;
    let expected = ["--force", "--timestamp=none", "-i", ops::LABEL, "-s", hash];
    assert_eq!(args[..6], expected);

    let plist = fs::read_to_string(layout.plist()).unwrap();
    let plist: String = plist.split_whitespace().collect();
    for entry in [
        format!(
            "<array><string>{}</string><string>run</string></array>",
            layout.binary().display()
        ),
        "<key>ProcessType</key><string>Interactive</string>".into(),
        "<key>KeepAlive</key><true/>".into(),
        "<key>RunAtLoad</key><true/>".into(),
        "<key>ThrottleInterval</key><integer>2</integer>".into(),
        format!(
            "<key>StandardErrorPath</key><string>{}/launchd-panic.log</string>",
            layout.dir().display()
        ),
    ] {
        assert!(plist.contains(&entry), "{entry}\n{plist}");
    }
    // There was no v1, so there is nothing to go back to.
    assert!(!layout.backup().exists());
    let error = world.with(install::rollback_v1).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(world.calls("launchctl", "bootout").is_empty());

    world.with(install::uninstall).unwrap();
    assert!(!layout.binary().exists() && !layout.plist().exists());
    assert!(fs::symlink_metadata(layout.link()).is_err());
    assert!(layout.config().exists());
}
#[test]
fn only_the_studio_runs_the_router() {
    let mut world = World::new();
    world.machine = "MacBook Pro";
    let commands = [
        install::uninstall,
        install::start,
        install::stop,
        install::rollback_v1,
    ];
    let mut errors = vec![world.install().unwrap_err()];
    errors.extend(commands.map(|command| world.with(command).unwrap_err()));
    for error in errors {
        assert!(error.to_string().contains("MacBook Pro"), "{error}");
    }
    assert!(world.calls("launchctl", "").is_empty());
}
#[test]
fn stop_waits_for_launchd_and_for_the_lock() {
    let mut world = World::new();
    world.release_after = Duration::from_millis(80);
    world.install().unwrap();
    world.lingers.store(5, Ordering::SeqCst);
    let (before, started) = (world.calls("launchctl", "print").len(), Instant::now());
    world.with(install::stop).unwrap();
    assert!(world.calls("launchctl", "print").len() > before + 5);
    assert!(started.elapsed() >= world.release_after);
    assert!(world.lock.lock().unwrap().is_none());
    // Nothing is loaded now, so there is nothing to boot out.
    world.with(install::stop).unwrap();
    assert_eq!(world.calls("launchctl", "bootout").len(), 1);

    world.with(install::start).unwrap();
    world.with(install::start).unwrap();
    assert!(world.said().contains("already running"));
}
#[test]
fn a_service_that_does_not_stop_is_not_replaced() {
    assert_eq!(Timing::default().unload, Duration::from_secs(5));
    for (lingers, release_after, blame) in [
        (u32::MAX, Duration::ZERO, "launchd still has"),
        (0, Duration::from_secs(5), "router.lock"),
    ] {
        let mut world = World::new();
        world.release_after = release_after;
        world.lingers.store(lingers, Ordering::SeqCst);
        let (plist, script) = world.install_v1();
        let error = world.install().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains(blame), "{error}");
        assert!(world.calls("launchctl", "bootstrap").is_empty());
        assert!(!world.layout.binary().exists());
        assert_eq!(fs::read_to_string(world.layout.plist()).unwrap(), plist);
        assert_eq!(fs::read_link(world.layout.link()).unwrap(), script);
        assert_eq!(
            names(world.layout.binary().parent().unwrap()),
            [""; 0],
            "the staged binary is left over"
        );
    }
}
#[test]
fn v1_is_backed_up_once_and_comes_back() {
    let world = World::new();
    let (plist, script) = world.install_v1();
    world.install().unwrap();
    let backup = world.layout.backup();
    let saved = || {
        let plist = fs::read_to_string(backup.join("com.omnihid.omnimic.plist")).unwrap();
        (plist, fs::read_link(backup.join("omnimic")).unwrap())
    };
    let v1 = (plist, script);
    assert_eq!(saved(), v1);
    assert_ne!(fs::read_to_string(world.layout.plist()).unwrap(), v1.0);

    // An upgrade of v2 must not back up v2 in its place.
    world.build("newer");
    world.install().unwrap();
    assert_eq!(saved(), v1);
    assert!(
        fs::read_to_string(world.layout.binary())
            .unwrap()
            .contains("# newer")
    );

    let earlier = world.calls.lock().unwrap().len();
    world.with(install::rollback_v1).unwrap();
    assert_eq!(fs::read_to_string(world.layout.plist()).unwrap(), v1.0);
    assert_eq!(fs::read_link(world.layout.link()).unwrap(), v1.1);
    assert!(world.loaded.load(Ordering::SeqCst));
    // Only local tools, so it works without a network.
    for call in &world.calls.lock().unwrap()[earlier..] {
        let (python, capture) = (world.python(), world.capture());
        let local = [
            "/usr/sbin/system_profiler",
            "/bin/launchctl",
            "/usr/bin/plutil",
            python.to_str().unwrap(),
            capture.to_str().unwrap(),
        ];
        assert!(local.contains(&&*call.program), "{call:?}");
    }
    assert!(!world.said().contains("WARNING"), "{}", world.said());

    // Another v1 that is installed later does not replace the first complete backup.
    let other = world.layout.home.join("other/omnimic.py");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "v1").unwrap();
    fs::remove_file(world.layout.link()).unwrap();
    symlink(&other, world.layout.link()).unwrap();
    let other = v1_plist(ops::LABEL, &["/python3", other.to_str().unwrap(), "run"]);
    fs::write(world.layout.plist(), other).unwrap();
    world.install().unwrap();
    assert_eq!(saved(), v1);
    assert!(world.said().contains("keeping the v1 backup"));
}
#[test]
fn an_incomplete_or_foreign_backup_is_replaced_by_v1() {
    let ours = |world: &World| install::plist(&world.layout.binary(), &world.layout.dir()).unwrap();
    type Plist = fn(&World) -> Option<String>;
    let cases: [Plist; 3] = [
        |_| None,
        |_| Some("not a plist".into()),
        |_| Some("v2".into()),
    ];
    for case in cases {
        let world = World::new();
        let (plist, script) = world.install_v1();
        let backup = world.layout.backup();
        fs::create_dir_all(&backup).unwrap();
        symlink(&script, backup.join("omnimic")).unwrap();
        let saved = backup.join("com.omnihid.omnimic.plist");
        if let Some(text) = case(&world) {
            let text = if text == "v2" { ours(&world) } else { text };
            fs::write(&saved, text).unwrap();
        }
        world.install().unwrap();
        assert_eq!(fs::read_to_string(&saved).unwrap(), plist);
        world.with(install::rollback_v1).unwrap();
    }
}
/// Wait for another thread. What it does next must not depend on the time this takes.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}
const WAITING: &str = "waiting for another omnimic command";
#[test]
fn concurrent_installs_run_one_after_the_other() {
    let world = World::new();
    let (plist, script) = world.install_v1();
    let second = world.root.path().join("second-omnimic");
    write_executable(&second, "#!/bin/sh\n# second\n");
    let (reached, paused) = channel();
    let (resume, resumed) = channel();
    *world.pause.lock().unwrap() = Some((reached, resumed));
    thread::scope(|scope| {
        let first = scope.spawn(|| world.install());
        // The first has backed v1 up and is about to stop it.
        paused.recv_timeout(Duration::from_secs(10)).unwrap();
        let before = world.calls.lock().unwrap().len();
        let late = scope.spawn(|| world.with(|ops| install::install(ops, &second, false)));
        eventually("the second install waits", || {
            world.said().contains(WAITING)
        });
        // It has looked at the hardware, but at nothing that the first one is changing.
        let calls = world.calls.lock().unwrap()[before..].to_vec();
        let programs: Vec<_> = calls.iter().map(|c| &*c.program).collect();
        assert_eq!(programs, ["/usr/sbin/system_profiler"]);
        assert!(!late.is_finished() && !world.layout.binary().exists());
        resume.send(()).unwrap();
        first.join().unwrap().unwrap();
        late.join().unwrap().unwrap();
    });
    // Each stopped what was there before it and started its own.
    let steps = world.calls("launchctl", "");
    let steps = steps.iter().map(|c| &*c.args[0]).filter(|a| *a != "print");
    let steps: Vec<_> = steps.collect();
    assert_eq!(steps, ["bootout", "bootstrap", "bootout", "bootstrap"]);
    assert_eq!(
        fs::read(world.layout.binary()).unwrap(),
        fs::read(&second).unwrap()
    );
    let backup = world.layout.backup();
    let saved = fs::read_to_string(backup.join("com.omnihid.omnimic.plist"));
    assert_eq!(saved.unwrap(), plist);
    assert_eq!(fs::read_link(backup.join("omnimic")).unwrap(), script);
}
#[test]
fn every_lifecycle_command_takes_the_operation_lock() {
    type Command = fn(&Ops<'_>) -> io::Result<()>;
    let commands: [Command; 4] = [
        install::stop,
        install::start,
        install::rollback_v1,
        install::uninstall,
    ];
    for command in commands {
        let world = World::new();
        thread::scope(|scope| {
            // Owned by this closure, so that a failed assertion releases it.
            let lock = File::create(world.layout.operation_lock()).unwrap();
            lock.try_lock().unwrap();
            let waiting = scope.spawn(|| world.with(command));
            eventually("the command waits", || world.said().contains(WAITING));
            assert!(world.calls("launchctl", "").is_empty());
            lock.unlock().unwrap();
            // Whether it succeeds without an installation differs.
            let _ = waiting.join().unwrap();
        });
    }
}
#[test]
fn rollback_refuses_a_backup_that_cannot_run() {
    type Break = fn(&World, &Path);
    fn arguments(world: &World, label: &str, args: &[&str]) {
        let saved = world.layout.backup().join("com.omnihid.omnimic.plist");
        fs::write(saved, v1_plist(label, args)).unwrap();
    }
    /// Valid `ProgramArguments`, but launchd would run `program`.
    fn program(world: &World, program: &str) {
        let saved = world.layout.backup().join("com.omnihid.omnimic.plist");
        let plist = fs::read_to_string(&saved).unwrap();
        let end = "</dict></plist>";
        assert!(plist.contains(end));
        let with = format!("<key>Program</key>{program}{end}");
        fs::write(saved, plist.replace(end, &with)).unwrap();
    }
    let cases: [(&str, Break); 19] = [
        ("no audio library", |w, _| {
            write_executable(
                &w.capture(),
                "#!/bin/sh\necho no audio library >&2; exit 1\n",
            );
        }),
        ("omnimic-capture", |w, _| {
            write_executable(&w.capture(), "#!/nonexistent/interpreter\n");
        }),
        ("has the Program", |w, _| {
            program(w, "<string>/usr/bin/true</string>");
        }),
        ("has the Program", |w, _| program(w, "<string></string>")),
        ("has the Program", |w, _| program(w, "<integer>1</integer>")),
        ("has the Program", |w, _| program(w, "<array/>")),
        // Equal as a `Path`, but not to launchd, which fails with ENOTDIR.
        ("has the Program", |w, _| {
            program(w, &format!("<string>{}/.</string>", w.python().display()));
        }),
        // The key without any value.
        ("is unreadable", |w, _| program(w, "")),
        ("omnimic-capture", |w, _| {
            fs::remove_file(w.capture()).unwrap();
        }),
        ("omnimic-capture is not executable", |w, _| {
            fs::set_permissions(w.capture(), Permissions::from_mode(0o644)).unwrap();
        }),
        ("python3", |w, _| fs::remove_file(w.python()).unwrap()),
        ("python3 is not executable", |w, _| {
            fs::set_permissions(w.python(), Permissions::from_mode(0o644)).unwrap();
        }),
        ("python3", |w, _| {
            write_executable(&w.python(), "#!/bin/sh\necho no module >&2; exit 1\n");
        }),
        ("is not v1", |w, _| {
            write_executable(&w.python(), "#!/bin/sh\necho hello\n");
        }),
        ("does not start v1", |w, script| {
            let python = w.python();
            let args = [python.to_str().unwrap(), script.to_str().unwrap(), "status"];
            arguments(w, ops::LABEL, &args);
        }),
        ("does not start v1", |w, script| {
            arguments(w, ops::LABEL, &["python3", script.to_str().unwrap(), "run"]);
        }),
        ("has the label", |w, script| {
            let python = w.python();
            let args = [python.to_str().unwrap(), script.to_str().unwrap(), "run"];
            arguments(w, "com.example.other", &args);
        }),
        ("the saved symlink names", |w, _| {
            let python = w.python();
            let args = [python.to_str().unwrap(), "/elsewhere/omnimic.py", "run"];
            arguments(w, ops::LABEL, &args);
        }),
        ("is not v1's LaunchAgent", |w, _| {
            let v2 = install::plist(&w.layout.binary(), &w.layout.dir()).unwrap();
            let saved = w.layout.backup().join("com.omnihid.omnimic.plist");
            fs::write(saved, v2).unwrap();
        }),
    ];
    for (complaint, damage) in cases {
        let world = World::new();
        let (_, script) = world.install_v1();
        world.install().unwrap();
        damage(&world, &script);
        let bootouts = world.calls("launchctl", "bootout").len();
        let before = fs::read(world.layout.plist()).unwrap();
        let error = world.with(install::rollback_v1).unwrap_err().to_string();
        assert!(error.contains(complaint), "{complaint}: {error}");
        assert_eq!(world.calls("launchctl", "bootout").len(), bootouts);
        assert_eq!(fs::read(world.layout.plist()).unwrap(), before);
        let link = fs::read_link(world.layout.link()).unwrap();
        assert_eq!(link, world.layout.binary());
    }
}
#[test]
fn rollback_accepts_a_program_that_is_the_interpreter() {
    let world = World::new();
    let (plist, _) = world.install_v1();
    let python = world.python();
    let program = format!(
        "<dict><key>Program</key><string>{}</string>",
        python.display()
    );
    let plist = plist.replace("<dict>", &program);
    fs::write(world.layout.plist(), &plist).unwrap();
    world.install().unwrap();
    let earlier = world.calls.lock().unwrap().len();
    world.with(install::rollback_v1).unwrap();
    assert_eq!(fs::read_to_string(world.layout.plist()).unwrap(), plist);

    let calls = world.calls.lock().unwrap()[earlier..].to_vec();
    let position = |wanted: &dyn Fn(&Call) -> bool| calls.iter().position(wanted).unwrap();
    // It checks the bytes that it restores, not whatever the path names by then.
    let checked = &calls[position(&|c| c.program == "/usr/bin/plutil")];
    assert_eq!(checked.args, ["-convert", "json", "-o", "-", "-"]);
    assert_eq!(checked.stdin, Input::Bytes(plist.into_bytes()));
    let listed = position(&|c| c.args == ["--list-devices"]);
    assert!(listed < position(&|c| c.args[0] == "bootout"));
}
#[test]
fn a_process_reads_its_input_from_memory() {
    // More than a pipe holds.
    let text = "omnimic\n".repeat(100_000);
    let call = |program: &str, args: &[&str], timeout| Call {
        stdin: Input::Bytes(text.clone().into_bytes()),
        timeout,
        ..Call::new(program, args.iter().copied())
    };
    let patient = Duration::from_secs(20);
    let echoed = ops::System.run(&call("/bin/cat", &[], patient)).unwrap();
    assert!(echoed.ok() && echoed.stdout == text);
    // One that ignores its input still decides the result, or runs into its deadline.
    let ignored = ops::System.run(&call("/usr/bin/false", &[], patient));
    assert_eq!(ignored.unwrap().code, Some(1));
    let stuck = ops::System.run(&call("/bin/sleep", &["20"], Duration::from_millis(50)));
    assert_eq!(stuck.unwrap_err().kind(), io::ErrorKind::TimedOut);
}
#[test]
fn rollback_succeeds_only_once_v1_itself_answers() {
    for status in [
        V2_STATUS,
        "{}",
        r#"{"error":"unknown command"}"#,
        r#"{"slot":null,"muted":false}"#,
    ] {
        let mut world = World::new();
        world.install_v1();
        world.install().unwrap();
        world.v1_status = status;
        world.ready = Duration::from_millis(50);
        let error = world.with(install::rollback_v1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert!(error.to_string().contains("no answer from v1"), "{error}");
        assert!(!world.said().contains("v1 is running again"));
    }
}
#[test]
fn install_warns_if_v1_could_not_come_back() {
    let world = World::new();
    world.install_v1();
    fs::remove_file(world.capture()).unwrap();
    world.install().unwrap();
    let said = world.said();
    assert!(
        said.contains("WARNING: rollback-v1 will not work"),
        "{said}"
    );
}
#[test]
fn rollback_refuses_before_stopping_v2_if_v1_is_gone() {
    let world = World::new();
    let (_, script) = world.install_v1();
    world.install().unwrap();
    fs::remove_file(script).unwrap();
    let bootouts = world.calls("launchctl", "bootout").len();
    let error = world.with(install::rollback_v1).unwrap_err().to_string();
    assert!(error.contains("omnimic.py"), "{error}");
    assert_eq!(world.calls("launchctl", "bootout").len(), bootouts);
    assert_eq!(
        fs::read_link(world.layout.link()).unwrap(),
        world.layout.binary()
    );
}

// Selftest

fn probe(authorization: &str, level: f64) -> Probe {
    let authorized = authorization == "authorized";
    Probe {
        ok: authorized,
        authorization: authorization.into(),
        rms: level,
        peak: level * std::f64::consts::SQRT_2,
        samples: if authorized { 48_000 } else { 0 },
        error: (!authorized).then(|| "microphone authorization".into()),
    }
}
/// What a remote plays and records, given its name and whether the tone goes to it.
struct Fake {
    active: String,
    refuses: Option<&'static str>,
    rendered: fn(&str, bool) -> f64,
    recorded: fn(&str, bool) -> Probe,
}
impl Fake {
    fn each<T>(&self, get: impl Fn(&str, bool) -> T) -> BTreeMap<String, io::Result<T>> {
        let one = |host: &str| (host.to_owned(), Ok(get(host, host == self.active)));
        HOSTS.into_iter().map(one).collect()
    }
}
impl Stage for Fake {
    fn activate(&mut self, name: &str) -> io::Result<()> {
        self.active = name.into();
        if self.refuses == Some(name) {
            return Err(io::Error::other("no route"));
        }
        Ok(())
    }
    fn rendered(&mut self) -> BTreeMap<String, io::Result<f64>> {
        self.each(self.rendered)
    }
    fn recorded(&mut self) -> BTreeMap<String, io::Result<Probe>> {
        self.each(self.recorded)
    }
}
fn level(_: &str, active: bool) -> f64 {
    if active { 0.177 } else { 0. }
}
fn heard(host: &str, active: bool) -> Probe {
    probe("authorized", level(host, active))
}
fn denied(_: &str, _: bool) -> Probe {
    probe("denied", 0.)
}
#[test]
fn selftest_exit_codes() {
    type Rendered = fn(&str, bool) -> f64;
    type Recorded = fn(&str, bool) -> Probe;
    let vana_denied: Recorded = |host, active| match host {
        "vana" => denied(host, active),
        _ => heard(host, active),
    };
    let leaks: Rendered = |_, active| if active { 0.177 } else { 0.001 };
    let quiet: Rendered = |_, active| if active { 0.139 } else { 0. };
    let loud: Rendered = |_, active| if active { 0.211 } else { 0. };
    let silent: Recorded = |_, _| probe("authorized", 0.);
    let loops_back: Recorded = |_, _| probe("authorized", 0.177);
    let cases: [(&str, u8, Option<&'static str>, Rendered, Recorded); 11] = [
        ("both tiers pass", 0, None, level, heard),
        ("denied everywhere", 2, None, level, denied),
        ("denied on one remote", 2, None, level, vana_denied),
        ("not asked yet", 2, None, level, |_, _| {
            probe("not_determined", 0.)
        }),
        ("inactive remote leaks", 1, None, leaks, heard),
        ("too quiet", 1, None, quiet, heard),
        ("too loud", 1, None, loud, heard),
        ("a denial hides no leak", 1, None, leaks, denied),
        ("silent despite access", 1, None, level, silent),
        ("loopback leaks", 1, None, level, loops_back),
        ("cannot route", 1, Some("vana"), level, denied),
    ];
    let hosts = HOSTS.map(String::from);
    for (what, code, refuses, rendered, recorded) in cases {
        let mut stage = Fake {
            active: String::new(),
            refuses,
            rendered,
            recorded,
        };
        let said = Mutex::new(String::new());
        let say = |line: &str| *said.lock().unwrap() += &format!("{line}\n");
        let outcome = selftest::judge(&mut stage, &hosts, &say);
        let said = said.into_inner().unwrap();
        assert_eq!(outcome as u8, code, "{what}\n{said}");
        assert_eq!(said.contains(TCC_ZEROED), code == 2, "{what}\n{said}");
        assert_eq!(said.contains("FAIL"), code == 1, "{what}\n{said}");
    }
    let mut stage = Fake {
        active: String::new(),
        refuses: None,
        rendered: level,
        recorded: heard,
    };
    let nothing = selftest::judge(&mut stage, &[], &|_| {});
    assert_eq!(nothing, Outcome::Failed, "nothing was tested");
    let help = selftest::tcc_help("vana", "denied");
    assert!(help.contains("Privacy & Security > Microphone"), "{help}");
}
/// Reaching a remote's sink at all would be a mistake in these tests.
fn unreachable() -> Wiring {
    Wiring {
        launch: Arc::new(|alias| panic!("connected to {alias}")),
        discover: Arc::new(|_| Ok(Vec::new())),
    }
}
#[test]
fn selftest_needs_the_router_stopped_and_equal_versions() {
    let world = World::new();
    let run = || {
        world
            .with(|ops| selftest::selftest(ops, Config::default(), unreachable(), Arc::new(|_| {})))
    };
    world.hold_lock();
    let error = run().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(error.to_string().contains("omnimic stop"), "{error}");
    assert!(world.calls("ssh", "").is_empty());

    world.lock.lock().unwrap().take();
    // Nothing is deployed yet.
    assert_eq!(run().unwrap(), Outcome::Failed);
    let said = world.said();
    assert!(said.contains("ok   DSP contract"), "{said}");
    assert!(said.contains("Run omnimic deploy"), "{said}");
}

// Diag

#[test]
fn diag_fails_a_cdhash_only_signature_with_a_way_out() {
    let mut world = World::new();
    world.install().unwrap();
    world
        .with(|ops| deploy::deploy(ops, &Config::default(), &world.source(), false))
        .unwrap();
    let verdicts = |world: &World| {
        let checks =
            world.with(|ops| diag::diagnose(ops, &world.source(), MicAuthorization::Authorized));
        let find = |name: &str| {
            let check = checks.iter().find(|c| c.name == name);
            check.unwrap_or_else(|| panic!("no {name}")).clone()
        };
        for check in &checks {
            assert_eq!(check.next.is_none(), check.verdict == diag::Verdict::Ok);
        }
        [
            "config",
            "embedded Info.plist",
            "code signature",
            "control socket",
            "ska binary",
            "vana BlackHole 2ch",
        ]
        .map(find)
    };
    for check in verdicts(&world) {
        assert_eq!(check.verdict, diag::Verdict::Ok, "{check}");
    }
    world.requirement = CDHASH;
    fs::write(world.root.path().join("ska/runs-old"), "").unwrap();
    fs::write(world.root.path().join("vana/no-device"), "").unwrap();
    let [_, _, signature, _, ska, vana] = verdicts(&world);
    for check in [&signature, &ska, &vana] {
        assert_eq!(check.verdict, diag::Verdict::Fail, "{check}");
    }
    assert!(signature.detail.contains("cdhash"), "{signature}");
    assert!(!world.with(|ops| diag::report(ops, &[signature])));
}
