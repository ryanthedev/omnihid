//! 75 s of a voice over the links that were measured between the Studio and a laptop.
use omnimic::sink::replay::{Link, Report, render};
use std::f64::consts::TAU;

const RATE: usize = 48_000;
const PACKETS: usize = 7500;
const LONGEST_MS: f64 = 2000.;
/// A sink that gets nothing for so long is silent until audio arrives that is less late.
const QUIET_MS: f64 = 450.;

/// Words of changing pitch, with short pauses between them and a longer one now and then.
fn speech() -> Vec<f32> {
    let mut phase = 0.;
    (0..PACKETS * RATE / 100)
        .map(|n| {
            let t = n as f64 / RATE as f64;
            phase += (120. + 30. * (t * 2.1).sin() + 15. * (t * 7.3).sin()) / RATE as f64;
            let word = t % 0.6 / 0.45;
            let spoken = word < 1. && t % 7. < 5.8;
            let level = if spoken { (word * TAU / 2.).sin() } else { 0. };
            let voice: f64 = (1..=12)
                .map(|k| (phase * TAU * f64::from(k)).sin() / f64::from(k))
                .sum();
            (voice * level * 0.2) as f32
        })
        .collect()
}
fn delays(csv: &str) -> Vec<f64> {
    csv.lines()
        .filter_map(|row| row.parse().ok())
        .take(PACKETS)
        .collect()
}
/// How long after the recording each packet can be heard at the earliest, in ms.
fn audible_after(delays: &[f64]) -> Vec<f64> {
    let shortest = delays.iter().copied().fold(f64::MAX, f64::min);
    let sent = |n: usize| (n + 1) as f64 * 10.;
    let mut order: Vec<_> = (0..delays.len()).collect();
    order.sort_by(|a, b| (sent(*a) + delays[*a]).total_cmp(&(sent(*b) + delays[*b])));
    let mut after = delays.to_vec();
    let mut waiting = vec![];
    let (mut before, mut quiet) = (0., false);
    for n in order {
        let now = sent(n) + delays[n];
        // The receiver knows the time of an arrival to 10 ms.
        quiet |= now - before > QUIET_MS - 20.;
        before = now;
        if quiet {
            waiting.push(n);
            if delays[n] - shortest < QUIET_MS - 10. {
                quiet = false;
                for n in waiting.drain(..) {
                    after[n] = now - sent(n);
                }
            }
        }
    }
    after
}
#[track_caller]
fn replay(csv: &str) -> (Report, f64) {
    let link = Link::parse(csv).unwrap();
    let (_, report) = render(&speech(), &link);
    // No click, wherever audio stops, returns or is played faster. Less than the smallest step
    // of 16 bits is rounding.
    assert!(report.largest_join_click < 1. / 32_768., "{report:?}");
    let too_late = |ms: &&f64| **ms > LONGEST_MS;
    let after = audible_after(&delays(csv));
    let too_late = after.iter().filter(too_late).count() as f64 * 10.;
    println!("{too_late} ms too late: {report:?}");
    (report, too_late)
}

/// Single stalls of up to 1.5 s on a link that is calm otherwise.
#[test]
fn nothing_is_lost_in_single_stalls() {
    let (report, _) = replay(include_str!("data/link-scan.csv"));
    assert_eq!(report.never_played_ms, 0.);
    assert!(report.longest_above_target_s < 8., "{report:?}");
}
/// The Studio uploads over the same Wi-Fi.
#[test]
fn a_busy_link_loses_only_what_is_two_seconds_late() {
    let (report, too_late) = replay(include_str!("data/link-busy.csv"));
    assert!(report.never_played_ms <= too_late, "{report:?}");
    // The latency returns to the target again and again.
    assert!(report.above_target_s < 30., "{report:?}");
}
/// The same with DSCP EF.
#[test]
fn a_busy_link_with_priority_loses_only_what_is_two_seconds_late() {
    let (report, too_late) = replay(include_str!("data/link-busy-ef.csv"));
    assert!(report.never_played_ms <= too_late, "{report:?}");
    assert!(report.longest_above_target_s < 8., "{report:?}");
}
#[test]
fn a_calm_link_is_left_alone() {
    let (report, _) = replay("0\n");
    assert_eq!(report.never_played_ms, 0.);
    assert_eq!((report.inserted_count, report.caught_up_ms), (0, 0.));
    assert_eq!(report.above_target_s, 0.);
    let latency = report.longest_latency_ms.unwrap();
    assert!(latency < 40.1, "{latency}");
}
