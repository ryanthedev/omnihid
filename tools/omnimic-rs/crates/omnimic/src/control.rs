use crate::{
    chords,
    config::{Config, LocalMode},
    log_tail::{Followed, Line},
    router::Live,
    slot_fsm::{SlotFsm, SlotState},
    state::{self, Routing},
    transport::{Log, lock},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub fn bind(path: &Path) -> io::Result<UnixListener> {
    let server = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(server)
}
/// Each side waits this long for the other.
const PATIENCE: Duration = Duration::from_secs(3);
/// The caller sets the timeout, and does so early: macOS refuses to set one with `EINVAL`
/// once the peer has closed, even while its message still waits to be read.
fn read_line(stream: &UnixStream) -> io::Result<String> {
    let mut line = String::new();
    BufReader::new(stream.take(65536)).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing newline or oversized message",
        ));
    }
    Ok(line)
}
pub fn request(path: &Path, cmd: &str) -> io::Result<Value> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_read_timeout(Some(PATIENCE))?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    let mut stream = UnixStream::from(std::os::fd::OwnedFd::from(socket));
    writeln!(stream, "{cmd}")?;
    Ok(serde_json::from_str(&read_line(&stream)?)?)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    #[serde(alias = "command")]
    cmd: String,
    #[serde(default, deserialize_with = "target")]
    target: Option<String>,
}
fn target<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Target {
        Name(String),
        Id(u8),
    }
    match Target::deserialize(input)? {
        Target::Name(name) => Ok(Some(name)),
        Target::Id(n @ 0..=3) => Ok(Some(n.to_string())),
        Target::Id(_) => Err(serde::de::Error::custom("slot outside 0..3")),
    }
}
impl Command {
    fn parse(line: &str) -> Result<Self, String> {
        if line.starts_with('{') {
            return serde_json::from_str(line).map_err(|e| e.to_string());
        }
        let (cmd, target) = match line.split_once(' ') {
            Some((c, t)) => (c, Some(t.into())),
            None => (line, None),
        };
        Ok(Self {
            cmd: cmd.into(),
            target,
        })
    }
}

/// A change of the route or the mute, whoever asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Pin(u8),
    Follow,
    Mute,
    Unmute,
    ToggleMute,
}
/// Who caused a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Keyboard,
    Control,
}
impl Origin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Keyboard => "keyboard",
            Self::Control => "control",
        }
    }
}

