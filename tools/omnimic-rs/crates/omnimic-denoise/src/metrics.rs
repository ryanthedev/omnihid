use std::sync::atomic::{AtomicU64, Ordering::*};

/// Allocation-free snapshot safe to read on the real-time DSP thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DenoiserHealth {
    pub missed_deadlines: u64,
    pub overloads: u64,
    pub worker_restarts: u64,
    pub faulted: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DenoiserMetrics {
    pub infer_us_ring: Vec<u64>,
    pub infer_us_p50: u64,
    pub infer_us_p95: u64,
    pub infer_us_max: u64,
    pub missed_deadlines: u64,
    pub overloads: u64,
    pub worker_restarts: u64,
    pub faulted: bool,
}

pub(crate) fn stats(values: &[u64]) -> (u64, u64, u64) {
    if values.is_empty() {
        return (0, 0, 0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let at = |p: usize| sorted[(sorted.len() * p).div_ceil(100) - 1];
    (at(50), at(95), at(100))
}

const HISTORY: usize = 256;
pub(crate) struct Timings {
    samples: [AtomicU64; HISTORY],
    count: AtomicU64,
}
impl Default for Timings {
    fn default() -> Self {
        Self {
            samples: [const { AtomicU64::new(0) }; HISTORY],
            count: AtomicU64::new(0),
        }
    }
}
impl Timings {
    pub fn record(&self, us: u64) {
        let n = self.count.load(Relaxed);
        self.samples[n as usize % HISTORY].store(us, Relaxed);
        self.count.store(n.wrapping_add(1), Release);
    }
    pub fn snapshot(&self, mut metrics: DenoiserMetrics) -> DenoiserMetrics {
        let n = self.count.load(Acquire) as usize;
        metrics.infer_us_ring = (n.saturating_sub(HISTORY)..n)
            .map(|i| self.samples[i % HISTORY].load(Relaxed))
            .collect();
        (
            metrics.infer_us_p50,
            metrics.infer_us_p95,
            metrics.infer_us_max,
        ) = stats(&metrics.infer_us_ring);
        metrics
    }
}
