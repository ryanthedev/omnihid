use crate::{config::*, control::*, log_tail::LogTail, logger::Logger, slot_fsm::*, state::*};
use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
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
    assert!(tail.poll().unwrap().is_empty());
    let old = d.path().join("old");
    let mut writer = fs::File::create(&old).unwrap();
    symlink(old, &path).unwrap();
    write!(writer, "a\nb").unwrap();
    assert_eq!(tail.poll().unwrap(), ["a"]);
    fs::remove_file(&path).unwrap();
    writeln!(writer, "c").unwrap();
    fs::write(&path, "long line\npartial").unwrap();
    assert_eq!(tail.poll().unwrap(), ["bc", "long line"]);
    fs::write(&path, "x\n").unwrap();
    assert_eq!(tail.poll().unwrap(), ["x"]);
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

    // An error, during a switch and with a lock: the route must not open early.
    append(&path, "switching slot 2 -> 0");
    control.command("lock ska").unwrap();
    assert_eq!(follow(&mut control).1.effective_target, None);
    fs::rename(&dir, d.path().join("moved")).unwrap();
    fs::write(&dir, "").unwrap();
    let (message, failed) = follow(&mut control);
    assert!(message.unwrap().contains("Not a directory"));
    assert_eq!(failed.effective_target, None);
    fs::remove_file(&dir).unwrap();
    fs::rename(d.path().join("moved"), &dir).unwrap();
    append(&path, "slot 0 switch complete");
    assert_eq!(follow(&mut control).1.effective_target, Some(0));

    // An explicit lock does not depend on the slot, so it outlives the log.
    fs::remove_file(&path).unwrap();
    let locked = follow(&mut control).1;
    assert_eq!(
        (locked.observed_slot, locked.effective_target),
        (None, Some(0))
    );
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
#[test]
fn locked_route_silences_during_switch_and_reset() {
    let dir = tempdir().unwrap();
    let mut control = Control::new(Config::default(), dir.path().join("state.json")).unwrap();
    let t = Instant::now();
    assert_eq!(control.routing.load().route_gen, 1);
    control.feed("BLE connected=0 slot=0", t);
    assert_eq!(control.routing.load().route_gen, 1);
    control.feed("booting into slot 1", t);
    control.command(r#"{"cmd":"lock","target":2}"#).unwrap();
    for (line, generation, target) in [
        ("BLE connected=1 slot=1", 3, Some(2)),
        ("switching slot 1 -> 0", 4, None),
        ("advertising as 'OmniHID 1' (slot 0)", 4, None),
        ("slot 0 switch complete", 5, Some(2)),
        ("rst:0x1", 6, None),
        ("BLE connected=1 slot=2", 6, None),
        (
            "BLE HID adapter initialized (single-connection, slot 0)",
            7,
            Some(2),
        ),
    ] {
        control.feed(line, t);
        let snapshot = control.routing.load();
        assert_eq!(snapshot.route_gen, generation);
        assert_eq!(snapshot.effective_target, target);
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
