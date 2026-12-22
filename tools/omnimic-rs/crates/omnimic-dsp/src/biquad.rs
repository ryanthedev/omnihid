//! RBJ second-order Butterworth high-pass filter.
use crate::RATE;
use std::f64::consts::{FRAC_1_SQRT_2, TAU};

#[derive(Debug, Clone, Copy)]
struct Coefficients {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}
impl Coefficients {
    fn highpass(hz: f64) -> Self {
        let (sin, cos) = (TAU * hz / f64::from(RATE)).sin_cos();
        let alpha = sin / (2. * FRAC_1_SQRT_2);
        let a0 = 1. + alpha;
        let b0 = (1. + cos) / 2. / a0;
        Self {
            b0,
            b1: -2. * b0,
            b2: b0,
            a1: -2. * cos / a0,
            a2: (1. - alpha) / a0,
        }
    }
}

/// Transposed direct form II with `f64` state. A cutoff of zero is a bit-exact bypass.
#[derive(Debug, Clone)]
pub struct Highpass {
    coefficients: Option<Coefficients>,
    z1: f64,
    z2: f64,
}
impl Highpass {
    pub fn new(hz: f64) -> Self {
        let mut filter = Self {
            coefficients: None,
            z1: 0.,
            z2: 0.,
        };
        filter.set_hz(hz);
        filter
    }
    /// Zero, negative and non-finite cutoffs bypass the filter.
    pub fn set_hz(&mut self, hz: f64) {
        if hz.is_finite() && hz > 0. {
            self.coefficients = Some(Coefficients::highpass(hz.min(f64::from(RATE) * 0.49)));
        } else {
            self.coefficients = None;
            self.reset();
        }
    }
    pub fn is_bypassed(&self) -> bool {
        self.coefficients.is_none()
    }
    /// Input must be finite; the pipeline sanitizes before this stage.
    pub fn process(&mut self, pcm: &mut [f32]) {
        let Some(c) = self.coefficients else { return };
        for sample in pcm {
            let x = f64::from(*sample);
            let y = c.b0 * x + self.z1;
            self.z1 = flush(c.b1 * x - c.a1 * y + self.z2);
            self.z2 = flush(c.b2 * x - c.a2 * y);
            *sample = y.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32;
        }
    }
    pub fn reset(&mut self) {
        self.z1 = 0.;
        self.z2 = 0.;
    }
}
/// Keeps a decaying tail out of the slow denormal range.
fn flush(x: f64) -> f64 {
    if x.abs() < 1e-30 { 0. } else { x }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn level_db(hz: f64, tone: f64) -> f64 {
        let mut filter = Highpass::new(hz);
        let mut pcm: Vec<f32> = (0..RATE)
            .map(|n| (TAU * tone * f64::from(n) / f64::from(RATE)).sin() as f32)
            .collect();
        filter.process(&mut pcm);
        let tail = &pcm[24_000..];
        let power = tail.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() / tail.len() as f64;
        10. * (2. * power).log10()
    }
    #[test]
    fn butterworth_response() {
        assert!((level_db(100., 100.) + 3.01).abs() < 0.05);
        assert!((level_db(100., 50.) + 12.3).abs() < 0.1);
        assert!(level_db(100., 2_000.).abs() < 0.01);
    }
    #[test]
    fn zero_and_invalid_cutoffs_are_bit_exact() {
        for hz in [0., -1., f64::NAN, f64::INFINITY] {
            let mut pcm = [0.1, -0.0, 1e-42, 3.];
            let before = pcm.map(f32::to_bits);
            Highpass::new(hz).process(&mut pcm);
            assert_eq!(pcm.map(f32::to_bits), before);
        }
    }
}
