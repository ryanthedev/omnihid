//! Input gain with a click-free linear ramp.
pub const MIN_DB: f64 = -12.;
pub const MAX_DB: f64 = 18.;
/// 20 ms at 48 kHz.
pub const RAMP: u32 = 960;

/// Clamps to the supported range. A non-finite request means unity gain.
pub fn db_to_linear(db: f64) -> f64 {
    if db.is_finite() {
        10f64.powf(db.clamp(MIN_DB, MAX_DB) / 20.)
    } else {
        1.
    }
}

#[derive(Debug, Clone)]
pub struct Gain {
    start: f64,
    target: f64,
    step: u32,
}
impl Gain {
    pub fn new(db: f64) -> Self {
        let target = db_to_linear(db);
        Self {
            start: target,
            target,
            step: RAMP,
        }
    }
    pub fn set_db(&mut self, db: f64) {
        let target = db_to_linear(db);
        if target != self.target {
            self.start = self.current();
            self.target = target;
            self.step = 0;
        }
    }
    pub fn current(&self) -> f64 {
        if self.step >= RAMP {
            self.target
        } else {
            self.start + (self.target - self.start) * f64::from(self.step) / f64::from(RAMP)
        }
    }
    pub fn process(&mut self, pcm: &mut [f32]) {
        for sample in pcm {
            if self.step < RAMP {
                self.step += 1;
            }
            let y = f64::from(*sample) * self.current();
            *sample = y.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32;
        }
    }
    /// Finishes any ramp so a new route starts at its configured level.
    pub fn reset(&mut self) {
        self.step = RAMP;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clamps_and_ramps_over_20_ms() {
        assert_eq!(db_to_linear(0.), 1.);
        assert_eq!(db_to_linear(99.), db_to_linear(18.));
        assert_eq!(db_to_linear(-99.), db_to_linear(-12.));
        assert_eq!(db_to_linear(f64::NAN), 1.);
        let mut gain = Gain::new(0.);
        gain.set_db(6.);
        let mut pcm = [1f32; 961];
        gain.process(&mut pcm);
        let target = db_to_linear(6.) as f32;
        assert!(pcm[958] < target);
        assert_eq!(pcm[959], target);
        assert_eq!(pcm[960], target);
        assert!((pcm[479] - (1. + target) / 2.).abs() < 1e-6);
        assert!(pcm.windows(2).all(|w| w[1] - w[0] < 0.0011));
    }
}
