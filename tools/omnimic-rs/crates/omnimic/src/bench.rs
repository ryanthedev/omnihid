//! `omnimic bench`: the cost of processing, and the quality of each remote's connection.
use crate::{
    alloc_count::heap_calls,
    control,
    denoise::{Denoiser, DenoiserConfig, warm_rnnoise_thread},
    dsp::{
        BLOCK, Frame,
        dither::Dither,
        meter::Meter,
        pipeline::{Pipeline, Settings},
    },
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fmt, io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Percentiles {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}
impl Percentiles {
    /// Nearest rank. `None` without samples.
    pub fn of(mut samples: Vec<f64>) -> Option<Self> {
        samples.sort_by(f64::total_cmp);
        let rank = |percent: usize| {
            let rank = (samples.len() * percent).div_ceil(100);
            samples.get(rank.saturating_sub(1)).copied()
        };
        Some(Self {
            p50: rank(50)?,
            p95: rank(95)?,
            p99: rank(99)?,
            max: rank(100)?,
        })
    }
}
impl fmt::Display for Percentiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.2}",
            self.p50, self.p95, self.p99, self.max
        )
    }
}

/// Maximum time to wait for an async denoiser worker to complete a steady-state hop during offline benchmarking.
const OFFLINE_SYNC_TIMEOUT: Duration = Duration::from_millis(100);
/// Longer timeout for the first hop after a `route_gen` bump (when DFN3 swaps/rebuilds its standby model).
const OFFLINE_ROUTE_CHANGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Allocation-free bounded wait for an async denoiser worker between offline benchmark frames.
/// Returns `Some(elapsed_us)` when ready, or `None` if `timeout` expired.
fn wait_for_async_sync(mut awaiting: impl FnMut() -> bool, timeout: Duration) -> Option<u64> {
    if !awaiting() {
        return Some(0);
    }
    let start = Instant::now();
    while awaiting() {
        if start.elapsed() >= timeout {
            return None;
        }
        thread::yield_now();
    }
    Some(start.elapsed().as_micros() as u64)
}

pub struct Offline {
    pub ns_per_frame: Percentiles,
    /// Heap calls while processing. `None` if they could not be counted.
    pub heap_calls: Option<u64>,
    pub missed_deadlines: u64,
    pub faulted: bool,
    /// Maximum time (us) spent waiting for an async worker to finish a hop between
    /// offline frames (outside the RT DSP frame timer).
    pub worker_wait_us_max: u64,
}
/// Time what the DSP thread does with each 10 ms frame.
pub fn offline(settings: Settings, frames: u32) -> Offline {
    offline_with_denoiser(settings, DenoiserConfig::default(), frames)
        .expect("bypass denoiser always prepares")
}

/// Time what the DSP thread does with each 10 ms frame for a specific denoiser configuration.
pub fn offline_with_denoiser(
    settings: Settings,
    denoiser: DenoiserConfig,
    frames: u32,
) -> io::Result<Offline> {
    let processor = Denoiser::new(denoiser).map_err(io::Error::other)?;
    let mut pipeline = Pipeline::with_processor(settings, processor).map_err(io::Error::other)?;
    if matches!(pipeline.processor(), Denoiser::Rnnoise(_)) {
        warm_rnnoise_thread();
    }
    let meter = Meter::new();
    let (mut noise, mut dither) = (Dither::new(7), Dither::new(1));
    let (mut frame, mut pcm) = (Frame::default(), [0_i16; BLOCK]);
    let mut times = Vec::with_capacity(frames as usize);
    let mut worker_wait_us_max = 0_u64;
    let mut sync_timed_out_ms: Option<u128> = None;
    let mut prev_route_gen: Option<u32> = None;
    let heap_calls = heap_calls(|| {
        for n in 0..frames {
            for x in &mut frame.pcm {
                *x = noise.next_lsb() as f32;
            }
            // The route moves now and then, which resets the chain.
            frame.route_gen = n / 500;
            let route_changed = prev_route_gen.replace(frame.route_gen) != Some(frame.route_gen);
            let sync_timeout = if route_changed {
                OFFLINE_ROUTE_CHANGE_TIMEOUT
            } else {
                OFFLINE_SYNC_TIMEOUT
            };
            let start = Instant::now();
            pipeline.process_frame(&mut frame);
            let _health = std::hint::black_box(pipeline.processor().health());
            meter.update(&frame.pcm, pipeline.limiter().is_active());
            dither.process(&frame.pcm, &mut pcm);
            times.push(start.elapsed().as_nanos() as f64);
            std::hint::black_box(&pcm);
            match wait_for_async_sync(
                || pipeline.processor().awaiting_async_output(),
                sync_timeout,
            ) {
                Some(wait_us) => worker_wait_us_max = worker_wait_us_max.max(wait_us),
                None => {
                    sync_timed_out_ms = Some(sync_timeout.as_millis());
                    break;
                }
            }
        }
    });
    if let Some(ms) = sync_timed_out_ms {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("offline denoiser worker stalled for >= {ms} ms while syncing a hop"),
        ));
    }
    let health = pipeline.processor().health();
    Ok(Offline {
        ns_per_frame: Percentiles::of(times).expect("at least one frame"),
        heap_calls,
        missed_deadlines: health.missed_deadlines,
        faulted: health.faulted,
        worker_wait_us_max,
    })
}

