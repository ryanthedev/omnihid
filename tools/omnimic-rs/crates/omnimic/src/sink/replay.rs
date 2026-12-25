//! What a sink plays when its link delays or loses packets (`omnimic replay`). The receiver
//! and the playback are the live ones, on a simulated clock.
use super::{
    ACK_MS, Intake, LAN, Moment, Observer, Playout, RING, Reading, Shared,
    jitter::{self, Source},
};
use crate::{
    audio::{
        backend::Clock,
        playback::{BufferMut, PlaybackIo},
    },
    dsp::{
        BLOCK, RATE,
        dither::Dither,
        resample::{Resampler, hermite},
    },
    process,
};
use rtrb::RingBuffer;
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    fs, io,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

/// Samples that the device asks for at once.
const CALLBACK: usize = 512;
const PACKET_NS: u64 = 10_000_000;
/// The receiver wakes this often even if nothing arrives.
const IDLE_NS: u64 = ACK_MS / 2 * 1_000_000;
/// The sink runs for longer than this before a recording starts.
const START_NS: u64 = 1_000_000_000;
/// Latency above the target that is reported, in samples.
const EXCESS: u64 = RATE as u64 / 10;
/// How far after a join the output and the input are compared, in samples.
const NEARBY: usize = 3 * BLOCK;
/// The input is compared a little further, because the resampler moves the output by a few samples.
const SLACK: usize = 32;
/// Positions between two samples at which the input is read as well. Drift correction reads it
/// anywhere, and the same sound then has other steps, a few percent larger at times.
const POSITIONS: u8 = 8;
/// Rounding in the dither, the buffer and the resampler.
const ROUNDING: f32 = 2. / 32_768.;
const LONGEST_DELAY_MS: f64 = 60_000.;

/// The delay of each packet in microseconds, or `None` if it never arrives. Repeats forever.
#[derive(Debug, Clone, PartialEq)]
pub struct Link(Vec<Option<u64>>);
impl Link {
    /// One row for each 10 ms packet: milliseconds or `lost`. Lines with `#` and the title
    /// `delay_ms` are skipped.
    pub fn parse(csv: &str) -> io::Result<Self> {
        let rows = csv
            .lines()
            .map(str::trim)
            .enumerate()
            .filter(|(_, row)| !row.is_empty() && !row.starts_with('#') && *row != "delay_ms");
        let delays = rows
            .map(|(i, row)| {
                if row == "lost" {
                    return Ok(None);
                }
                match row.parse::<f64>() {
                    Ok(ms) if (0. ..=LONGEST_DELAY_MS).contains(&ms) => {
                        Ok(Some((ms * 1000.).round() as u64))
                    }
                    _ => Err(invalid(format!(
                        "line {}: expected 0 to {LONGEST_DELAY_MS} ms or \"lost\", not {row:?}",
                        i + 1
                    ))),
                }
            })
            .collect::<io::Result<Vec<_>>>()?;
        if delays.is_empty() {
            return Err(invalid("the link has no packets".into()));
        }
        Ok(Self(delays))
    }
    fn delay_us(&self, packet: u64) -> Option<u64> {
        self.0[(packet % self.0.len() as u64) as usize]
    }
    fn arrival_ns(&self, packet: u64) -> Option<u64> {
        Some(sent_ns(packet) + self.delay_us(packet)? * 1000)
    }
}
fn invalid(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}
/// A packet leaves when its last sample was recorded.
fn sent_ns(packet: u64) -> u64 {
    (packet + 1) * PACKET_NS
}

/// Latency is the time from recording a sample to hearing it, for those that were heard. What
/// playback merged with its neighbours in order to catch up was heard, too, but faster.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// Input that was not heard.
    pub never_played_ms: f64,
    /// Input that was merged with its neighbours.
    pub caught_up_ms: f64,
    /// Silence or concealment between the first and the last input that was heard.
    pub inserted_ms: f64,
    pub inserted_count: u64,
    /// Time with more than 100 ms above the buffer's target and the link's shortest delay.
    pub above_target_s: f64,
    /// The longest part of that without a break.
    pub longest_above_target_s: f64,
    pub longest_latency_ms: Option<f64>,
    pub mean_latency_ms: Option<f64>,
    /// The largest difference of neighbouring samples where the output leaves the
    /// continuous recording or returns to it. Full scale is 1.
    pub largest_join_step: f64,
    /// By how much a step in the output within 10 ms after a join, or during an insertion,
    /// exceeds the largest one of the input nearby. Full scale is 1.
    pub largest_join_excess: f64,
    /// The same, but the input is also read between its samples, as drift correction does it
    /// everywhere. What is left was made by the join.
    pub largest_join_click: f64,
}

