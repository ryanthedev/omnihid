//! What the operator commands share: injected processes, paths and time limits.
use crate::audio::tcc::{Requirement, parse_requirement};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const LABEL: &str = "com.omnihid.omnimic";
/// Printed by `omnimic --version`. The part after `+` identifies the sources, so that two
/// builds of the same release can be told apart.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("OMNIMIC_SOURCE_ID"));
const SHORT: Duration = Duration::from_secs(20);

/// What a process reads from its standard input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Input {
    #[default]
    Empty,
    File(PathBuf),
    Bytes(Vec<u8>),
}
/// One external process, always with a deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Input,
    pub timeout: Duration,
}
impl Call {
    pub fn new<S: Into<String>>(program: &str, args: impl IntoIterator<Item = S>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            stdin: Input::Empty,
            timeout: SHORT,
        }
    }
    /// Run `command` in the login shell of `alias`. Never waits for a password.
    pub fn ssh(alias: &str, command: String, timeout: Duration) -> Self {
        let options = [
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=6",
            "-oServerAliveInterval=5",
            "-oServerAliveCountMax=2",
            "-oControlPath=none",
            alias,
        ];
        let args = options.into_iter().map(String::from).chain([command]);
        Self {
            timeout,
            ..Self::new("/usr/bin/ssh", args)
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    /// `None` when a signal ended the process.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}
impl Reply {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    /// Exit status and whatever the process said, for an error message.
    pub fn explain(&self) -> String {
        let status = self.code.map_or("a signal".into(), |c| format!("exit {c}"));
        let said = [self.stderr.trim(), self.stdout.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        if said.is_empty() {
            status
        } else {
            format!("{status}: {said}")
        }
    }
}
pub trait Runner: Sync {
    /// Fails if the process cannot run or exceeds its deadline. Any exit status is a reply.
    fn run(&self, call: &Call) -> io::Result<Reply>;
}

/// Runs real processes.
pub struct System;
impl Runner for System {
    fn run(&self, call: &Call) -> io::Result<Reply> {
        let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", call.program));
        let stdin = match &call.stdin {
            Input::Empty => Stdio::null(),
            Input::File(path) => Stdio::from(File::open(path)?),
            Input::Bytes(_) => Stdio::piped(),
        };
        let mut child = Command::new(&call.program)
            .args(&call.args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(named)?;
        let missing = || io::Error::other("process pipe is missing");
        let stdout = collect(child.stdout.take().ok_or_else(missing)?);
        let stderr = collect(child.stderr.take().ok_or_else(missing)?);
        let feeder = match &call.stdin {
            Input::Bytes(bytes) => {
                let pipe = child.stdin.take().ok_or_else(missing)?;
                Some(feed(pipe, bytes.clone()))
            }
            Input::Empty | Input::File(_) => None,
        };
        let deadline = Instant::now() + call.timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                // Fails only if it has just exited.
                let _ = child.kill();
                child.wait()?;
                return Err(named(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no result within {:?}", call.timeout),
                )));
            }
            thread::sleep(Duration::from_millis(5));
        };
        if let Some(feeder) = feeder {
            feeder.join().expect("pipe writer panicked")?;
        }
        let text = |reader: thread::JoinHandle<io::Result<Vec<u8>>>| {
            let bytes = reader.join().expect("pipe reader panicked")?;
            io::Result::Ok(String::from_utf8_lossy(&bytes).into_owned())
        };
        Ok(Reply {
            code: status.code(),
            stdout: text(stdout)?,
            stderr: text(stderr)?,
        })
    }
}
/// Write on a thread, so that a process that does not read cannot outlast its deadline.
fn feed(
    mut pipe: impl Write + Send + 'static,
    bytes: Vec<u8>,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || match pipe.write_all(&bytes) {
        // It exited without reading everything. Its exit status says whether that is a failure.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    })
}
fn collect(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// Everything that the commands touch on this Mac.
#[derive(Debug, Clone)]
pub struct Layout {
    pub home: PathBuf,
    pub uid: u32,
}
impl Layout {
    pub fn dir(&self) -> PathBuf {
        self.home.join(".config/omnimic")
    }
    pub fn config(&self) -> PathBuf {
        self.dir().join("config.json")
    }
    pub fn socket(&self) -> PathBuf {
        self.dir().join("control.sock")
    }
    pub fn router_lock(&self) -> PathBuf {
        self.dir().join("router.lock")
    }
    /// Held by a command while it changes the installation. Never removed, or two commands
    /// could each lock their own file.
    pub fn operation_lock(&self) -> PathBuf {
        self.dir().join("operation.lock")
    }
    pub fn backup(&self) -> PathBuf {
        self.dir().join("v1-backup")
    }
    /// The signed binary that launchd runs.
    pub fn binary(&self) -> PathBuf {
        self.home.join(".local/libexec/omnimic/omnimic")
    }
    /// What the shell finds.
    pub fn link(&self) -> PathBuf {
        self.home.join(".local/bin/omnimic")
    }
    pub fn plist(&self) -> PathBuf {
        self.home
            .join(format!("Library/LaunchAgents/{LABEL}.plist"))
    }
    pub fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }
    pub fn service(&self) -> String {
        format!("{}/{LABEL}", self.domain())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub poll: Duration,
    /// For launchd to forget the service and for the router to release its lock.
    pub unload: Duration,
    /// For a new router to answer on its socket.
    pub ready: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(50),
            unload: Duration::from_secs(5),
            ready: Duration::from_secs(5),
        }
    }
}

/// The context of one operator command.
pub struct Ops<'a> {
    pub runner: &'a dyn Runner,
    pub layout: &'a Layout,
    pub timing: Timing,
    /// Progress and warnings for the operator.
    pub say: &'a (dyn Fn(&str) + Sync),
}
impl Ops<'_> {
    pub fn say(&self, message: impl AsRef<str>) {
        (self.say)(message.as_ref());
    }
    /// Run a process that must succeed.
    pub fn check(&self, call: &Call) -> io::Result<Reply> {
        let reply = self.runner.run(call)?;
        if reply.ok() {
            return Ok(reply);
        }
        let what = [&call.program]
            .into_iter()
            .chain(call.args.first())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        Err(io::Error::other(format!(
            "{what} failed: {}",
            reply.explain()
        )))
    }
    /// The designated requirement, by which TCC recognizes a rebuilt binary.
    pub fn requirement(&self, binary: &Path) -> io::Result<Requirement> {
        let args = ["-d", "-r-", utf8(binary)?];
        let reply = self.runner.run(&Call::new("/usr/bin/codesign", args))?;
        parse_requirement(&format!("{}\n{}", reply.stdout, reply.stderr)).ok_or_else(|| {
            io::Error::other(format!("codesign -d -r- is unclear: {}", reply.explain()))
        })
    }
    pub fn version(&self, binary: &Path) -> io::Result<String> {
        let reply = self.check(&Call::new(utf8(binary)?, ["--version"]))?;
        Ok(reply.stdout.trim().to_owned())
    }
    /// Copy `source` into `dir` and sign the copy. The result is removed unless persisted,
    /// and nothing that is in use is ever modified.
    pub fn stage(
        &self,
        source: &Path,
        dir: &Path,
        allow_adhoc: bool,
    ) -> io::Result<tempfile::TempPath> {
        let identity = self.identity(allow_adhoc)?;
        let staged = tempfile::Builder::new()
            .prefix(".omnimic.")
            .tempfile_in(dir)?
            .into_temp_path();
        fs::copy(source, &staged)?;
        fs::set_permissions(&staged, Permissions::from_mode(0o755))?;
        self.sign(&staged, identity)?;
        File::open(&staged)?.sync_all()?;
        Ok(staged)
    }
    /// The Developer ID to sign with. `None` is an ad-hoc signature, which only an explicit
    /// `allow_adhoc` permits, and only when there is no Developer ID.
    pub fn identity(&self, allow_adhoc: bool) -> io::Result<Option<Identity>> {
        self.identity_for(allow_adhoc, None)
    }
    /// Like [`Ops::identity`], requiring a Developer ID whose name contains `team_id` when set.
    pub fn identity_for(
        &self,
        allow_adhoc: bool,
        team_id: Option<&str>,
    ) -> io::Result<Option<Identity>> {
        let args = ["find-identity", "-v", "-p", "codesigning"];
        let listed = self.check(&Call::new("/usr/bin/security", args))?.stdout;
        let found = match team_id {
            Some(team) => developer_id_for_team(&listed, team),
            None => developer_id(&listed),
        };
        if found.is_none() && !allow_adhoc {
            let detail = match team_id {
                Some(team) => format!(
                    "no valid \"Developer ID Application\" identity for team {team} in the keychain"
                ),
                None => "no valid \"Developer ID Application\" identity in the keychain, so macOS \
                         would forget microphone access at every build"
                    .to_owned(),
            };
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{detail}. Add the certificate with its private key and check \
                     `security find-identity -v -p codesigning`. To accept ad-hoc signing instead, \
                     pass --allow-adhoc"
                ),
            ));
        }
        Ok(found)
    }
    fn sign(&self, binary: &Path, identity: Option<Identity>) -> io::Result<()> {
        let path = utf8(binary)?;
        let signer = match &identity {
            Some(Identity { hash, name }) => {
                self.say(format!("signing as {name}"));
                hash
            }
            None => {
                self.say(
                    "WARNING: --allow-adhoc: signing without a Developer ID. macOS ties \
                     microphone access to this exact build and will ask again after the next one.",
                );
                "-"
            }
        };
        let args = ["--force", "--timestamp=none", "-i", LABEL, "-s", signer];
        let args = args.into_iter().chain([path]);
        let reply = self.runner.run(&Call {
            // The keychain may ask for permission to use the key.
            timeout: Duration::from_secs(60),
            ..Call::new("/usr/bin/codesign", args)
        })?;
        if !reply.ok() {
            return Err(io::Error::other(format!(
                "codesign failed: {}. If the keychain is locked, as it is over SSH, run \
                 `security unlock-keychain` and try again",
                reply.explain()
            )));
        }
        let verify = ["--verify", "--strict", path];
        self.check(&Call::new("/usr/bin/codesign", verify))?;
        match (self.requirement(binary)?, identity) {
            (Requirement::Stable(_), _) | (Requirement::CdhashOnly, None) => Ok(()),
            (other, _) => Err(io::Error::other(format!(
                "the signature is not bound to the Developer ID: {other:?}"
            ))),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// Unambiguous even while an old and a renewed certificate share their name.
    pub hash: String,
    pub name: String,
}
/// The first Developer ID in the output of `security find-identity`.
pub fn developer_id(listed: &str) -> Option<Identity> {
    developer_id_matching(listed, |_| true)
}
/// The first Developer ID matching `team_id` (e.g. `"L766335HP7"`).
pub fn developer_id_for_team(listed: &str, team_id: &str) -> Option<Identity> {
    let needle = format!("({team_id})");
    developer_id_matching(listed, |name| name.contains(&needle))
}
fn developer_id_matching(listed: &str, pred: impl Fn(&str) -> bool) -> Option<Identity> {
    listed.lines().find_map(|line| {
        let (head, name) = line.trim().strip_suffix('"')?.split_once('"')?;
        let hash = head.split_whitespace().last()?;
        (name.starts_with("Developer ID Application: ")
            && pred(name)
            && hash.len() == 40
            && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Identity {
            hash: hash.into(),
            name: name.into(),
        })
    })
}
/// Locate the cargo workspace root from a binary inside `target/`.
pub fn workspace_root(running: &Path) -> Option<PathBuf> {
    running
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|n| n == "target"))
        .and_then(Path::parent)
        .filter(|root| root.join("Cargo.toml").exists())
        .map(PathBuf::from)
}
pub fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other(format!("{} is not UTF-8", path.display())))
}
/// Quote one word for a POSIX shell.
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}
/// A configured remote path as a shell word. Only a leading `~/` is expanded.
pub fn remote_path(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", quote(rest)),
        None => quote(path),
    }
}

