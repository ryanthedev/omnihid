//! Says when audio dropped out, where, and what the counters point to.
use crate::{
    logger::timestamp,
    losses::{Count, Losses, Peak, Totals},
    transport::{Log, lock},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

pub const INTERVAL: Duration = Duration::from_secs(10);
/// How far back `status` and `diag` look.
pub const RECENT: Duration = Duration::from_secs(3600);
/// Longer than any pause that is normal between frames, packets or looks at the socket, and
/// as long as the least audio that a sink buffers.
const PAUSE_US: u64 = 30_000;
/// By how much the sink's gap must exceed the others to be the link's.
const MARGIN_US: u64 = 20_000;
/// With this many missing frames in an interval, the microphone is gone altogether.
const MIC_GONE: u64 = 900;

/// Where the counters of an interval point to. More than one may apply. It is evidence and
/// no proof: `Unclear` means that no counter explains what the sink heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Sender,
    Link,
    Sink,
    Unclear,
}
impl Origin {
    pub const ALL: [Self; 4] = [Self::Sender, Self::Link, Self::Sink, Self::Unclear];
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sender => "sender",
            Self::Link => "link",
            Self::Sink => "sink",
            Self::Unclear => "unclear",
        }
    }
    /// `before` is the previous interval: a gap at its end may show at the sink only now.
    fn of(now: &Totals, before: &Totals) -> Vec<Self> {
        let any = |counts: &[Count]| counts.iter().any(|c| now.count(*c) > 0);
        let sent = |t: &Totals| t.peak_us(Peak::SendGap).max(t.peak_us(Peak::Lateness));
        let send_gap = sent(now).max(sent(before));
        let arrival_gap = now.peak_us(Peak::ArrivalGap);
        let sink_pause = now.peak_us(Peak::SinkPause);
        let heard = any(&[
            Count::Underruns,
            Count::ConcealedSamples,
            Count::DiscardedSamples,
            Count::Overflows,
            Count::Late,
            Count::Lost,
        ]);
        let mut origins = Vec::new();
        if any(&[
            Count::DenoiserMisses,
            Count::MicGaps,
            Count::RingDrops,
            Count::LateSends,
            Count::StaleDrops,
            Count::RouteDrops,
            Count::LocalTrims,
            Count::LocalUnderruns,
        ]) || heard && send_gap >= PAUSE_US
        {
            origins.push(Self::Sender);
        }
        if any(&[Count::Lost, Count::SendErrors, Count::Unsent])
            || heard
                && arrival_gap >= PAUSE_US
                && arrival_gap > send_gap.max(sink_pause) + MARGIN_US
        {
            origins.push(Self::Link);
        }
        if heard && sink_pause >= PAUSE_US {
            origins.push(Self::Sink);
        }
        if origins.is_empty() {
            origins.push(Self::Unclear);
        }
        origins
    }
}

struct Record {
    at: SystemTime,
    /// Empty if nothing dropped out.
    origins: Vec<Origin>,
    totals: Totals,
}
/// The dropouts of one receiver during the last hour, and intervals in which it caught up.
#[derive(Default)]
pub struct Recent(Mutex<VecDeque<Record>>);
impl Recent {
    fn push(&self, record: Record) {
        let mut records = lock(&self.0);
        let old = |r: &Record| record.at.duration_since(r.at).is_ok_and(|age| age > RECENT);
        while records.front().is_some_and(old) {
            records.pop_front();
        }
        records.push_back(record);
    }
    /// In how many intervals audio dropped out, altogether and by origin.
    pub fn json(&self, now: SystemTime) -> Value {
        let records = lock(&self.0);
        let age = |r: &Record| now.duration_since(r.at).unwrap_or_default();
        let recent: Vec<_> = records.iter().filter(|r| age(r) <= RECENT).collect();
        let sum = |ms: fn(&Totals) -> u64| recent.iter().map(|r| ms(&r.totals)).sum::<u64>();
        let dropouts = || recent.iter().filter(|r| !r.origins.is_empty());
        let mut json = json!({
            "intervals": dropouts().count(),
            "concealed_ms": sum(Totals::concealed_ms),
            "discarded_ms": sum(Totals::discarded_ms),
            "caught_up_ms": sum(Totals::caught_up_ms),
            "last_s_ago": dropouts().next_back().map(|r| age(r).as_secs()),
        });
        for origin in Origin::ALL {
            let count = recent.iter().filter(|r| r.origins.contains(&origin));
            json[origin.as_str()] = count.count().into();
        }
        json
    }
}