#[derive(Clone)]
struct SimClock(Arc<AtomicU64>);
impl SimClock {
    /// `ns` since the recording started.
    fn set(&self, ns: u64) {
        self.0.store(START_NS + ns, Ordering::Relaxed);
    }
}
impl Clock for SimClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn continuous_ns(&self) -> u64 {
        self.now_ns()
    }
}

/// Something else than the recording. It only counts if more of the recording follows.
#[derive(Default)]
struct Hole {
    silent: u64,
    step: f64,
    cut: Option<u64>,
    start: u64,
}
/// Where the output leaves the continuous recording and is back in it.
struct Join {
    output: (u64, u64),
    /// The last input before it, and the first one after it.
    input: (u64, u64),
}
/// Follows every sample of the recording to the output.
#[derive(Default)]
struct Heard {
    /// Whether each input sample was played or merged.
    played: Vec<bool>,
    merged: u64,
    /// The link's shortest delay, in samples.
    shortest: u64,
    /// Source and value of what was rendered, but did not reach the output yet.
    pending: VecDeque<(Option<Source>, i16)>,
    /// The value that reached the output last.
    value: i16,
    outputs: u64,
    last: Option<u64>,
    /// Since the output left the recording.
    hole: Option<Hole>,
    /// Something recorded after the input was played.
    ended: bool,
    inserted: u64,
    insertions: u64,
    /// The largest step at a join, where the resampler only delays the samples.
    step: f64,
    /// Outputs from which on rendered audio was dropped.
    cuts: Vec<u64>,
    joins: Vec<Join>,
    above: u64,
    /// The current and the longest time above the target.
    above_run: u64,
    above_longest: u64,
    longest: u64,
    total: u64,
}
impl Heard {
    /// The output sample `at` is `source`, or silence, with this value.
    fn sample(&mut self, source: Option<Source>, value: i16, at: u64, target: u64) {
        let before = std::mem::replace(&mut self.value, value);
        let step = (f64::from(value) - f64::from(before)).abs() / 32_768.;
        let Some(Source {
            timestamp: source,
            merged,
        }) = source
        else {
            if self.last.is_some() {
                let start = || Hole {
                    step,
                    start: at,
                    ..Hole::default()
                };
                self.hole.get_or_insert_with(start).silent += 1;
            }
            return;
        };
        for n in source - merged..source {
            if let Some(played) = self.played.get_mut(n as usize) {
                *played = true;
                self.merged += 1;
            }
        }
        let Some(played) = self.played.get_mut(source as usize) else {
            self.ended = true;
            self.last = None;
            self.hole = None;
            return;
        };
        *played = true;
        let hole_start = self.hole.as_ref().map(|hole| hole.start);
        if let Some(last) = self.last
            && (hole_start.is_some() || last + 1 != source)
        {
            self.joins.push(Join {
                output: (hole_start.unwrap_or(at), at),
                input: (last, source),
            });
        }
        if let Some(hole) = self.hole.take() {
            self.inserted += hole.silent;
            self.insertions += u64::from(hole.silent > 0);
            self.step = self.step.max(hole.step).max(step);
            self.cuts.extend(hole.cut);
        } else if self.last.is_some_and(|last| last + 1 != source) {
            self.step = self.step.max(step);
        }
        self.last = Some(source);
        let latency = at - source;
        if latency > self.shortest + target + EXCESS {
            self.above += 1;
            self.above_run += 1;
            self.above_longest = self.above_longest.max(self.above_run);
        } else {
            self.above_run = 0;
        }
        self.longest = self.longest.max(latency);
        self.total += latency;
    }
    /// The largest step from the start of `join` on beyond those of the input that can be heard
    /// there. What a voice that stops goes on with is taken from up to 30 ms before.
    /// The input is read at so many `positions` for each sample.
    fn excess(join: &Join, input: &[f32], output: &[f32], positions: u8) -> f32 {
        fn part(samples: &[f32], from: usize, to: usize) -> &[f32] {
            samples.get(from..samples.len().min(to)).unwrap_or_default()
        }
        let expected = |at: u64| {
            let (at, around) = (at as usize, NEARBY + SLACK);
            let near = part(input, at.saturating_sub(around), at + around);
            let steps = near.array_windows().flat_map(|w: &[f32; 5]| {
                let [a, b, c, d, e] = w.map(f64::from);
                (0..positions).map(move |n| {
                    let position = f64::from(n) / f64::from(positions);
                    let step = hermite([b, c, d, e], position) - hermite([a, b, c, d], position);
                    step.abs() as f32
                })
            });
            steps.fold(0., f32::max)
        };
        let expected = expected(join.input.0).max(expected(join.input.1));
        let (start, end) = (join.output.0 as usize, join.output.1 as usize);
        let heard = part(output, start - 1, end + BLOCK - SLACK);
        let steps = heard.windows(2).map(|w| (w[1] - w[0]).abs());
        steps.fold(0., f32::max) - expected - ROUNDING
    }
    fn report(&self, input: &[f32], output: &[f32]) -> Report {
        let ms = |samples: u64| samples as f64 * 1000. / f64::from(RATE);
        let heard = self.played.iter().filter(|x| **x).count() as u64;
        let timed = heard - self.merged;
        let cut = |at: &u64| {
            let at = *at as usize;
            f64::from((output[at] - output[at - 1]).abs())
        };
        let any = |x: f64| (heard > 0).then_some(x);
        let excess = |positions| {
            let excess = |join| f64::from(Self::excess(join, input, output, positions));
            self.joins.iter().map(excess).fold(0., f64::max)
        };
        Report {
            never_played_ms: ms(self.played.len() as u64 - heard),
            caught_up_ms: ms(self.merged),
            inserted_ms: ms(self.inserted),
            inserted_count: self.insertions,
            above_target_s: ms(self.above) / 1000.,
            longest_above_target_s: ms(self.above_longest) / 1000.,
            longest_latency_ms: any(ms(self.longest)),
            mean_latency_ms: any(ms(self.total) / timed.max(1) as f64),
            largest_join_step: self.cuts.iter().map(cut).fold(self.step, f64::max),
            largest_join_excess: excess(1),
            largest_join_click: excess(POSITIONS),
        }
    }
}

