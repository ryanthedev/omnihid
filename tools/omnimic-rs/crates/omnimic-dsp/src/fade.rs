//! Raised-cosine fades and crossfades.
use std::f64::consts::PI;

/// 2 ms at 48 kHz.
pub const FADE: usize = 96;

/// Rises from exactly 0 at step 0 to exactly 1 at step `FADE`.
fn weight(step: usize) -> f64 {
    0.5 - 0.5 * (PI * step as f64 / FADE as f64).cos()
}

/// A fade that continues across blocks and can reverse part-way without a jump.
#[derive(Debug, Clone)]
pub struct Fader {
    step: usize,
    open: bool,
}
impl Fader {
    pub fn new(open: bool) -> Self {
        Self {
            step: if open { FADE } else { 0 },
            open,
        }
    }
    pub fn fade_in(&mut self) {
        self.open = true;
    }
    pub fn fade_out(&mut self) {
        self.open = false;
    }
    pub fn is_silent(&self) -> bool {
        !self.open && self.step == 0
    }
    pub fn is_settled(&self) -> bool {
        self.step == if self.open { FADE } else { 0 }
    }
    pub fn process(&mut self, pcm: &mut [f32]) {
        for x in pcm {
            self.step = if self.open {
                (self.step + 1).min(FADE)
            } else {
                self.step.saturating_sub(1)
            };
            if self.step < FADE {
                *x = (f64::from(*x) * weight(self.step)) as f32;
            }
        }
    }
}
/// Fades in over the first `FADE` samples.
pub fn fade_in(pcm: &mut [f32]) {
    let mut fader = Fader::new(false);
    fader.fade_in();
    fader.process(pcm);
}
/// Fades out over the first `FADE` samples and silences the rest.
pub fn fade_out(pcm: &mut [f32]) {
    let mut fader = Fader::new(true);
    fader.fade_out();
    fader.process(pcm);
}
/// Replaces the start of `new` with a blend from `old`. Weights always sum to one.
pub fn crossfade(old: &[f32], new: &mut [f32]) {
    let len = FADE.min(old.len()).min(new.len());
    for (n, (y, x)) in new.iter_mut().zip(old).take(len).enumerate() {
        // Scaling by `len` still completes a blend shorter than `FADE`.
        let w = 0.5 - 0.5 * (PI * (n + 1) as f64 / len as f64).cos();
        *y = (f64::from(*x) * (1. - w) + f64::from(*y) * w) as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoints_and_monotonic_shape() {
        let mut up = [1f32; 100];
        fade_in(&mut up);
        assert!(up[0] > 0. && up[0] < 0.001);
        assert!((up[47] - 0.5).abs() < 1e-6);
        assert_eq!(up[95..], [1.; 5]);
        assert!(up.windows(2).all(|w| w[0] <= w[1]));
        let mut down = [1f32; 100];
        fade_out(&mut down);
        assert_eq!(down[95..], [0.; 5]);
        assert!(down.windows(2).all(|w| w[0] >= w[1]));
    }
    #[test]
    fn reversal_has_no_jump() {
        let mut fader = Fader::new(true);
        let mut pcm = [1f32; 200];
        fader.fade_out();
        fader.process(&mut pcm[..50]);
        fader.fade_in();
        fader.process(&mut pcm[50..]);
        assert!(pcm.windows(2).all(|w| (w[0] - w[1]).abs() < 0.02));
        assert!(fader.is_settled());
    }
    #[test]
    fn crossfade_preserves_equal_signals_and_ends_on_new() {
        let mut new = [0.5f32; 120];
        crossfade(&[0.5; 120], &mut new);
        assert_eq!(new, [0.5; 120]);
        let mut new = [1f32; 120];
        crossfade(&[-1.; 96], &mut new);
        assert!(new[0] < -0.99);
        assert_eq!(new[95..], [1.; 25]);
    }
}