pub struct Control {
    config: Config,
    state_path: PathBuf,
    boot: String,
    fsm: SlotFsm,
    /// Why the slot log cannot be followed.
    untracked: Option<String>,
    /// What `routing` was or will be told, together with the slot.
    locked: Option<u8>,
    muted: bool,
    pub routing: Arc<Routing>,
    live: Option<Arc<Live>>,
    /// For the log, which must not be written while others wait for this.
    notes: Vec<String>,
    /// Pins, follows and mutes so far. The log numbers them, or it would take a second
    /// equal one for a repetition and leave it out.
    changes: u64,
}
impl Control {
    pub fn new(config: Config, state_path: PathBuf) -> io::Result<Self> {
        let boot = state::boot_id()?;
        let muted = state::restore(&state_path, &boot, config.privacy.reboot_mute_policy)?;
        state::save(&state_path, &boot, muted)?;
        Ok(Self {
            config,
            state_path,
            boot,
            fsm: SlotFsm::default(),
            untracked: None,
            locked: None,
            muted,
            routing: Arc::new(Routing::new(muted)),
            live: None,
            notes: Vec::new(),
            changes: 0,
        })
    }
    /// Report this telemetry in `status`.
    pub fn attach(&mut self, live: Arc<Live>) {
        self.live = Some(live);
    }
    /// What happened since the last call, for the log.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
    pub fn feed(&mut self, line: &str, now: Instant) {
        let line = Line {
            text: line.into(),
            new: true,
        };
        self.observe(&[line], now);
    }
    /// Route according to what the slot log said. While it cannot be followed, close the
    /// automatic route until a later line names the slot again. Returns a message whenever
    /// tracking is lost or restored.
    pub fn follow(&mut self, log: Followed, now: Instant) -> Option<String> {
        let changed = self.untracked != log.trouble;
        self.untracked = log.trouble;
        self.observe(&log.lines, now);
        changed.then(|| match &self.untracked {
            Some(reason) => format!("cannot follow the slot log: {reason}"),
            None => "following the slot log".into(),
        })
    }
    /// Publish only the outcome of `lines`, never a slot that they already moved on from.
    fn observe(&mut self, lines: &[Line], now: Instant) {
        // Whether the slot changed while the route followed it, if only for a moment.
        let mut interrupted = false;
        for line in lines {
            if let Some(action) = chords::parse(&line.text) {
                if line.new
                    && let Err(e) = self.act(action, Origin::Keyboard)
                {
                    self.notes.push(format!("keyboard: {action:?} failed: {e}"));
                }
                continue;
            }
            let state = self.fsm.state;
            self.fsm.feed(&line.text, now);
            interrupted |= self.locked.is_none() && self.fsm.state != state;
        }
        if self.untracked.is_some() {
            self.fsm.lose_track();
        }
        self.publish(interrupted);
    }
    /// Change the intended route. The caller publishes it, but a mute takes effect at once,
    /// because saving it may take a while.
    fn act(&mut self, action: Action, origin: Origin) -> Result<(), String> {
        let before = (self.locked, self.muted);
        let result = self.intend(action);
        let by = origin.as_str();
        if self.locked != before.0 {
            let what = match self.locked {
                Some(id) => format!("pinned to {}", self.slot_text(id)),
                None => "following the keyboard".into(),
            };
            self.note_change(&format!("{what}, by {by}"));
        }
        if self.muted != before.1 {
            let what = if self.muted { "muted" } else { "unmuted" };
            self.note_change(&format!("{what}, by {by}"));
        }
        result
    }
    fn intend(&mut self, action: Action) -> Result<(), String> {
        let muted = match action {
            Action::Pin(id) => {
                if !self.config.slots.contains_key(&id.to_string()) {
                    return Err(format!("slot {id} is not in the config"));
                }
                self.locked = Some(id);
                return Ok(());
            }
            Action::Follow => {
                self.locked = None;
                return Ok(());
            }
            Action::Mute => true,
            Action::Unmute => false,
            Action::ToggleMute => !self.muted,
        };
        if muted {
            self.muted = true;
            self.publish(false);
        }
        state::save(&self.state_path, &self.boot, muted).map_err(|e| e.to_string())?;
        self.muted = muted;
        Ok(())
    }
    fn note_change(&mut self, what: &str) {
        self.changes += 1;
        self.notes
            .push(format!("microphone change {}: {what}", self.changes));
    }
    fn slot_text(&self, id: u8) -> String {
        match self.config.slots.get(&id.to_string()) {
            Some(slot) => format!("{} (slot {id})", slot.name),
            None => format!("slot {id}"),
        }
    }
    /// `interrupted` ends the generation of a route that follows the slot, even if it leads
    /// to the same slot again.
    fn publish(&self, interrupted: bool) {
        let slot = match self.fsm.state {
            SlotState::Active(id) => Some(id),
            _ => None,
        };
        let follows = self.locked.is_none() && slot.is_some() && !self.muted;
        // This microphone is heard whenever it is not muted, also without any target.
        let local = self.config.privacy.local_mode == LocalMode::Always
            && self.routing.load().muted != self.muted;
        let interrupted = (interrupted && follows) || local;
        self.routing
            .publish(slot, self.locked, self.muted, interrupted);
    }
    pub fn status(&self) -> Value {
        use SlotState::*;
        let state = match self.fsm.state {
            Active(id) => json!({"state":"active","slot":id}),
            Unknown => json!({"state":"unknown"}),
            Rebooting => json!({"state":"rebooting"}),
            Switching { from, to, .. } => json!({"state":"switching","from":from,"to":to}),
        };
        let s = self.routing.load();
        let (capture, remotes, local, dsp) = match &self.live {
            Some(live) => (
                live.capture_json(),
                live.remotes_json(),
                Some(live.local_status()),
                live.dsp_status(),
            ),
            None => (
                json!({"running":false,"input_device":self.config.input_device}),
                json!({}),
                None,
                crate::router::DspStatus {
                    denoiser: self.config.dsp.denoiser,
                    attenuation_limit_db: self.config.dsp.attenuation_limit_db,
                    mix: self.config.dsp.mix,
                    ..Default::default()
                },
            ),
        };
        let connected: Vec<_> = remotes
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, r)| r["connected"] == true)
            .map(|(name, _)| name)
            .collect();
        let driver_installed = local.as_ref().is_some_and(|l| l.driver_installed);
        let driver_clients = local.as_ref().map_or(0, |l| l.driver_clients);
        let local_mode = local
            .as_ref()
            .map_or(self.config.privacy.local_mode, |l| l.local_mode);
        let local_active = local.as_ref().is_some_and(|l| l.local_active);
        json!({
        "slot":s.observed_slot,
        "locked":s.locked_slot,
        "active":s.locked_slot.or(s.observed_slot),
        "muted":s.muted,
        "connected":connected,
        "capturing":capture["running"],
        "route_gen":s.route_gen,
        "effective_target":s.effective_target,
        "slot_state":state,
        "slot_log_error":self.untracked,
        "ble_connected":self.fsm.ble_connected,
        "driver_installed":driver_installed,
        "driver_clients":driver_clients,
        "local_mode":local_mode,
        "local_active":local_active,
        "denoiser":dsp.denoiser,
        "attenuation_limit_db":dsp.attenuation_limit_db,
        "mix":dsp.mix,
        "dsp_us_p50":dsp.dsp_us_p50,
        "dsp_us_p95":dsp.dsp_us_p95,
        "dsp_us_max":dsp.dsp_us_max,
        "dsp_overloads":dsp.dsp_overloads,
        "denoiser_missed_deadlines":dsp.denoiser_missed_deadlines,
        "denoiser_worker_restarts":dsp.denoiser_worker_restarts,
        "denoiser_fault":dsp.denoiser_fault,
        "local_dropouts":self.live.as_ref().map(|l| l.local_dropouts_json()),
        "local_recent_dropouts":self.live.as_ref().map(|l| l.local_recent_dropouts_json()),
        "capture":capture,
        "remotes":remotes
        })
    }
    pub(crate) fn command(&mut self, line: &str) -> Result<Value, String> {
        let Command { cmd, target } = Command::parse(line.trim())?;
        let action = match (cmd.as_str(), target) {
            ("lock" | "pin", Some(name)) => {
                let id = self
                    .config
                    .slots
                    .iter()
                    .find(|(k, v)| **k == name || v.name == name)
                    .and_then(|(k, _)| k.parse().ok())
                    .ok_or("unknown slot")?;
                Action::Pin(id)
            }
            ("unlock" | "follow", None) => Action::Follow,
            ("mute", None) => Action::Mute,
            ("unmute", None) => Action::Unmute,
            ("toggle-mute", None) => Action::ToggleMute,
            ("status", None) => return Ok(self.status()),
            ("diag", None) => {
                let mut status = self.status();
                let live = self.live.as_ref();
                status["round_trips"] = live.map_or(json!({}), |l| l.round_trips_json());
                return Ok(status);
            }
            _ => return Err("unknown command or invalid arguments".into()),
        };
        self.act(action, Origin::Control)?;
        self.publish(false);
        Ok(self.status())
    }
    pub fn serve_one(&mut self, server: &UnixListener) -> io::Result<()> {
        let (client, _) = server.accept()?;
        exchange(client, |line| self.command(line))
    }
}
fn exchange(
    mut client: UnixStream,
    command: impl FnOnce(&str) -> Result<Value, String>,
) -> io::Result<()> {
    client.set_read_timeout(Some(PATIENCE))?;
    client.set_write_timeout(Some(PATIENCE))?;
    let result = read_line(&client)
        .map_err(|e| e.to_string())
        .and_then(|line| command(&line));
    let reply = result.unwrap_or_else(|error| json!({"error":error}));
    writeln!(client, "{reply}")
}
/// Answer one connection. The lock is held only to run the command, so that neither a slow
/// client nor the log delays others or slot switches.
pub fn answer(control: &Mutex<Control>, client: UnixStream, log: &Log) -> io::Result<()> {
    exchange(client, |line| {
        let (reply, notes) = {
            let mut control = lock(control);
            (control.command(line), control.take_notes())
        };
        notes.iter().for_each(|note| log(note));
        reply
    })
}