#[derive(Clone)]
struct Tracker(Arc<Mutex<Heard>>);
impl Tracker {
    fn get(&self) -> MutexGuard<'_, Heard> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
impl Observer for Tracker {
    fn rendered(&mut self, source: Option<Source>, value: i16) {
        self.get().pending.push_back((source, value));
    }
    fn played(&mut self, read: usize, written: usize, target: usize) {
        let mut heard = self.get();
        for i in 0..read {
            let (source, value) = heard.pending.pop_front().unwrap_or_default();
            let at = heard.outputs + i.min(written) as u64 + Resampler::LATENCY as u64;
            heard.sample(source, value, at, target as u64);
        }
        heard.outputs += written as u64;
    }
    fn cut(&mut self) {
        let mut heard = self.get();
        heard.pending.clear();
        heard.value = 0;
        if heard.last.is_some() {
            let now = heard.outputs;
            let start = || Hole {
                start: now,
                ..Hole::default()
            };
            let hole = heard.hole.get_or_insert_with(start);
            hole.cut.get_or_insert(now);
        }
    }
}

/// The receive thread and what the link still holds.
struct Receiver<'a> {
    clock: SimClock,
    intake: Intake<SimClock>,
    link: &'a Link,
    pcm: &'a [i16],
    /// Arrival and number of each packet that is on its way.
    travelling: BinaryHeap<Reverse<(u64, u64)>>,
    next: u64,
    woke_ns: u64,
}
impl Receiver<'_> {
    /// Every wake-up until `now`: when something arrives, and otherwise when idle.
    fn run(&mut self, now: u64) {
        while sent_ns(self.next) <= now {
            if let Some(arrival) = self.link.arrival_ns(self.next) {
                self.travelling.push(Reverse((arrival, self.next)));
            }
            self.next += 1;
        }
        loop {
            let idle = self.woke_ns + IDLE_NS;
            let first = self.travelling.peek();
            let wake = first.map_or(idle, |Reverse((arrival, _))| idle.min(*arrival));
            if wake > now {
                return;
            }
            self.woke_ns = wake;
            self.clock.set(wake);
            self.receive();
        }
    }
    /// Read all that has arrived.
    fn receive(&mut self) {
        let mut reading = Reading::default();
        let (travelling, now) = (&mut self.travelling, self.woke_ns);
        let mut arrived = || {
            let Reverse((arrival, _)) = travelling.peek()?;
            if *arrival > now {
                return None;
            }
            travelling.pop().map(|Reverse((_, packet))| packet)
        };
        while let Some((packet, read_us)) = self.intake.read(&mut reading, &mut arrived) {
            let timestamp = packet * BLOCK as u64;
            // The microphone goes on after the recording, with silence.
            let samples = || {
                let mut samples = [0; jitter::FRAME];
                let rest = self.pcm.get(timestamp as usize..).unwrap_or_default();
                for (sample, x) in samples.iter_mut().zip(rest) {
                    *sample = *x;
                }
                samples
            };
            self.intake.audio(&reading, 1, timestamp, samples, read_us);
        }
        self.intake.finish(reading);
    }
}

