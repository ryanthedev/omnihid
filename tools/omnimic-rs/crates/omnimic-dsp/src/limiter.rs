//! Lookahead peak limiter.
//!
//! For input `x` and ceiling `C`, `g[k] = min(1, C / |x[k]|)`. The held minimum over
//! 241 samples bounds the release envelope `r`, so every `r` averaged for the output
//! `x[n - 240]` is at most `g[n - 240]`. The average therefore keeps `|y| <= C`.
//! Envelope values are rounded down to multiples of 2^-32, which makes the `f64`
//! running sum exact. The final clamp is a backstop and should never act.

/// 5 ms at 48 kHz.
pub const LOOKAHEAD: usize = 240;
const WINDOW: usize = LOOKAHEAD + 1;
const RELEASE_SAMPLES: f64 = 4_800.;
const RESUM_INTERVAL: u32 = 48_000;
const QUANTUM: f64 = 4_294_967_296.;
/// Release stops within 0.0001 dB of its goal, so unity gain is reached exactly.
const SNAP: f64 = 1e-5;
pub const DEFAULT_CEILING_DBFS: f64 = -1.;

#[derive(Debug, Clone, Copy)]
struct Held {
    index: u64,
    gain: f64,
}

#[derive(Debug, Clone)]
pub struct Limiter {
    ceiling: f32,
    release: f64,
    index: u64,
    at: usize,
    delay: [f32; WINDOW],
    envelope: [f64; WINDOW],
    /// Entries of `envelope` below unity.
    reduced: usize,
    sum: f64,
    until_resum: u32,
    current: f64,
    held: [Held; WINDOW],
    head: usize,
    len: usize,
    clamp_hits: u64,
}
impl Limiter {
    pub fn new(ceiling_dbfs: f64) -> Self {
        Self {
            ceiling: ceiling(ceiling_dbfs),
            release: (-1. / RELEASE_SAMPLES).exp(),
            index: 0,
            at: 0,
            delay: [0.; WINDOW],
            envelope: [1.; WINDOW],
            reduced: 0,
            sum: WINDOW as f64,
            until_resum: RESUM_INTERVAL,
            current: 1.,
            held: [Held { index: 0, gain: 1. }; WINDOW],
            head: 0,
            len: 0,
            clamp_hits: 0,
        }
    }
    pub fn ceiling(&self) -> f32 {
        self.ceiling
    }
    /// Lowering the ceiling scales pending gains, so samples already in the delay obey it.
    pub fn set_ceiling_dbfs(&mut self, dbfs: f64) {
        let new = ceiling(dbfs);
        if new < self.ceiling {
            let scale = f64::from(new) / f64::from(self.ceiling);
            for gain in &mut self.envelope {
                *gain = floor(*gain * scale);
            }
            for held in &mut self.held {
                held.gain = floor(held.gain * scale);
            }
            self.current = floor(self.current * scale);
            self.reduced = WINDOW;
            self.resum();
        }
        self.ceiling = new;
    }
    /// True while the output is being attenuated.
    pub fn is_active(&self) -> bool {
        self.reduced > 0
    }
    /// Samples caught by the final clamp since creation. Nonzero means a limiter defect.
    pub fn clamp_hits(&self) -> u64 {
        self.clamp_hits
    }
    pub fn latency_frames(&self) -> usize {
        LOOKAHEAD
    }
    pub fn process(&mut self, pcm: &mut [f32]) {
        for sample in pcm {
            *sample = self.push(*sample);
        }
    }
    fn push(&mut self, input: f32) -> f32 {
        let x = if input.is_finite() { input } else { 0. };
        let magnitude = x.abs();
        let gain = if magnitude > self.ceiling {
            floor(f64::from(self.ceiling) / f64::from(magnitude))
        } else {
            1.
        };
        let minimum = self.hold(gain);
        self.current = if minimum <= self.current || minimum - self.current < SNAP {
            minimum
        } else {
            floor(minimum + (self.current - minimum) * self.release)
        };

        let old = std::mem::replace(&mut self.envelope[self.at], self.current);
        self.reduced += usize::from(self.current < 1.);
        self.reduced -= usize::from(old < 1.);
        self.sum += self.current - old;
        self.until_resum -= 1;
        if self.until_resum == 0 {
            self.resum();
        }
        self.delay[self.at] = x;
        self.at = (self.at + 1) % WINDOW;
        let delayed = self.delay[self.at];
        if self.reduced == 0 {
            return delayed;
        }
        let y = (f64::from(delayed) * (self.sum / WINDOW as f64)) as f32;
        if y.abs() > self.ceiling {
            self.clamp_hits += 1;
        }
        y.clamp(-self.ceiling, self.ceiling)
    }
    /// Sliding minimum over the last `WINDOW` gains, using a monotonic deque.
    fn hold(&mut self, gain: f64) -> f64 {
        let index = self.index;
        self.index += 1;
        if self.len > 0 && self.held[self.head].index + WINDOW as u64 <= index {
            self.head = (self.head + 1) % WINDOW;
            self.len -= 1;
        }
        while self.len > 0 && self.held[(self.head + self.len - 1) % WINDOW].gain >= gain {
            self.len -= 1;
        }
        self.held[(self.head + self.len) % WINDOW] = Held { index, gain };
        self.len += 1;
        self.held[self.head].gain
    }
    fn resum(&mut self) {
        self.sum = self.envelope.iter().sum();
        self.reduced = self.envelope.iter().filter(|g| **g < 1.).count();
        self.until_resum = RESUM_INTERVAL;
    }
    /// Discards audio and gain history but keeps the ceiling and the defect counter.
    pub fn reset(&mut self) {
        self.delay = [0.; WINDOW];
        self.envelope = [1.; WINDOW];
        self.current = 1.;
        self.at = 0;
        self.index = 0;
        self.head = 0;
        self.len = 0;
        self.resum();
    }
}
fn floor(gain: f64) -> f64 {
    (gain * QUANTUM).floor() / QUANTUM
}
fn ceiling(dbfs: f64) -> f32 {
    let dbfs = if dbfs.is_finite() {
        dbfs.clamp(-6., -0.1)
    } else {
        DEFAULT_CEILING_DBFS
    };
    10f64.powf(dbfs / 20.) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn impulse_at_every_ring_phase() {
        for phase in 0..=WINDOW {
            let mut limiter = Limiter::new(-1.);
            let mut pcm = vec![0.5f32; 1_000];
            pcm[phase] = 8.;
            limiter.process(&mut pcm);
            assert_eq!(limiter.clamp_hits(), 0);
            assert!((pcm[phase + LOOKAHEAD] - limiter.ceiling()).abs() < 1e-6);
            assert!(pcm.iter().all(|y| y.abs() <= limiter.ceiling()));
        }
    }
    #[test]
    fn release_time_and_return_to_exact_unity() {
        let mut limiter = Limiter::new(-1.);
        let mut pcm = vec![0.25f32; 100_000];
        pcm[0] = 2.;
        limiter.process(&mut pcm);
        let floor = f64::from(limiter.ceiling()) / 2.;
        // The hold ends after 241 samples and averaging delays the envelope by 120.
        let after = f64::from(pcm[WINDOW + 120 + 4_800]) / 0.25;
        assert!((after - (1. - (1. - floor) / std::f64::consts::E)).abs() < 0.01);
        assert!(!limiter.is_active());
        assert_eq!(pcm[99_999].to_bits(), 0.25f32.to_bits());
    }
    #[test]
    fn lowering_the_ceiling_covers_delayed_audio() {
        let mut limiter = Limiter::new(-0.1);
        let mut pcm = [0.98f32; 480];
        limiter.process(&mut pcm);
        limiter.set_ceiling_dbfs(-6.);
        limiter.process(&mut pcm);
        assert_eq!(limiter.clamp_hits(), 0);
        assert!(pcm.iter().all(|y| y.abs() <= limiter.ceiling()));
    }
    #[test]
    fn running_sum_is_exact() {
        let mut limiter = Limiter::new(-1.);
        for n in 0..47_000 {
            limiter.push(((n * 7_919) % 1_000) as f32 / 300.);
        }
        assert_eq!(limiter.sum, limiter.envelope.iter().sum::<f64>());
    }
}
