use crate::{
    config::*,
    control::*,
    log_tail::{Line, LogTail},
    logger::Logger,
    slot_fsm::*,
    state::*,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

#[test]
fn migration() {
    let d = tempdir().unwrap();
    let p = d.path().join("config.json");
    fs::write(&p,r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null},"2":{"name":"vana","ssh":"vana"}},"log_path":"/tmp/latest.log","remote_sink":"~/.local/bin/omnimic-sink","input_device":null}"#).unwrap();
    migrate(&p).unwrap();
    let c = Config::load(&p).unwrap();
    assert_eq!(c.remote_bin, "~/.local/bin/omnimic");
    assert_eq!(c.slots["1"].ssh, None);
    assert_eq!(c.remote_sink.unwrap(), "~/.local/bin/omnimic-sink");
    assert!(c.network.prefer_lan);
    assert_eq!(c.dsp.limiter_ceiling_dbfs, -1.);
    assert_eq!(c.dsp.denoiser, DenoiserKind::Off);
    assert_eq!(c.dsp.attenuation_limit_db, Some(15.0));
    assert_eq!(c.dsp.mix, 1.0);
    assert_eq!(c.dsp.overload_policy, OverloadPolicy::DelayedDry);
    assert_eq!(c.logging.max_bytes, 5 * 1024 * 1024);
    assert_eq!(c.logging.max_files, 3);
    assert_eq!(c.logging.dedup_window_secs, 30);
}
#[test]
fn invalid_config() {
    for body in [
        r#""unknown":0"#,
        r#""slots":{"4":{"name":"x","ssh":null}}"#,
        r#""slots":{"1":{"name":"a","ssh":null},"0":{"name":"a","ssh":"a"}}"#,
        r#""input_device":"bLaCkHoLe 2ch""#,
        r#""input_device":"OmniMic""#,
        r#""input_device":"OMNIMIC virtual""#,
        r#""privacy":{"local_mode":"invalid"}"#,
        r#""network":{"x":1}"#,
        r#""privacy":{"reboot_mute_policy":"off"}"#,
        r#""logging":{"max_files":0}"#,
        r#""dsp":{"gain_db":NaN}"#,
        r#""dsp":{"gain_db":1e400}"#,
        r#""dsp":{"gain_db":-13}"#,
        r#""dsp":{"gain_db":19}"#,
        r#""dsp":{"hpf_hz":19}"#,
        r#""dsp":{"hpf_hz":301}"#,
        r#""dsp":{"limiter_ceiling_dbfs":0}"#,
        r#""dsp":{"limiter_ceiling_dbfs":-7}"#,
        r#""dsp":{"denoiser":"bogus"}"#,
        r#""dsp":{"attenuation_limit_db":-0.1}"#,
        r#""dsp":{"attenuation_limit_db":60.1}"#,
        r#""dsp":{"attenuation_limit_db":1e400}"#,
        r#""dsp":{"mix":-0.01}"#,
        r#""dsp":{"mix":1.01}"#,
        r#""dsp":{"mix":1e400}"#,
        r#""dsp":{"overload_policy":"drop"}"#,
    ] {
        assert!(
            serde_json::from_str::<Config>(&format!("{{{body}}}")).is_err(),
            "{body}"
        );
    }
    for (name, ssh) in [
        ("0", "a"),
        ("3", "a"),
        ("a a", "b"),
        ("", "a"),
        ("a", "-o"),
        ("a", "x;y"),
        ("a", ""),
        ("a", &"a".repeat(129)),
        (&"x".repeat(33), "a"),
    ] {
        assert!(
            serde_json::from_value::<Config>(
                serde_json::json!({"slots":{"0":{"name":name,"ssh":ssh}}})
            )
            .is_err()
        );
    }
}
#[test]
fn firmware() {
    let t = Instant::now();
    let ad = "I (100) ble: advertising as 'OmniHID Mac' (slot 2)";
    let on = "BLE connected=1 conn_handle=2 conn_itvl_ms=8 tx_backoff=0 slot=2";
    for line in [
        "slot 2 switch complete in 55 ms, free heap=42",
        "booting into slot 2",
        "BLE HID adapter initialized (single-connection, slot 2)",
        "OmniHID ready — slot 2, BLE advertising + USB Host active",
        ad,
        on,
    ] {
        let mut f = SlotFsm::default();
        f.feed(line, t);
        assert_eq!(f.state, SlotState::Active(2));
        for noise in [
            "BLE connected=0 slot=1",
            "slot 1 protected, keeping existing bond backup",
            "saving bonds for slot 0 failed",
            "BLE snapshot unavailable: mouse lock timed out (slot=1)",
            "booting into slot 10",
            "slot 4 switch complete",
        ] {
            f.feed(noise, t);
            assert_eq!(f.state, SlotState::Active(2));
            assert!(!f.ble_connected);
        }
    }
    for reset in [
        "forgetting all pairings for target 0",
        "BOOT long press -- restarting",
        "rst:0x3 (SW_RESET)",
    ] {
        let mut f = SlotFsm::default();
        f.feed(on, t);
        f.feed(reset, t);
        for l in [ad, on] {
            f.feed(l, t + Duration::from_secs(5));
            assert_eq!(f.state, SlotState::Rebooting);
        }
        f.feed("booting into slot 0", t);
        assert_eq!(f.state, SlotState::Active(0));
    }
    let mut f = SlotFsm::default();
    f.feed("switching slot 1 -> 2 — saving bonds and restarting BLE", t);
    for (l, ms) in [
        (on, 2999),
        (ad, 3000),
        ("BLE connected=1 slot=1", 3000),
        ("BLE connected=0 slot=2", 3000),
    ] {
        f.feed(l, t + Duration::from_millis(ms));
        assert_eq!(
            f.state,
            SlotState::Switching {
                from: 1,
                to: 2,
                since: t
            }
        );
    }
    f.feed(on, t + Duration::from_secs(3));
    assert_eq!(f.state, SlotState::Active(2));
    assert!(f.ble_connected);
}
#[test]
fn tail() {
    let d = tempdir().unwrap();
    let path = d.path().join("latest");
    let mut tail = LogTail::new(path.clone());
    let line = |text: &str, new| Line {
        text: text.into(),
        new,
    };
    assert!(tail.poll().unwrap().is_empty());
    let old = d.path().join("old");
    let mut writer = fs::File::create(&old).unwrap();
    symlink(old, &path).unwrap();
    write!(writer, "a\nb").unwrap();
    assert_eq!(tail.poll().unwrap(), [line("a", false)]);
    fs::remove_file(&path).unwrap();
    writeln!(writer, "c\nd").unwrap();
    fs::write(&path, "long line\npartial").unwrap();
    assert_eq!(
        tail.poll().unwrap(),
        // The first was begun before the file was opened.
        [line("bc", false), line("d", true), line("long line", false)]
    );
    fs::write(&path, "x\n").unwrap();
    assert_eq!(tail.poll().unwrap(), [line("x", false)]);
}
#[test]
fn losing_the_slot_log_closes_the_route_until_the_slot_is_seen() {
    let d = tempdir().unwrap();
    // A directory that can turn into a file makes the path fail with an error.
    let (dir, path) = (d.path().join("logs"), d.path().join("logs/latest"));
    fs::create_dir(&dir).unwrap();
    let mut tail = LogTail::new(path.clone());
    let mut control = Control::new(Config::default(), d.path().join("state.json")).unwrap();
    let t = Instant::now();
    let mut follow = |control: &mut Control| {
        let message = control.follow(tail.follow(), t);
        (message, control.routing.load())
    };
    let missing = "cannot follow the slot log: the file is missing";
    assert_eq!(follow(&mut control).0.unwrap(), missing);

    fs::write(&path, "booting into slot 0\n").unwrap();
    let (message, open) = follow(&mut control);
    assert_eq!(message.unwrap(), "following the slot log");
    assert_eq!(open.effective_target, Some(0));
    assert_eq!(follow(&mut control), (None, open));

    // Removed while still open. What the old file goes on to say is not trusted either.
    let aside = d.path().join("aside");
    fs::rename(&path, &aside).unwrap();
    let (message, lost) = follow(&mut control);
    assert_eq!(message.unwrap(), missing);
    assert_eq!((lost.observed_slot, lost.effective_target), (None, None));
    assert_eq!(lost.route_gen, open.route_gen + 1);
    let append = |path, line: &str| {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{line}").unwrap();
    };
    append(&aside, "slot 2 switch complete");
    let (message, still) = follow(&mut control);
    assert_eq!((message, still.effective_target), (None, None));
    assert_eq!(control.status()["slot_log_error"], "the file is missing");

    // Finding the file again says nothing about the slot. A line naming it does.
    fs::rename(&aside, &path).unwrap();
    assert_eq!(follow(&mut control).1.effective_target, None);
    append(&path, "free heap=42");
    assert_eq!(follow(&mut control).1.effective_target, None);
    append(&path, "BLE connected=1 slot=2");
    assert_eq!(follow(&mut control).1.effective_target, Some(2));
    assert!(control.status()["slot_log_error"].is_null());

    // An error during a switch: the automatic route must not open early.
    append(&path, "switching slot 2 -> 0");
    assert_eq!(follow(&mut control).1.effective_target, None);
    fs::rename(&dir, d.path().join("moved")).unwrap();
    fs::write(&dir, "").unwrap();
    let (message, failed) = follow(&mut control);
    assert!(message.unwrap().contains("Not a directory"));
    assert_eq!(failed.effective_target, None);
    // An explicit lock does not depend on the slot, so it opens now, and outlives the log.
    control.command("lock ska").unwrap();
    let locked = control.routing.load();
    assert_eq!(locked.effective_target, Some(0));
    fs::remove_file(&dir).unwrap();
    fs::rename(d.path().join("moved"), &dir).unwrap();
    append(&path, "slot 0 switch complete");
    assert_eq!(follow(&mut control).1.route_gen, locked.route_gen);
    fs::remove_file(&path).unwrap();
    let lost = follow(&mut control).1;
    assert_eq!((lost.observed_slot, lost.effective_target), (None, Some(0)));
    assert_eq!(lost.route_gen, locked.route_gen);
    control.command("unlock").unwrap();
    assert_eq!(control.routing.load().effective_target, None);
}
/// The lost log goes on to name a slot, and a new log appears, between the same two polls.
#[test]
fn a_replacement_log_is_not_mixed_with_the_one_that_was_lost() {
    let d = tempdir().unwrap();
    let (path, aside) = (d.path().join("latest"), d.path().join("aside"));
    for replacement in ["", "free heap=42\n"] {
        fs::write(&path, "booting into slot 0\n").unwrap();
        let mut tail = LogTail::new(path.clone());
        let mut control = Control::new(Config::default(), d.path().join("state.json")).unwrap();
        let mut follow = || {
            control.follow(tail.follow(), Instant::now());
            (
                control.routing.load(),
                control.status()["slot_log_error"].is_null(),
            )
        };
        let (open, tracked) = follow();
        assert_eq!((open.effective_target, tracked), (Some(0), true));
        fs::rename(&path, &aside).unwrap();
        let (lost, tracked) = follow();
        assert_eq!((lost.effective_target, tracked), (None, false));

        let append = |path, line: &str| {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            writeln!(file, "{line}").unwrap();
        };
        append(&aside, "slot 2 switch complete");
        fs::write(&path, replacement).unwrap();
        for _ in 0..2 {
            let (route, tracked) = follow();
            assert_eq!((route.observed_slot, route.effective_target), (None, None));
            assert_eq!((route.route_gen, tracked), (lost.route_gen, true));
            append(&aside, "slot 2 switch complete");
        }
        append(&path, "slot 0 switch complete");
        assert_eq!(follow().0.effective_target, Some(0));
    }
}
#[test]
fn a_replayed_log_opens_only_its_final_route() {
    let d = tempdir().unwrap();
    let path = d.path().join("latest");
    fs::write(
        &path,
        "booting into slot 0\nswitching slot 0 -> 2\nslot 2 switch complete\n",
    )
    .unwrap();
    let mut control = Control::new(Config::default(), d.path().join("state.json")).unwrap();
    control.follow(LogTail::new(path).follow(), Instant::now());
    let route = control.routing.load();
    assert_eq!((route.route_gen, route.effective_target), (2, Some(2)));
}
#[test]
fn persistence() {
    use RebootMutePolicy::*;
    let d = tempdir().unwrap();
    let p = d.path().join("state.json");
    let first = "01111111-1111-4111-8111-111111111111";
    let second = "02222222-2222-4222-8222-222222222222";
    save(&p, first, true).unwrap();
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(restore(&p, first, Reset).unwrap());
    assert!(!restore(&p, second, Reset).unwrap());
    assert!(restore(&p, second, Preserve).unwrap());
    save(&p, first, false).unwrap();
    assert!(restore(&p, second, AlwaysMuted).unwrap());
    assert!(!restore(&p, first, AlwaysMuted).unwrap());
    fs::write(&p, "{").unwrap();
    assert!(restore(&p, first, Reset).unwrap());
    fs::write(&p, r#"{"boot_session_uuid":"bad","muted":false}"#).unwrap();
    assert!(restore(&p, first, Reset).unwrap());
    assert!(!boot_id().unwrap().is_empty());
}
#[test]
fn rotation() {
    let d = tempdir().unwrap();
    let p = d.path().join("log");
    let mut log = Logger::new(
        p.clone(),
        Logging {
            max_bytes: 100,
            max_files: 2,
            ..Default::default()
        },
    );
    let t = Instant::now();
    for _ in 0..4 {
        log.write_at("repeat", t).unwrap();
    }
    log.write_at("repeat", t + Duration::from_secs(30)).unwrap();
    assert!(
        fs::read_to_string(d.path().join("log.1"))
            .unwrap()
            .contains("[suppressed 3 repeats in 30s]")
    );
    for i in 0..10 {
        log.write_at(&format!("unique {i}"), t + Duration::from_secs(31))
            .unwrap();
    }
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2);
    let line = fs::read_to_string(&p).unwrap();
    assert_eq!(&line[23..25], "Z ");
    assert!(line.len() <= 100);
}
#[test]
fn roundtrip() {
    let d = tempdir().unwrap();
    let path = d.path().join("control.sock");
    let mut c = Control::new(Config::default(), d.path().join("state.json")).unwrap();
    c.feed("booting into slot 1", Instant::now());
    let server = bind(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let commands = [
        "status",
        "lock ska",
        "mute",
        "toggle-mute",
        r#"{"cmd":"unlock"}"#,
        "diag",
        "lock unknown",
        "unmute",
    ];
    let worker = std::thread::spawn(move || {
        for _ in commands {
            c.serve_one(&server).unwrap();
        }
    });
    let replies = commands.map(|cmd| request(&path, cmd).unwrap());
    worker.join().unwrap();
    for key in [
        "slot",
        "locked",
        "active",
        "muted",
        "connected",
        "capturing",
        "route_gen",
        "slot_state",
        "capture",
        "remotes",
    ] {
        assert!(replies[0].get(key).is_some());
    }
    assert_eq!(replies[0]["slot"], 1);
    assert_eq!(replies[1]["active"], 0);
    assert_eq!(replies[2]["muted"], true);
    assert_eq!(replies[3]["muted"], false);
    assert_eq!(replies[4]["active"], 1);
    assert!(replies[6]["error"].is_string());
    for pair in replies[..5].windows(2) {
        assert_eq!(
            pair[0]["route_gen"].as_u64().unwrap() + 1,
            pair[1]["route_gen"]
        );
    }
}

#[test]
fn strict_slot_map() {
    for json in [
        r#"{"slots":{"0":{"name":"a","ssh":null},"0":{"name":"b","ssh":"b"}}}"#,
        r#"{"slots":{"1":{"name":"mac"}}}"#,
        r#"{"slots":{"2":{"name":"remote","host":"-bad"}}}"#,
        r#"{"slots":{"3":{"name":"third","ssh":"x","extra":false}}}"#,
        r#"{"network":{"overlay_ips":{"ska":"garbage"}}}"#,
        r#"{"dsp":{"gain_db":Infinity}}"#,
        r#"{"logging":{"extra":0}}"#,
        r#"{"privacy":{"extra":0}}"#,
    ] {
        assert!(serde_json::from_str::<Config>(json).is_err(), "{json}");
    }
    let config:Config=serde_json::from_str(r#"{"slots":{"3":{"name":"_a-B9","host":"user@host-1"}},"dsp":{"gain_db":18,"hpf_hz":300,"limiter_ceiling_dbfs":-0.1}}"#).unwrap();
    assert_eq!(config.slots["3"].ssh.as_deref(), Some("user@host-1"));
}
/// A `Control` that has learned `line` from the slot log.
fn control_at(dir: &tempfile::TempDir, line: &str) -> Control {
    let mut control = Control::new(Config::default(), dir.path().join("state.json")).unwrap();
    control.feed(line, Instant::now());
    control
}
/// Until now a locked route fell silent whenever the board switched or restarted. That was
/// wrong for its purpose: the owner locks it to go on talking on one Mac while the keyboard
/// works on another, so nothing that the board does may be heard on it.
#[test]
fn locked_route_ignores_switch_and_reset() {
    let dir = tempdir().unwrap();
    let mut control = Control::new(Config::default(), dir.path().join("state.json")).unwrap();
    let t = Instant::now();
    assert_eq!(control.routing.load().route_gen, 1);
    control.feed("BLE connected=0 slot=0", t);
    assert_eq!(control.routing.load().route_gen, 1);
    control.feed("booting into slot 1", t);
    control.command(r#"{"cmd":"lock","target":2}"#).unwrap();
    for (line, observed) in [
        ("BLE connected=1 slot=1", Some(1)),
        ("switching slot 1 -> 0", None),
        ("advertising as 'OmniHID 1' (slot 0)", None),
        ("slot 0 switch complete", Some(0)),
        ("rst:0x1", None),
        ("BLE connected=1 slot=2", None),
        (
            "BLE HID adapter initialized (single-connection, slot 0)",
            Some(0),
        ),
    ] {
        control.feed(line, t);
        let route = control.routing.load();
        assert_eq!((route.route_gen, route.observed_slot), (3, observed));
        assert_eq!(route.effective_target, Some(2), "{line}");
    }
    control.command("mute").unwrap();
    assert_eq!(control.routing.load().effective_target, None);
    assert!(
        Control::new(Config::default(), dir.path().join("state.json"))
            .unwrap()
            .routing
            .load()
            .muted
    );
}
#[test]
fn an_unlocked_route_is_silent_while_switching() {
    let dir = tempdir().unwrap();
    let mut control = control_at(&dir, "booting into slot 1");
    for (line, generation, target) in [
        ("switching slot 1 -> 0", 3, None),
        ("slot 0 switch complete", 4, Some(0)),
        ("rst:0x1", 5, None),
        ("booting into slot 0", 6, Some(0)),
    ] {
        control.feed(line, Instant::now());
        let route = control.routing.load();
        assert_eq!(
            (route.route_gen, route.effective_target),
            (generation, target)
        );
    }
}
#[test]
fn the_generation_changes_only_with_what_is_heard() {
    let dir = tempdir().unwrap();
    let mut control = control_at(&dir, "booting into slot 1");
    let t = Instant::now();
    let mut generation = control.routing.load().route_gen;
    // The step, whether it changes what is heard, and who is heard then.
    for (step, heard, target) in [
        ("lock mac", false, Some(1)),
        ("unlock", false, Some(1)),
        ("lock 1", false, Some(1)),
        ("> switching slot 1 -> 0", false, Some(1)),
        ("unlock", true, None),
        ("lock vana", true, Some(2)),
        ("> slot 0 switch complete", false, Some(2)),
        ("unlock", true, Some(0)),
        ("> rst:0x1", true, None),
        // Nobody hears anything until the slot is known again.
        ("mute", false, None),
        ("unmute", false, None),
        ("> booting into slot 0", true, Some(0)),
        ("mute", true, None),
        ("lock vana", false, None),
        ("mute", false, None),
        ("unmute", true, Some(2)),
    ] {
        match step.strip_prefix("> ") {
            Some(line) => control.feed(line, t),
            None => drop(control.command(step).unwrap()),
        }
        let route = control.routing.load();
        generation += u32::from(heard);
        assert_eq!(
            (route.route_gen, route.effective_target),
            (generation, target),
            "{step}"
        );
    }
}
/// With `always`, the Studio's own microphone is heard whenever it is not muted.
#[test]
fn a_mute_always_ends_the_generation_of_an_always_open_local_microphone() {
    let dir = tempdir().unwrap();
    let mut config = Config::default();
    config.privacy.local_mode = LocalMode::Always;
    let mut control = Control::new(config, dir.path().join("state.json")).unwrap();
    for (command, generation) in [("mute", 2), ("mute", 2), ("unmute", 3)] {
        control.command(command).unwrap();
        assert_eq!(control.routing.load().route_gen, generation);
    }
}

/// A slot log that is followed as the router does it.
struct Desk {
    dir: tempfile::TempDir,
    tail: LogTail,
    control: Control,
}
impl Desk {
    /// Start the router on a log that already says `old`.
    fn new(old: &str) -> Self {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("latest"), old).unwrap();
        let mut desk = Self {
            tail: LogTail::new(dir.path().join("latest")),
            control: Control::new(Config::default(), dir.path().join("state.json")).unwrap(),
            dir,
        };
        desk.follow();
        desk
    }
    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("latest")
    }
    fn follow(&mut self) -> Snapshot {
        self.control.follow(self.tail.follow(), Instant::now());
        self.control.routing.load()
    }
    /// Append to the log, and look at it once.
    fn says(&mut self, text: &str) -> Snapshot {
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(self.path())
            .unwrap();
        log.write_all(text.as_bytes()).unwrap();
        self.follow()
    }
}
#[test]
fn chords_do_what_the_commands_do() {
    let mut desk = Desk::new("booting into slot 0\n");
    let state = |desk: &Desk| {
        let r = desk.control.routing.load();
        (r.locked_slot, r.muted, r.effective_target)
    };
    for (line, expected) in [
        // As serial_log.py writes them, and as the firmware prints them.
        (
            "21:07:33.120  I (12345) omnihid: OMNIMIC cmd=pin slot=2\n",
            (Some(2), false, Some(2)),
        ),
        (
            "I (12346) omnihid: OMNIMIC cmd=follow\n",
            (None, false, Some(0)),
        ),
        // The Studio's own slot has no remote, and is like any other.
        ("OMNIMIC cmd=pin slot=1\n", (Some(1), false, Some(1))),
        ("OMNIMIC cmd=mute-toggle\r\n", (Some(1), true, None)),
    ] {
        desk.says(line);
        assert_eq!(state(&desk), expected, "{line}");
    }
    let boot = boot_id().unwrap();
    let saved = desk.dir.path().join("state.json");
    assert!(restore(&saved, &boot, RebootMutePolicy::Reset).unwrap());
    desk.says("OMNIMIC cmd=mute-toggle\n");
    assert!(!restore(&saved, &boot, RebootMutePolicy::Reset).unwrap());
    // Slot 3 is not in the config.
    let before = desk.control.routing.load();
    assert_eq!(desk.says("OMNIMIC cmd=pin slot=3\n"), before);
    let vana = "microphone change 1: pinned to vana (slot 2), by keyboard";
    let notes = desk.control.take_notes();
    assert_eq!(notes[0], vana);
    assert_eq!(
        notes[1],
        "microphone change 2: following the keyboard, by keyboard"
    );
    assert_eq!(notes[3], "microphone change 4: muted, by keyboard");
    assert!(
        notes[5].contains("slot 3 is not in the config"),
        "{notes:?}"
    );
    assert_eq!(notes.len(), 6);
    // Only changes are logged, and each has its own number.
    for command in ["mute", "mute", "pin mac", "unmute", "mute", "status"] {
        desk.control.command(command).unwrap();
    }
    let notes = desk.control.take_notes();
    assert_eq!(notes.len(), 3, "{notes:?}");
    assert_eq!(notes[2], "microphone change 8: muted, by control");
}
#[test]
fn malformed_chords_are_ignored() {
    let mut desk = Desk::new("booting into slot 0\n");
    let before = desk.control.routing.load();
    for line in [
        "OMNIMIC cmd=pin",
        "OMNIMIC cmd=pin slot=",
        "OMNIMIC cmd=pin slot=4",
        "OMNIMIC cmd=pin slot=-1",
        "OMNIMIC cmd=pin slot=22",
        "OMNIMIC cmd=pin slot=2 ",
        "OMNIMIC cmd=pin slot=2 slot=1",
        "OMNIMIC cmd=pin  slot=2",
        "OMNIMIC cmd=pin slot=vana",
        "OMNIMIC cmd=follow slot=2",
        "OMNIMIC cmd=mute",
        "OMNIMIC cmd=mute-toggled",
        "omnimic cmd=mute-toggle",
        " OMNIMIC cmd=mute-toggle",
        "XOMNIMIC cmd=mute-toggle",
        "=== MARK  OMNIMIC cmd=mute-toggle ===",
        "21:07:33.120  === MARK  OMNIMIC cmd=mute-toggle",
        "I (12345) omnihid: said OMNIMIC cmd=mute-toggle",
        "I (12345) : OMNIMIC cmd=mute-toggle",
        "I () omnihid: OMNIMIC cmd=mute-toggle",
        "I (12x45) omnihid: OMNIMIC cmd=mute-toggle",
        "X (12345) omnihid: OMNIMIC cmd=mute-toggle",
        "I (12345) omnihid:OMNIMIC cmd=mute-toggle",
        "I (1) a: I (2) b: OMNIMIC cmd=mute-toggle",
        "21:07:33  OMNIMIC cmd=mute-toggle",
        "2é:07:33.120  OMNIMIC cmd=mute-toggle",
    ] {
        assert_eq!(desk.says(&format!("{line}\n")), before, "{line}");
    }
}
#[test]
fn old_chords_are_not_replayed() {
    let chords = "OMNIMIC cmd=pin slot=2\nOMNIMIC cmd=mute-toggle\n";
    let unpinned = |r: Snapshot, slot| {
        assert_eq!(
            (r.locked_slot, r.muted, r.effective_target),
            (None, false, Some(slot))
        );
    };
    // On start, also with the last line cut off in the middle.
    let mut desk = Desk::new(&format!("{chords}booting into slot 1\nOMNIMIC cmd=pin"));
    unpinned(desk.follow(), 1);
    unpinned(desk.says(" slot=2\n"), 1);

    // In a new file, while the end of the rotated one is not old.
    let rotated = desk.dir.path().join("rotated");
    fs::rename(desk.path(), &rotated).unwrap();
    let mut old = fs::OpenOptions::new().append(true).open(&rotated).unwrap();
    old.write_all(b"OMNIMIC cmd=pin slot=0\n").unwrap();
    fs::write(desk.path(), "OMNIMIC cmd=follow\nslot 2 switch complete\n").unwrap();
    let route = desk.follow();
    assert_eq!((route.locked_slot, route.observed_slot), (Some(0), Some(2)));
    unpinned(desk.says("OMNIMIC cmd=follow\n"), 2);

    // In a file that was missing for a while, or was written anew in place.
    fs::remove_file(desk.path()).unwrap();
    desk.follow();
    fs::write(desk.path(), format!("{chords}slot 0 switch complete\n")).unwrap();
    unpinned(desk.follow(), 0);
    fs::write(desk.path(), format!("{chords}slot 1 switch complete\n")).unwrap();
    unpinned(desk.follow(), 1);
    assert_eq!(desk.says(chords).locked_slot, Some(2));
}
#[test]
fn chords_and_slots_in_one_poll_apply_in_order() {
    let switch = "switching slot 0 -> 1\nslot 1 switch complete\n";
    let there_and_back = "switching slot 0 -> 1\nswitching slot 1 -> 0\nslot 0 switch complete\n";
    for (lines, bumps, locked, target) in [
        (
            format!("OMNIMIC cmd=pin slot=0\n{switch}"),
            0,
            Some(0),
            Some(0),
        ),
        (
            format!("{switch}OMNIMIC cmd=pin slot=0\n"),
            0,
            Some(0),
            Some(0),
        ),
        (
            format!("OMNIMIC cmd=pin slot=2\n{switch}OMNIMIC cmd=follow\n"),
            1,
            None,
            Some(1),
        ),
        (
            format!("OMNIMIC cmd=pin slot=0\n{there_and_back}OMNIMIC cmd=follow\n"),
            0,
            None,
            Some(0),
        ),
        (there_and_back.to_owned(), 1, None, Some(0)),
        (
            "OMNIMIC cmd=pin slot=2\nOMNIMIC cmd=pin slot=3\n".into(),
            1,
            Some(2),
            Some(2),
        ),
        (
            "OMNIMIC cmd=pin slot=2\nswitching slot 0 -> 1\nOMNIMIC cmd=follow\n".into(),
            1,
            None,
            None,
        ),
    ] {
        let mut desk = Desk::new("booting into slot 0\n");
        let before = desk.control.routing.load().route_gen;
        let route = desk.says(&lines);
        assert_eq!(route.route_gen, before + bumps, "{lines}");
        assert_eq!(
            (route.locked_slot, route.effective_target),
            (locked, target),
            "{lines}"
        );
    }
    // The slot that is left behind in the same poll never opens, not even on unmuting.
    let mut desk = Desk::new("booting into slot 0\n");
    let muted = desk.says("OMNIMIC cmd=mute-toggle\n");
    let route = desk.says(&format!("OMNIMIC cmd=mute-toggle\n{switch}"));
    assert_eq!(
        (route.route_gen, route.effective_target),
        (muted.route_gen + 1, Some(1))
    );
}
#[test]
fn interleaved_dedup() {
    let d = tempdir().unwrap();
    let p = d.path().join("log");
    let mut log = Logger::new(p.clone(), Logging::default());
    let t = Instant::now();
    for line in ["one", "two", "one", "one", "two"] {
        log.write_at(line, t).unwrap();
    }
    log.flush_due(t + Duration::from_secs(30)).unwrap();
    let lines = fs::read_to_string(&p).unwrap();
    assert_eq!(lines.lines().count(), 4);
    assert!(lines.contains("one [suppressed 2 repeats in 30s]"));
    assert!(lines.contains("two [suppressed 1 repeats in 30s]"));
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
#[test]
fn pretty_status_shows_routes_and_levels() {
    let status = serde_json::json!({
        "slot": 0, "locked": null, "effective_target": 0, "muted": false, "route_gen": 7,
        "capture": {"state": "running", "input_device": "Mic", "rms_dbfs": -20.04,
                    "peak_dbfs": -6.0, "frozen_resets": 2, "last_error": null},
        "remotes": {"ska": {"slot": 0, "connected": true, "path_kind": "lan",
                    "route_ip": "192.168.1.9", "rtt_ms": 1.26, "last_error": null}},
    });
    let text = pretty(&status);
    for part in [
        "slot 0  locked -  target 0  muted false  route_gen 7",
        "capture running  Mic  rms -20.0 dBFS  peak -6.0 dBFS  frozen_resets 2",
        "ska (slot 0) up  via lan  ip 192.168.1.9  rtt_ms 1.3",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("last error"));
}
#[test]
fn only_a_missing_config_is_optional() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.json");
    assert!(Config::load_optional(&path).unwrap().is_none());
    fs::write(&path, "{").unwrap();
    assert!(Config::load_optional(&path).is_err());
}
#[test]
fn local_mode_defaults_to_follow_and_parses_all_variants() {
    let default_cfg: Config = serde_json::from_str("{}").unwrap();
    assert_eq!(default_cfg.privacy.local_mode, LocalMode::Follow);
    for (raw, expected) in [
        ("follow", LocalMode::Follow),
        ("always", LocalMode::Always),
        ("off", LocalMode::Off),
    ] {
        let cfg: Config =
            serde_json::from_str(&format!(r#"{{"privacy":{{"local_mode":"{raw}"}}}}"#)).unwrap();
        assert_eq!(cfg.privacy.local_mode, expected);
    }
}
#[test]
fn status_includes_driver_local_and_sink_backend_fields() {
    let dir = tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.privacy.local_mode = LocalMode::Always;
    let control = Control::new(cfg, dir.path().join("state.json")).unwrap();
    let status = control.status();
    assert_eq!(status["driver_installed"], false);
    assert_eq!(status["driver_clients"], 0);
    assert_eq!(status["local_mode"], "always");
    assert_eq!(status["local_active"], false);

    let with_backend = serde_json::json!({
        "slot": 1, "locked": null, "effective_target": 1, "muted": false, "route_gen": 3,
        "driver_installed": true, "driver_clients": 2, "local_mode": "follow", "local_active": true,
        "capture": {"state": "running", "input_device": "PodMic USB", "rms_dbfs": -18.0,
                    "peak_dbfs": -5.0, "frozen_resets": 0, "last_error": null},
        "remotes": {"ska": {"slot": 0, "connected": true, "sink_backend": "shm_driver",
                    "path_kind": "lan", "route_ip": "192.168.1.9", "rtt_ms": 1.2, "last_error": null}},
    });
    let text = pretty(&with_backend);
    assert!(
        text.contains("local mode follow  active true  driver_installed true  driver_clients 2"),
        "{text}"
    );
    assert!(text.contains("backend shm_driver"), "{text}");
}

#[test]
fn dsp_config_parses_all_denoiser_options_and_status_exposes_telemetry() {
    let cfg: Config = serde_json::from_str(
        r#"{"dsp":{"denoiser":"dfn3","attenuation_limit_db":null,"mix":0.75,"overload_policy":"delayed_dry"}}"#,
    )
    .unwrap();
    assert_eq!(cfg.dsp.denoiser, DenoiserKind::Dfn3);
    assert_eq!(cfg.dsp.attenuation_limit_db, None);
    assert_eq!(cfg.dsp.mix, 0.75);
    assert_eq!(cfg.dsp.overload_policy, OverloadPolicy::DelayedDry);
    let quiet: Config = serde_json::from_str(r#"{"dsp":{"overload_policy":"silence"}}"#).unwrap();
    assert_eq!(quiet.dsp.overload_policy, OverloadPolicy::Silence);
    for policy in [OverloadPolicy::Silence, OverloadPolicy::DelayedDry] {
        assert_eq!(serde_json::to_value(policy).unwrap(), policy.as_str());
    }

    let dir = tempdir().unwrap();
    let control = Control::new(cfg, dir.path().join("state.json")).unwrap();
    let status = control.status();
    assert_eq!(status["denoiser"], "dfn3");
    assert!(status["attenuation_limit_db"].is_null());
    assert_eq!(status["mix"], 0.75);
    assert_eq!(status["dsp_us_p50"], 0);
    assert_eq!(status["dsp_us_p95"], 0);
    assert_eq!(status["dsp_us_max"], 0);
    assert_eq!(status["dsp_overloads"], 0);
    assert_eq!(status["denoiser_missed_deadlines"], 0);
    assert_eq!(status["denoiser_fault"], false);

    let text = pretty(&status);
    assert!(
        text.contains("dsp denoiser dfn3  attenuation_limit_db -  mix 0.8  us p50/p95/max 0/0/0  overloads 0  missed 0  fault false"),
        "{text}"
    );
}

/// `route` without the time, which must be a UTC time.
fn route_of(status: &serde_json::Value) -> serde_json::Value {
    let mut route = status["route"].clone();
    let at = route.as_object_mut().unwrap().remove("changed_at").unwrap();
    let at = at.as_str().unwrap();
    assert!(at.len() == 24 && at.ends_with('Z'), "{at}");
    route
}
#[test]
fn status_describes_the_route_in_one_place() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("latest");
    fs::write(&path, "booting into slot 0\n").unwrap();
    let mut control = Control::new(Config::default(), dir.path().join("state.json")).unwrap();
    control.follow(LogTail::new(path).follow(), Instant::now());
    let ska = serde_json::json!({"slot": 0, "name": "ska"});
    let vana = serde_json::json!({"slot": 2, "name": "vana"});
    let null = serde_json::Value::Null;
    let none = || null.clone();
    // Step, mode, target, slot of the keyboard, muted, away, and who changed it last.
    for (step, mode, target, keyboard, muted, away, by) in [
        // What the log said before the router started is nobody's change.
        ("", "follow", ska.clone(), Some(0), false, false, "start"),
        (
            "pin vana",
            "pinned",
            vana.clone(),
            Some(0),
            false,
            true,
            "control",
        ),
        // This moves only the keyboard, not the route.
        (
            "> switching slot 0 -> 2",
            "pinned",
            vana.clone(),
            None,
            false,
            false,
            "control",
        ),
        (
            "> slot 2 switch complete",
            "pinned",
            vana.clone(),
            Some(2),
            false,
            false,
            "control",
        ),
        (
            "> OMNIMIC cmd=mute-toggle",
            "pinned",
            none(),
            Some(2),
            true,
            false,
            "keyboard",
        ),
        (
            "unmute",
            "pinned",
            vana.clone(),
            Some(2),
            false,
            false,
            "control",
        ),
        (
            "follow",
            "follow",
            vana.clone(),
            Some(2),
            false,
            false,
            "control",
        ),
        (
            "> switching slot 2 -> 0",
            "follow",
            none(),
            None,
            false,
            false,
            "keyboard",
        ),
        (
            "> slot 0 switch complete",
            "follow",
            ska.clone(),
            Some(0),
            false,
            false,
            "keyboard",
        ),
        ("follow", "follow", ska, Some(0), false, false, "keyboard"),
        // Nobody can be heard on a slot that is not in the config.
        (
            "> slot 3 switch complete",
            "follow",
            none(),
            Some(3),
            false,
            false,
            "keyboard",
        ),
    ] {
        match step.strip_prefix("> ") {
            Some(line) => control.feed(line, Instant::now()),
            None if step.is_empty() => {}
            None => drop(control.command(step).unwrap()),
        }
        let expected = serde_json::json!({
            "mode": mode, "target": target, "keyboard_slot": keyboard, "muted": muted,
            "away": away, "changed_by": by,
        });
        assert_eq!(route_of(&control.status()), expected, "{step}");
    }
    assert_eq!(
        control.status()["slots"],
        serde_json::json!([
            {"id": 0, "name": "ska", "connected": false},
            // The Studio's own slot has no remote that could be connected.
            {"id": 1, "name": "mac", "connected": null},
            {"id": 2, "name": "vana", "connected": false},
        ])
    );
}
#[test]
fn pretty_status_shows_the_route_and_the_slots() {
    let dir = tempdir().unwrap();
    let mut control = control_at(&dir, "booting into slot 0");
    let mut status = control.command("pin vana").unwrap();
    status["slots"][0]["connected"] = true.into();
    let text = pretty(&status);
    for part in [
        "route pinned  target vana (slot 2)  keyboard slot 0  muted false  away true  changed by control at 20",
        "slots 0 ska up  1 mac local  2 vana down",
    ] {
        assert!(text.contains(part), "{text}");
    }
    let text = pretty(&control.command("mute").unwrap());
    assert!(text.contains("route pinned  target -  "), "{text}");
}
#[test]
fn pretty_status_tells_losses_from_what_is_normal() {
    let remote = |dropouts| {
        pretty(&serde_json::json!({
            "local_dropouts": {"mic_gaps": 0, "offline_drops": 7, "underruns": 0},
            "remotes": {"ska": {"slot": 0, "connected": true, "dropouts": dropouts}},
        }))
    };
    let healthy = remote(serde_json::json!({
        "lost": 0, "offline_drops": 12, "late_max_ms": 0.0, "send_gap_max_ms": 11.5,
        "arrival_gap_max_ms": 14.25, "sink_pause_max_ms": 10.0, "caught_up_ms": 340,
    }));
    assert!(!healthy.contains("dropouts"), "{healthy}");
    let delays =
        "\n  longest delays: arrival_gap_max_ms 14.2  send_gap_max_ms 11.5  sink_pause_max_ms 10.0";
    assert!(healthy.contains(delays), "{healthy}");
    assert!(
        healthy.contains("\n  played faster: caught_up_ms 340"),
        "{healthy}"
    );
    assert!(
        healthy.contains("\n  unheard while away: offline_drops 12"),
        "{healthy}"
    );
    assert!(
        healthy.contains("\n  local unheard while away: offline_drops 7"),
        "{healthy}"
    );

    let lossy = remote(serde_json::json!({
        "lost": 3, "underruns": 1, "offline_drops": 12, "send_gap_max_ms": 11.5,
    }));
    assert!(
        lossy.contains("\n  dropouts: lost 3  underruns 1\n"),
        "{lossy}"
    );
}

/// A control socket whose clients are served as the router serves them.
struct Server {
    dir: tempfile::TempDir,
    control: Arc<Mutex<Control>>,
    stop: Arc<AtomicBool>,
}
impl Server {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let control = Arc::new(Mutex::new(control_at(&dir, "booting into slot 0")));
        let stop = Arc::new(AtomicBool::new(false));
        let listener = bind(&dir.path().join("sock")).unwrap();
        let shared = (Arc::clone(&control), Arc::clone(&stop));
        thread::spawn(move || {
            for client in listener.incoming() {
                let (control, stop) = shared.clone();
                thread::spawn(move || answer(&control, client.unwrap(), &log_nowhere(), &stop));
            }
        });
        Self { dir, control, stop }
    }
    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("sock")
    }
    fn watcher(&self) -> Watcher {
        let mut stream = UnixStream::connect(self.path()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(b"watch\n").unwrap();
        Watcher(BufReader::new(stream))
    }
    fn command(&self, command: &str) -> serde_json::Value {
        request(&self.path(), command).unwrap()
    }
}
fn log_nowhere() -> crate::transport::Log {
    Arc::new(|_| {})
}
struct Watcher(BufReader<UnixStream>);
impl Watcher {
    /// The next line, or `None` once the router has closed the connection.
    fn line(&mut self) -> Option<serde_json::Value> {
        let mut line = String::new();
        (self.0.read_line(&mut line).unwrap() > 0).then(|| serde_json::from_str(&line).unwrap())
    }
}
#[test]
fn a_watcher_hears_of_every_change_and_that_nothing_changes() {
    let server = Server::new();
    let mut watcher = server.watcher();
    let first = watcher.line().unwrap();
    assert_eq!(first["route"]["target"]["name"], "ska");
    for (command, mode, target) in [
        ("pin vana", "pinned", serde_json::json!("vana")),
        ("mute", "pinned", serde_json::Value::Null),
        ("unmute", "pinned", serde_json::json!("vana")),
        ("follow", "follow", serde_json::json!("ska")),
    ] {
        let reply = server.command(command);
        let status = watcher.line().unwrap();
        assert_eq!(status["route"], reply["route"], "{command}");
        assert_eq!(status["route"]["mode"], mode);
        assert_eq!(status["route"]["target"]["name"], target);
    }
    // The keyboard moves without changing a pinned route.
    server.command("pin vana");
    watcher.line().unwrap();
    crate::transport::lock(&server.control).feed("slot 2 switch complete", Instant::now());
    assert_eq!(watcher.line().unwrap()["route"]["away"], false);
    // A change of nothing that is watched is no reason for a line, but time is.
    let quiet = Instant::now();
    server.command("status");
    watcher.line().unwrap();
    let waited = quiet.elapsed();
    assert!((3.0..5.0).contains(&waited.as_secs_f64()), "{waited:?}");
    // The router ends it when it stops.
    server.stop.store(true, Ordering::Relaxed);
    assert!(watcher.line().is_none());
}
#[test]
fn sixteen_watchers_at_most_and_none_of_them_holds_up_anyone() {
    let server = Server::new();
    // None of these reads anything beyond its first line.
    let mut watchers: Vec<_> = (0..16).map(|_| server.watcher()).collect();
    for watcher in &mut watchers {
        assert!(watcher.line().unwrap()["route"].is_object());
    }
    let mut refused = server.watcher();
    assert!(
        refused.line().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("16")
    );
    assert!(refused.line().is_none());

    // Enough changes to fill every socket buffer.
    let mut slowest = Duration::ZERO;
    for i in 0..60 {
        let start = Instant::now();
        let line = format!("slot {} switch complete", [0, 2][i % 2]);
        crate::transport::lock(&server.control).feed(&line, start);
        assert!(server.command("status")["error"].is_null());
        slowest = slowest.max(start.elapsed());
        thread::sleep(Duration::from_millis(25));
    }
    assert!(slowest < Duration::from_millis(500), "{slowest:?}");
    // Dead and stuck watchers make room for others.
    drop(watchers);
    let deadline = Instant::now() + Duration::from_secs(8);
    while server.watcher().line().unwrap().get("error").is_some() {
        assert!(Instant::now() < deadline, "the places are never freed");
        thread::sleep(Duration::from_millis(50));
    }
}
/// `printf 'watch\n' | nc -U control.sock` ends its own half of the connection.
#[test]
fn a_watcher_that_only_listens_stays() {
    let server = Server::new();
    let mut watcher = server.watcher();
    watcher
        .0
        .get_ref()
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    watcher.line().unwrap();
    server.command("pin vana");
    while watcher.line().unwrap()["route"]["mode"] != "pinned" {}
}
#[test]
fn the_watch_client_follows_until_told_to_stop() {
    let server = Server::new();
    let mut seen = Vec::new();
    let end = watch(&server.path(), |status| {
        seen.push(status["route"]["mode"].clone());
        match seen.len() {
            1 => drop(server.command("pin vana")),
            _ => return Err(std::io::Error::other("enough")),
        }
        Ok(())
    });
    assert_eq!(end.unwrap_err().to_string(), "enough");
    assert_eq!(seen, ["follow", "pinned"]);
    // A router that stops is an error, and not the end of the news.
    let end = watch(&server.path(), |_| {
        server.stop.store(true, Ordering::Relaxed);
        Ok(())
    });
    assert_eq!(end.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
}