struct Watched {
    name: String,
    local: bool,
    losses: Arc<Losses>,
    totals: Totals,
    /// The previous interval.
    before: Totals,
}
/// Writes at most one line per receiver and interval, and none when nothing went wrong.
pub struct Monitor {
    watched: Vec<Watched>,
    log: Log,
}
impl Monitor {
    pub fn new(log: Log) -> Self {
        Self {
            watched: Vec::new(),
            log,
        }
    }
    /// `local` is the Studio's own microphone, which has neither a link nor a sink.
    pub fn watch(&mut self, name: &str, local: bool, losses: Arc<Losses>) {
        self.watched.push(Watched {
            name: name.into(),
            local,
            totals: losses.interval(),
            before: Totals::default(),
            losses,
        });
    }
    /// Report the interval of length `length` that ends `now`.
    pub fn tick(&mut self, now: SystemTime, length: Duration, load: Option<f64>) -> io::Result<()> {
        for w in &mut self.watched {
            let totals = w.losses.interval();
            let interval = totals.since(&w.totals);
            w.totals = totals;
            let before = std::mem::replace(&mut w.before, interval);
            // A microphone that stays away is reported once. The capture log says why.
            let gone = |t: &Totals| t.count(Count::MicGaps) >= MIC_GONE;
            let record = |origins| Record {
                at: now,
                origins,
                totals: interval,
            };
            if interval.is_quiet() && interval.caught_up_ms() > 0 {
                w.losses.recent.push(record(Vec::new()));
            }
            if interval.is_quiet() || gone(&interval) && gone(&before) {
                continue;
            }
            let origins = Origin::of(&interval, &before);
            let names: Vec<_> = origins.iter().map(|o| o.as_str()).collect();
            // The time makes every line unique, so the logger never takes it for a repeat.
            (self.log)(&format!(
                "dropouts {} from {} for {:.1} s, points to {}: {}; load {}",
                w.name,
                timestamp(now.checked_sub(length).unwrap_or(now))?,
                length.as_secs_f64(),
                names.join("+"),
                if w.local {
                    interval.local_text()
                } else {
                    interval.remote_text()
                },
                load.map_or("unknown".into(), |l| format!("{l:.2}")),
            ));
            w.losses.recent.push(record(origins));
        }
        Ok(())
    }
}