/// What an app hears from the moment the recording starts, until it has heard the end.
pub fn render(input: &[f32], link: &Link) -> (Vec<f32>, Report) {
    let mut pcm = vec![0; input.len()];
    Dither::new(1).process(input, &mut pcm);
    let packets = input.len().div_ceil(BLOCK) as u64;
    let settled = (0..packets).map(|n| link.arrival_ns(n).unwrap_or_else(|| sent_ns(n)));
    let settled = settled.max().unwrap_or(0);
    let shortest = (0..packets).filter_map(|n| link.delay_us(n)).min();

    let clock = SimClock(Arc::default());
    clock.set(0);
    let (producer, consumer) = RingBuffer::new(RING);
    let shared = Arc::new(Shared::default());
    let tracker = Tracker(Arc::new(Mutex::new(Heard {
        played: vec![false; input.len()],
        shortest: shortest.unwrap_or(0) * u64::from(RATE) / 1_000_000,
        ..Heard::default()
    })));
    let playout = Playout::observed(
        LAN,
        consumer,
        Arc::clone(&shared),
        clock.clone(),
        tracker.clone(),
    );
    let (mut io, _) = PlaybackIo::new(Box::new(playout));
    let mut receiver = Receiver {
        intake: Intake::new(clock.clone(), producer, Moment::now(&clock)),
        clock: clock.clone(),
        link,
        pcm: &pcm,
        travelling: BinaryHeap::new(),
        next: 0,
        woke_ns: 0,
    };
    shared.raise(1, true);

    let mut output = Vec::with_capacity(input.len() + RATE as usize);
    // One more callback after the end, because the resampler holds back two samples.
    let mut remaining = None;
    while remaining != Some(0) {
        let start = output.len();
        let now = start as u64 * 1_000_000_000 / u64::from(RATE);
        receiver.run(now);
        clock.set(now);
        output.resize(start + CALLBACK, 0.);
        io.render(&mut [BufferMut {
            data: &mut output[start..],
            channels: 1,
        }]);
        let nothing_left = || tracker.get().ended || shared.depth.load(Ordering::Relaxed) == 0;
        remaining = match remaining {
            None if now >= settled && nothing_left() => Some(1),
            None => None,
            Some(n) => Some(n - 1),
        };
    }
    let report = tracker.get().report(input, &output);
    (output, report)
}