/// The release binary to ship: rebuilt when this one runs from a cargo workspace, and
/// otherwise the running binary itself.
pub fn release_binary(ops: &Ops<'_>, running: &Path) -> io::Result<PathBuf> {
    let workspace = running
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|n| n == "target"))
        .and_then(Path::parent)
        .filter(|root| root.join("Cargo.toml").exists());
    let Some(root) = workspace else {
        if cfg!(debug_assertions) {
            return Err(io::Error::other(
                "refusing to ship a debug build. Run this from the workspace or a release build",
            ));
        }
        return Ok(running.into());
    };
    ops.say(format!("building a release in {}", root.display()));
    let manifest = root.join("Cargo.toml");
    let args = ["build", "--release", "--locked", "--package", "omnimic"];
    let args = args
        .into_iter()
        .chain(["--manifest-path", utf8(&manifest)?]);
    // Name the output, as cargo's environment may move it.
    let target = root.join("target");
    let args = args.chain(["--target-dir", utf8(&target)?]);
    ops.check(&Call {
        timeout: Duration::from_secs(900),
        ..Call::new("cargo", args)
    })?;
    Ok(target.join("release/omnimic"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_have_deadlines_input_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        fs::write(&input, "hello").unwrap();
        let mut call = Call::new("/bin/sh", ["-c", "cat; echo oops >&2; exit 3"]);
        call.stdin = Input::File(input);
        let reply = System.run(&call).unwrap();
        assert_eq!((reply.code, &*reply.stdout), (Some(3), "hello"));
        assert_eq!(reply.explain(), "exit 3: oops; hello");
        let mut call = Call::new("/bin/sleep", ["30"]);
        call.timeout = Duration::from_millis(50);
        let error = System.run(&call).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
    #[test]
    fn only_a_developer_id_is_a_developer_id() {
        let others = "  1) 90DCCA24BBD1B0443E92825E8CA948E35D9CD689 \"thegrid-dev\"\n  \
             2) B2748DA4448D419E10F4B9AB576415247EA31110 \"Apple Development: A (X)\"\n";
        assert_eq!(developer_id(&format!("{others}  2 valid")), None);
        let hash = "3472E0CAF2774FBF592BF88B6A5F0727579A42EE";
        let name = "Developer ID Application: A B (L766335HP7)";
        let found = developer_id(&format!("{others}  3) {hash} \"{name}\"\n")).unwrap();
        assert_eq!((&*found.hash, &*found.name), (hash, name));
    }
    #[test]
    fn identity_for_team_never_falls_back_to_unrelated_developer_id() {
        struct Listed(String);
        impl Runner for Listed {
            fn run(&self, _: &Call) -> io::Result<Reply> {
                Ok(Reply {
                    code: Some(0),
                    stdout: self.0.clone(),
                    stderr: String::new(),
                })
            }
        }
        let other = "  1) 3472E0CAF2774FBF592BF88B6A5F0727579A42EE \"Developer ID Application: Other (OTHERTEAM1)\"\n";
        let runner = Listed(other.into());
        let layout = Layout {
            home: PathBuf::from("/tmp"),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let err = ops.identity_for(false, Some("L766335HP7")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("L766335HP7"), "{err}");
        // With allow_adhoc, returns None rather than silently selecting OTHERTEAM1.
        assert_eq!(ops.identity_for(true, Some("L766335HP7")).unwrap(), None);
    }
    #[test]
    fn remote_paths_are_single_words() {
        let home = "\"$HOME\"/'.local/bin/omnimic'";
        assert_eq!(remote_path("~/.local/bin/omnimic"), home);
        assert_eq!(remote_path("/a b/$(x)'y"), r"'/a b/$(x)'\''y'");
    }
}