/// The load average over one minute.
pub fn load_average() -> Option<f64> {
    let mut load = [0.; 1];
    // SAFETY: writes at most one value to an array of one.
    let count = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    (count == 1).then_some(load[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Logging, router::file_log};

    fn origins(counts: &[Count], peaks: &[(Peak, u64)]) -> Vec<Origin> {
        let losses = Losses::default();
        counts.iter().for_each(|c| losses.add(*c, 1));
        peaks.iter().for_each(|(p, ms)| losses.peak(*p, ms * 1000));
        Origin::of(&losses.totals(), &Totals::default())
    }
    #[test]
    fn a_late_link_and_a_late_sender_look_different() {
        use Origin::*;
        use Peak::*;
        let gap = [Count::Underruns, Count::ConcealedSamples];
        // The same hole at the sink, with different causes.
        assert_eq!(
            origins(&gap, &[(ArrivalGap, 120), (SendGap, 12), (SinkPause, 11)]),
            [Link]
        );
        assert_eq!(
            origins(&gap, &[(ArrivalGap, 120), (SendGap, 115), (SinkPause, 11)]),
            [Sender]
        );
        assert_eq!(
            origins(&gap, &[(ArrivalGap, 120), (SendGap, 12), (SinkPause, 118)]),
            [Sink]
        );
        assert_eq!(
            origins(&gap, &[(ArrivalGap, 20), (SendGap, 12), (SinkPause, 11)]),
            [Unclear]
        );
        assert_eq!(origins(&[Count::DenoiserMisses], &[]), [Sender]);
        assert_eq!(
            origins(&[Count::Lost, Count::RingDrops], &[]),
            [Sender, Link]
        );
        // The sender paused just before the previous interval ended.
        let paused = Losses::default();
        paused.peak(SendGap, 120_000);
        let now = Losses::default();
        now.add(Count::Underruns, 1);
        now.peak(ArrivalGap, 120_000);
        assert_eq!(Origin::of(&now.totals(), &paused.totals()), [Sender]);
    }
    #[test]
    fn one_line_per_affected_receiver_and_none_when_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omnimic.log");
        let mut monitor = Monitor::new(file_log(path.clone(), Logging::default()));
        let [ska, vana, mac] = ["ska", "vana", "mac"].map(|name| {
            let losses = Arc::new(Losses::default());
            monitor.watch(name, name == "mac", Arc::clone(&losses));
            losses
        });
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut ticks = 0;
        let mut lines = || {
            ticks += 1;
            monitor
                .tick(start + INTERVAL * ticks, INTERVAL, Some(52.1))
                .unwrap();
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let _ = std::fs::remove_file(&path);
            text.lines().map(String::from).collect::<Vec<_>>()
        };
        // An absent remote and mere peaks are no dropouts.
        vana.ring_full();
        ska.peak(Peak::ArrivalGap, 25_000);
        assert!(lines().is_empty());
        // Nor is audio that was only played faster, but it is remembered.
        ska.add(Count::CaughtUpSamples, 48 * 30);
        assert!(lines().is_empty());
        let caught_up = ska.recent.json(start + INTERVAL * 2);
        assert_eq!(
            [&caught_up["caught_up_ms"], &caught_up["intervals"]],
            [&json!(30), &json!(0)]
        );
        assert!(caught_up["last_s_ago"].is_null());

        // The same trouble again is a new line, although the logger drops repeats.
        for n in 0..3 {
            ska.add(Count::Underruns, 2);
            ska.add(Count::ConcealedSamples, 4800);
            ska.add(Count::DiscardedSamples, 960);
            ska.add(Count::CaughtUpSamples, 480);
            ska.peak(Peak::ArrivalGap, 130_000);
            let lines = lines();
            assert_eq!(lines.len(), 1, "round {n}: {lines:?}");
            for part in [
                "dropouts ska from 2027-01-15T08:0",
                " for 10.0 s, points to link: ",
                "underruns 2, concealed 100 ms, discarded 20 ms, caught up 10 ms",
                "longest arrival gap 130.0 ms",
                "load 52.10",
            ] {
                assert!(lines[0].contains(part), "{part}: {}", lines[0]);
            }
        }
        mac.add(Count::DenoiserMisses, 3);
        let local = lines();
        assert_eq!(local.len(), 1);
        assert!(local[0].contains("dropouts mac") && local[0].contains("denoiser missed 3"));
        assert!(!local[0].contains("arrival"), "{}", local[0]);

        // A missing microphone is said once, and again after it was there.
        let mut gone = || {
            ska.add(Count::MicGaps, 1000);
            lines().len()
        };
        assert_eq!([gone(), gone(), gone()], [1, 0, 0]);

        let now = start + INTERVAL * 9;
        let recent = ska.recent.json(now);
        assert_eq!(
            (&recent["intervals"], &recent["link"]),
            (&4.into(), &3.into())
        );
        assert_eq!(recent["concealed_ms"], 300);
        assert_eq!(recent["discarded_ms"], 60);
        assert_eq!(recent["caught_up_ms"], 60);
        assert_eq!(vana.recent.json(now)["intervals"], 0);
        assert_eq!(ska.recent.json(now + RECENT)["intervals"], 0);
    }
    #[test]
    fn this_mac_has_a_load_average() {
        assert!(load_average().unwrap() >= 0.);
    }
}