#[derive(Debug, Deserialize)]
struct Trips {
    count: u64,
    recent_us: Vec<f64>,
}
#[derive(Debug, Deserialize)]
struct Link {
    connected: bool,
    jitter_ms: f64,
    loss_pct: f64,
    reconnects: u64,
}
#[derive(Debug, Deserialize)]
struct Sample {
    remotes: BTreeMap<String, Link>,
    round_trips: BTreeMap<String, BTreeMap<String, Trips>>,
}
#[derive(Default)]
pub struct Quality {
    /// Milliseconds by path.
    pub rtt_ms: BTreeMap<String, Vec<f64>>,
    pub jitter_ms: Vec<f64>,
    pub loss_pct: Vec<f64>,
    /// Polls in which the remote was not connected.
    pub offline: u64,
    pub reconnects: u64,
}
impl Quality {
    pub fn report(&self) -> String {
        let mut lines = Vec::new();
        for (path, samples) in &self.rtt_ms {
            let count = samples.len();
            lines.push(match Percentiles::of(samples.clone()) {
                Some(p) => format!("  rtt_ms {path:<8} {p}  ({count} probes)"),
                None => format!("  rtt_ms {path:<8} no replies"),
            });
        }
        for (what, samples) in [("jitter_ms", &self.jitter_ms), ("loss_pct", &self.loss_pct)] {
            lines.push(match Percentiles::of(samples.clone()) {
                Some(p) => format!("  {what:<15} {p}"),
                None => format!("  {what:<15} never connected"),
            });
        }
        lines.push(format!(
            "  reconnects {}  disconnected polls {}",
            self.reconnects, self.offline
        ));
        lines.join("\n")
    }
    pub fn answered(&self) -> bool {
        self.rtt_ms.values().any(|samples| !samples.is_empty())
    }
}
/// Watch the running router, which measures every remote all the time.
pub fn live(socket: &Path, duration: Duration) -> io::Result<BTreeMap<String, Quality>> {
    const POLL: Duration = Duration::from_millis(500);
    let sample = || -> io::Result<Sample> {
        let reply = control::request(socket, "diag").map_err(|e| {
            let help = "Live bench needs the running router: omnimic start";
            io::Error::new(e.kind(), format!("{}: {e}. {help}", socket.display()))
        })?;
        serde_json::from_value(reply)
            .map_err(|e| io::Error::other(format!("the router is not this version: {e}")))
    };
    let mut result = BTreeMap::<String, Quality>::new();
    let mut last = sample()?;
    let until = Instant::now() + duration;
    while Instant::now() < until {
        thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
        let next = sample()?;
        for (name, link) in &next.remotes {
            let quality = result.entry(name.clone()).or_default();
            if link.connected {
                quality.jitter_ms.push(link.jitter_ms);
                quality.loss_pct.push(link.loss_pct);
            } else {
                quality.offline += 1;
            }
            let before = last.remotes.get(name).map_or(0, |l| l.reconnects);
            quality.reconnects += link.reconnects.saturating_sub(before);
        }
        for (name, paths) in &next.round_trips {
            let quality = result.entry(name.clone()).or_default();
            for (path, now) in paths {
                let before = last.round_trips.get(name).and_then(|p| p.get(path));
                let new = now.count.saturating_sub(before.map_or(0, |p| p.count));
                let new = usize::try_from(new).unwrap_or(usize::MAX);
                let recent = now.recent_us.iter().rev().take(new);
                let samples = quality.rtt_ms.entry(path.clone()).or_default();
                samples.extend(recent.map(|us| us / 1000.));
            }
        }
        last = next;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_the_nearest_rank() {
        assert_eq!(Percentiles::of(vec![]), None);
        let p = Percentiles::of((1..=200).rev().map(f64::from).collect()).unwrap();
        assert_eq!((p.p50, p.p95, p.p99, p.max), (100., 190., 198., 200.));
        let one = Percentiles::of(vec![7.]).unwrap();
        assert_eq!((one.p50, one.max), (7., 7.));
    }
    /// The library's unit tests do not install the counting allocator.
    #[test]
    fn an_absent_counter_proves_nothing() {
        assert_eq!(offline(Settings::default(), 10).heap_calls, None);
    }

    #[test]
    fn offline_dfn3_bench_completes_without_missed_deadlines() {
        let cfg = DenoiserConfig {
            kind: crate::denoise::DenoiserKind::Dfn3,
            ..Default::default()
        };
        let res = offline_with_denoiser(Settings::default(), cfg, 40).unwrap();
        assert_eq!(res.missed_deadlines, 0);
        assert!(!res.faulted);
        assert!(res.worker_wait_us_max < OFFLINE_SYNC_TIMEOUT.as_micros() as u64);
    }

    #[test]
    fn offline_dfn3_bench_crosses_two_route_gen_bumps_without_missed_deadlines() {
        let cfg = DenoiserConfig {
            kind: crate::denoise::DenoiserKind::Dfn3,
            ..Default::default()
        };
        // 1010 frames crosses route_gen 0 -> 1 (at n=500) and 1 -> 2 (at n=1000).
        let res = offline_with_denoiser(Settings::default(), cfg, 1010).unwrap();
        assert_eq!(res.missed_deadlines, 0);
        assert!(!res.faulted);
        assert!(res.worker_wait_us_max < OFFLINE_ROUTE_CHANGE_TIMEOUT.as_micros() as u64);
    }

    #[test]
    fn offline_sync_wait_times_out_on_stall() {
        assert_eq!(
            wait_for_async_sync(|| false, Duration::from_millis(5)),
            Some(0)
        );
        assert_eq!(wait_for_async_sync(|| true, Duration::from_millis(2)), None);
    }
}