/// Write to `output` what is heard of `input` over the link in the CSV file `link`.
pub fn replay(input: &Path, link: &Path, output: &Path) -> io::Result<Report> {
    process::validate_destinations(link, &[output])?;
    let delays = Link::parse(&fs::read_to_string(link)?)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", link.display())))?;
    process::convert(input, output, |source| Ok(render(source, &delays)), |_| {})
}

pub fn run_cli(input: &Path, link: &Path, output: &Path, as_json: bool) -> io::Result<String> {
    let report = replay(input, link, output)?;
    if as_json {
        return serde_json::to_string_pretty(&report).map_err(io::Error::other);
    }
    let latency = |ms: Option<f64>| ms.map_or("none".into(), |ms| format!("{ms:.1} ms"));
    Ok(format!(
        "never played    {:.1} ms\n\
         played faster   {:.1} ms\n\
         inserted        {:.1} ms in {} places\n\
         above target    {:.1} s, at most {:.1} s at once\n\
         longest latency {}\n\
         mean latency    {}\n\
         largest step    {:.4}, {:.4} more than in the input nearby, {:.4} of it a click",
        report.never_played_ms,
        report.caught_up_ms,
        report.inserted_ms,
        report.inserted_count,
        report.above_target_s,
        report.longest_above_target_s,
        latency(report.longest_latency_ms),
        latency(report.mean_latency_ms),
        report.largest_join_step,
        report.largest_join_excess,
        report.largest_join_click,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Half a second of a constant.
    const PACKETS: usize = 50;
    fn play(link: &Link) -> (Vec<f32>, Report) {
        render(&[0.25; PACKETS * BLOCK], link)
    }
    /// Delays in ms, also for the silence after the recording.
    fn link(delay: impl Fn(usize) -> Option<u64>) -> Link {
        Link((0..2 * PACKETS).map(|n| Some(delay(n)? * 1000)).collect())
    }
    #[track_caller]
    fn near(value: impl Into<Option<f64>>, expected: f64) {
        let value = value.into().expect("nothing was heard");
        assert!((value - expected).abs() < 0.1, "{value}, not {expected}");
    }
    /// The target of 30 ms is there when packet 2 arrives, 30 ms after the start. The callback
    /// at 32 ms gives the device the rest of the 4th silent block, which ends at 40 ms.
    const CALM_MS: f64 = 40.;

    #[test]
    fn a_calm_link_changes_nothing() {
        let input: Vec<_> = (0..PACKETS * BLOCK - 7)
            .map(|n| (n as f32 * 0.005).sin() / 2.)
            .collect();
        let (output, report) = render(&input, &link(|_| Some(0)));
        assert_eq!(report.never_played_ms, 0.);
        assert_eq!((report.inserted_ms, report.inserted_count), (0., 0));
        assert_eq!((report.above_target_s, report.largest_join_step), (0., 0.));
        near(report.longest_latency_ms, CALM_MS);
        near(report.mean_latency_ms, CALM_MS);
        // The output is the input 40 ms later, faded in, and complete. Drift correction moves it
        // by a fraction of a sample, so the last ones are mixed with the silence after them.
        let start = 4 * BLOCK + Resampler::LATENCY;
        assert!(output[..start].iter().all(|x| *x == 0.));
        assert!(output.len() >= start + input.len());
        let inner = 96..input.len() - 2;
        for (x, y) in input[inner.clone()].iter().zip(&output[start..][inner]) {
            assert!((x - y).abs() < 1e-3, "{x} became {y}");
        }
    }
    #[test]
    fn lost_packets_are_replaced_by_as_much_silence() {
        let (output, report) = play(&link(|n| (!matches!(n, 20 | 30 | 31)).then_some(0)));
        near(report.never_played_ms, 30.);
        near(report.inserted_ms, 30.);
        assert_eq!(report.inserted_count, 2);
        near(report.longest_latency_ms, CALM_MS);
        near(report.mean_latency_ms, CALM_MS);
        assert_eq!(report.above_target_s, 0.);
        // Each join is the start of a 2 ms fade from the level before it.
        assert_eq!(report.largest_join_step, 0.);
        // Packet 30 would have been heard here.
        let hole = 34 * BLOCK;
        assert!((output[hole] - 0.25).abs() < 1e-3);
        assert!(
            output[hole + 100..hole + 2 * BLOCK]
                .iter()
                .all(|x| *x == 0.)
        );
        assert!((output[hole + 2 * BLOCK + 100] - 0.25).abs() < 1e-3);
    }
    /// A delay that never changes needs no larger target, and is none of the excess.
    #[test]
    fn latency_includes_the_delay_of_the_link() {
        let (_, report) = play(&link(|_| Some(150)));
        // Packet 2 arrives at 180 ms, in the 19th block.
        near(report.longest_latency_ms, 190.);
        near(report.mean_latency_ms, 190.);
        assert_eq!(report.above_target_s, 0.);
        assert_eq!((report.never_played_ms, report.inserted_count), (0., 0));
    }
    /// The first packet shows what the link can do. The others are 200 ms later, and what is
    /// constant for less than 1.6 s does not raise the target. The first one waits 12 callbacks
    /// for the others, so it is too late as well.
    #[test]
    fn late_audio_is_above_the_target() {
        let (_, report) = play(&link(|n| Some(if n == 0 { 0 } else { 200 })));
        near(report.never_played_ms, 0.);
        near(report.above_target_s * 1000., PACKETS as f64 * 10.);
        assert_eq!(report.inserted_count, 1);
    }
    /// Packets 20 to 25 arrive together, when packet 25 is sent. Playback runs dry meanwhile, and
    /// then goes on with packet 20.
    #[test]
    fn a_stall_ends_in_a_burst() {
        let stall = link(|n| {
            Some(
                if (20..=25).contains(&n) {
                    25 - n as u64
                } else {
                    0
                } * 10,
            )
        });
        let (_, report) = play(&stall);
        assert_eq!(report.never_played_ms, 0.);
        assert_eq!(report.inserted_count, 1);
        // Everything after the silence is as much later.
        near(report.longest_latency_ms, CALM_MS + report.inserted_ms);
        let after = (PACKETS - 20) as f64 / PACKETS as f64;
        near(report.mean_latency_ms, CALM_MS + report.inserted_ms * after);
    }
    /// Packets 10 to 40 arrive together at 410 ms. Nothing is lost: playback goes on where it
    /// stopped, and leaves out enough to be back at the target.
    #[test]
    fn audio_from_a_long_stall_is_played_faster() {
        let stall = |n| 40_u64.saturating_sub(n as u64) * 10;
        let tone: Vec<_> = (0..400 * BLOCK)
            .map(|n| (n as f32 * 0.02).sin() / 2.)
            .collect();
        let delays = (0..800).map(|n| Some(if n < 10 { 0 } else { stall(n) * 1000 }));
        let (_, report) = render(&tone, &Link(delays.collect()));
        assert_eq!(report.never_played_ms, 0.);
        assert_eq!(report.inserted_count, 1);
        let late = report.longest_latency_ms.unwrap() - CALM_MS;
        assert!((270. ..320.).contains(&late), "{report:?}");
        assert!(report.caught_up_ms > late - 40., "{report:?}");
        // It hurries by a quarter at most, so that takes a second, and not much longer.
        let took = report.longest_above_target_s;
        assert!((0.7..1.6).contains(&took), "{report:?}");
        assert_eq!(report.largest_join_excess, 0.);
    }
    #[test]
    fn packets_that_overtake_each_other_are_played_in_order() {
        let (_, report) = play(&link(|n| Some(if n % 10 == 5 { 15 } else { 0 })));
        assert_eq!((report.never_played_ms, report.inserted_count), (0., 0));
    }
    #[test]
    fn nothing_arrives() {
        let (output, report) = play(&Link(vec![None]));
        assert!(output.iter().all(|x| *x == 0.));
        near(report.never_played_ms, PACKETS as f64 * 10.);
        assert_eq!((report.inserted_ms, report.inserted_count), (0., 0));
        assert_eq!(
            (report.longest_latency_ms, report.mean_latency_ms),
            (None, None)
        );
        assert_eq!(render(&[], &Link(vec![None])).1.never_played_ms, 0.);
    }
    /// Made-up playback, so that each number is another one.
    #[test]
    fn every_number_is_counted_from_the_samples() {
        let mut heard = Heard {
            played: vec![false; 960],
            shortest: 48,
            ..Heard::default()
        };
        let mut at = 480;
        let mut play = |source: Option<u64>, value: i16, n: u64| {
            for i in 0..n {
                let source = source.map(|s| Source {
                    timestamp: s + i,
                    merged: 0,
                });
                heard.sample(source, value, at, 480);
                at += 1;
            }
        };
        play(None, 0, 480); // Before the recording is no hole.
        play(Some(0), 16_384, 96); // 960 samples later.
        play(None, 8192, 4800);
        play(Some(96), -4096, 384); // 5760 later, which is above 48 + 480 + 4800.
        play(Some(720), 4096, 240); // 5520 later, after a cut of 240 samples.
        play(Some(960), 32_767, 480); // The recording ended.
        play(None, 0, 480);
        assert!(heard.ended);

        // The steps are 0.5, which is no join, then 0.25, 0.375 and 0.25.
        let mut output = [vec![0.; 1000], vec![-0.4375; 1000]].concat();
        // In the silence there is a step of 0.5, but the input nearby has one of 0.375.
        output.resize(7000, -0.4375);
        output[3000] = 0.0625;
        let mut input = [0.; 960];
        input[500] = 0.375;
        let report = heard.report(&input, &output);
        assert_eq!(
            report,
            Report {
                never_played_ms: 5.,
                caught_up_ms: 0.,
                inserted_ms: 100.,
                inserted_count: 1,
                above_target_s: 0.013,
                longest_above_target_s: 0.013,
                longest_latency_ms: Some(120.),
                mean_latency_ms: Some((96. * 20. + 384. * 120. + 240. * 115.) / 720.),
                largest_join_step: 0.375,
                largest_join_excess: f64::from(0.125 - ROUNDING),
                // Between its samples, the largest step of the input is a little larger.
                largest_join_click: report.largest_join_click,
            }
        );
        assert!((0.12..0.122).contains(&report.largest_join_click));
        // Dropped audio leaves a step in the output that nothing rendered shows.
        heard.cuts.push(1000);
        assert_eq!(heard.report(&input, &output).largest_join_step, 0.4375);
    }
    #[test]
    fn links_are_read_strictly() {
        let link = Link::parse("# measured\ndelay_ms\n1.5\r\nlost\n\n20\n").unwrap();
        assert_eq!(link, Link(vec![Some(1500), None, Some(20_000)]));
        assert_eq!(link.delay_us(3), Some(1500));
        assert_eq!(link.arrival_ns(5), Some(80_000_000));
        for bad in ["", "delay_ms\n", "-1", "NaN", "inf", "1e9", "Lost", "3,4"] {
            assert!(Link::parse(bad).is_err(), "{bad:?}");
        }
        for measured in [
            include_str!("../../tests/data/link-scan.csv"),
            include_str!("../../tests/data/link-busy.csv"),
            include_str!("../../tests/data/link-busy-ef.csv"),
        ] {
            assert!(Link::parse(measured).unwrap().0.len() > 7_000);
        }
    }
    #[test]
    fn equal_runs_write_equal_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut wav = hound::WavWriter::create(path("in.wav"), spec).unwrap();
        for n in 0..PACKETS * BLOCK {
            wav.write_sample((n * n % 20_011) as i16).unwrap();
        }
        wav.finalize().unwrap();
        fs::write(path("link.csv"), "delay_ms\n3\n90.5\n80\nlost\n0\n7\n12\n").unwrap();
        let run = |name| replay(&path("in.wav"), &path("link.csv"), &path(name)).unwrap();
        let report = run("a.wav");
        assert!(report.inserted_count > 0);
        assert_eq!(report, run("b.wav"));
        assert_eq!(
            fs::read(path("a.wav")).unwrap(),
            fs::read(path("b.wav")).unwrap()
        );

        let clobber = replay(&path("in.wav"), &path("link.csv"), &path("link.csv"));
        assert!(clobber.is_err());
        assert!(
            fs::read_to_string(path("link.csv"))
                .unwrap()
                .starts_with("delay_ms")
        );
    }
}