/// A line with the counters that are not zero, if there are any.
fn nonzero(label: &str, counters: &Value) -> String {
    let some: Vec<_> = counters
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, n)| n.as_f64().is_some_and(|n| n > 0.))
        .map(|(key, n)| format!("{key} {n}"))
        .collect();
    if some.is_empty() {
        return String::new();
    }
    format!("\n  {label}: {}", some.join("  "))
}

/// `status` as text for people.
pub fn pretty(status: &Value) -> String {
    let text = |v: &Value| match v {
        Value::Null => "-".to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => format!("{:.1}", n.as_f64().unwrap_or(f64::NAN)),
        other => other.to_string(),
    };
    let capture = &status["capture"];
    let mut out = format!(
        "slot {}  locked {}  target {}  muted {}  route_gen {}\n",
        text(&status["slot"]),
        text(&status["locked"]),
        text(&status["effective_target"]),
        text(&status["muted"]),
        text(&status["route_gen"]),
    );
    out += &format!(
        "capture {}  {}  rms {} dBFS  peak {} dBFS  frozen_resets {}",
        text(&capture["state"]),
        text(&capture["input_device"]),
        text(&capture["rms_dbfs"]),
        text(&capture["peak_dbfs"]),
        text(&capture["frozen_resets"]),
    );
    if !status["slot_log_error"].is_null() {
        out += &format!("  slot log: {}", text(&status["slot_log_error"]));
    }
    if !capture["last_error"].is_null() {
        out += &format!("  last error: {}", text(&capture["last_error"]));
    }
    if status.get("local_mode").is_some() {
        out += &format!(
            "\nlocal mode {}  active {}  driver_installed {}  driver_clients {}",
            text(&status["local_mode"]),
            text(&status["local_active"]),
            text(&status["driver_installed"]),
            text(&status["driver_clients"]),
        );
    }
    if status.get("denoiser").is_some() {
        out += &format!(
            "\ndsp denoiser {}  attenuation_limit_db {}  mix {}  us p50/p95/max {}/{}/{}  overloads {}  missed {}  fault {}",
            text(&status["denoiser"]),
            text(&status["attenuation_limit_db"]),
            text(&status["mix"]),
            text(&status["dsp_us_p50"]),
            text(&status["dsp_us_p95"]),
            text(&status["dsp_us_max"]),
            text(&status["dsp_overloads"]),
            text(&status["denoiser_missed_deadlines"]),
            text(&status["denoiser_fault"]),
        );
    }
    out += &nonzero("local dropouts", &status["local_dropouts"]);
    for (name, r) in status["remotes"].as_object().into_iter().flatten() {
        let link = if r["connected"] == true { "up" } else { "down" };
        out += &format!("\n{name} (slot {}) {link}", text(&r["slot"]));
        for (label, key) in [
            ("via", "path_kind"),
            ("ip", "route_ip"),
            ("rtt_ms", "rtt_ms"),
            ("jitter_ms", "jitter_ms"),
            ("loss_pct", "loss_pct"),
            ("underruns", "underruns"),
            ("overflows", "overflows"),
            ("playing", "playout_alive"),
            ("route_gen", "remote_route_gen"),
            ("reconnects", "reconnects"),
        ] {
            out += &format!("  {label} {}", text(&r[key]));
        }
        if !r["sink_backend"].is_null() {
            out += &format!("  backend {}", text(&r["sink_backend"]));
        }
        if !r["last_error"].is_null() {
            out += &format!("  last error: {}", text(&r["last_error"]));
        }
        out += &nonzero("dropouts", &r["dropouts"]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The router answers and closes at once, often before the client gets to read.
    #[test]
    fn a_reply_outlives_the_connection() {
        let (client, mut server) = UnixStream::pair().unwrap();
        writeln!(server, "{{}}").unwrap();
        drop(server);
        assert_eq!(read_line(&client).unwrap(), "{}\n");
    }
}
