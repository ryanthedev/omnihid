//! Continuous 4-point Hermite resampler for clock drift.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

pub const MAX_PPM: f64 = 1_000.;

/// Drift correction shared with a controller thread. Positive values consume input faster.
#[derive(Debug, Default)]
pub struct Drift(AtomicU64);
impl Drift {
    /// Clamps to ±1000 ppm. A non-finite request means no correction.
    pub fn set_ppm(&self, ppm: f64) {
        let ppm = if ppm.is_finite() {
            ppm.clamp(-MAX_PPM, MAX_PPM)
        } else {
            0.
        };
        self.0.store(ppm.to_bits(), Ordering::Relaxed);
    }
    pub fn ppm(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub read: usize,
    pub written: usize,
}

#[derive(Debug)]
pub struct Resampler {
    drift: Arc<Drift>,
    history: [f64; 4],
    /// Position after `history[1]`. At 1 or more, the next output needs another input.
    phase: f64,
}
impl Default for Resampler {
    fn default() -> Self {
        Self::new()
    }
}
impl Resampler {
    pub const LATENCY: usize = 2;
    pub fn new() -> Self {
        Self {
            drift: Arc::default(),
            history: [0.; 4],
            phase: 1.,
        }
    }
    pub fn drift(&self) -> Arc<Drift> {
        Arc::clone(&self.drift)
    }
    /// Runs until the input is used up or the output is full. Drift is read once per call.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) -> Progress {
        let step = 1. + self.drift.ppm() * 1e-6;
        let mut read = 0;
        for (written, y) in output.iter_mut().enumerate() {
            while self.phase >= 1. {
                let Some(&x) = input.get(read) else {
                    return Progress { read, written };
                };
                read += 1;
                let x = if x.is_finite() { f64::from(x) } else { 0. };
                let [_, b, c, d] = self.history;
                self.history = [b, c, d, x];
                self.phase -= 1.;
            }
            *y = hermite(self.history, self.phase) as f32;
            self.phase += step;
        }
        Progress {
            read,
            written: output.len(),
        }
    }
    pub fn reset(&mut self) {
        self.history = [0.; 4];
        self.phase = 1.;
    }
}
pub fn hermite([a, b, c, d]: [f64; 4], t: f64) -> f64 {
    let c1 = (c - a) / 2.;
    let c2 = a - 2.5 * b + 2. * c - d / 2.;
    let c3 = (d - a) / 2. + 1.5 * (b - c);
    ((c3 * t + c2) * t + c1) * t + b
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_drift_is_an_exact_delay() {
        let input: Vec<f32> = (0..1_000).map(|n| (n as f32 * 0.1).sin()).collect();
        let mut output = vec![0.; 1_000];
        let progress = Resampler::new().process(&input, &mut output);
        assert_eq!((progress.read, progress.written), (1_000, 1_000));
        assert_eq!(output[2..], input[..998]);
    }
    #[test]
    fn ratio_and_accuracy() {
        for ppm in [-1_000., -300., 300., 1_000.] {
            let input: Vec<f32> = (0..101_000).map(|n| (n as f32 * 0.05).sin()).collect();
            let mut output = vec![0.; 100_000];
            let mut resampler = Resampler::new();
            resampler.drift().set_ppm(ppm);
            let progress = resampler.process(&input, &mut output);
            assert_eq!(progress.written, 100_000);
            assert!((progress.read as f64 - 100_000. - ppm / 10.).abs() <= 2.);
            for (n, y) in output.iter().enumerate().skip(4) {
                let position = n as f64 * (1. + ppm * 1e-6) - 2.;
                // The f32 test phase limits accuracy more than the interpolator does.
                assert!((f64::from(*y) - (position * f64::from(0.05f32)).sin()).abs() < 1e-3);
            }
        }
    }
    #[test]
    fn drift_is_clamped() {
        let drift = Drift::default();
        drift.set_ppm(5_000.);
        assert_eq!(drift.ppm(), 1_000.);
        drift.set_ppm(-5_000.);
        assert_eq!(drift.ppm(), -1_000.);
        drift.set_ppm(f64::NAN);
        assert_eq!(drift.ppm(), 0.);
    }
}
