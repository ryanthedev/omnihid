//! Lock-free level meter with one writer and any number of readers.
use crate::RATE;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};

const PEAK_DECAY_DB_PER_SECOND: f32 = 20.;
const FLOOR_RISE_DB_PER_SECOND: f32 = 3.;
/// Lets the floor rise again after digital silence (-120 dBFS).
const FLOOR_RESTART: f32 = 1e-6;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MeterSnapshot {
    /// Level of the latest block.
    pub rms: f32,
    /// Held peak, falling 20 dB per second.
    pub peak: f32,
    /// Lowest recent level, rising 3 dB per second.
    pub noise_floor: f32,
    pub limiter_active: bool,
}
/// Values are `f32` bits. `version` is odd during a write, so readers never see a mixture.
#[derive(Debug, Default)]
pub struct Meter {
    version: AtomicU32,
    rms: AtomicU32,
    peak: AtomicU32,
    noise_floor: AtomicU32,
    limiter_active: AtomicBool,
}
impl Meter {
    pub fn new() -> Self {
        Self::default()
    }
    /// Never waits. Call from one thread only. Non-finite samples count as silence.
    pub fn update(&self, pcm: &[f32], limiter_active: bool) {
        if pcm.is_empty() {
            return;
        }
        let (mut power, mut peak) = (0f64, 0f32);
        for x in pcm.iter().filter(|x| x.is_finite()) {
            power += f64::from(*x).powi(2);
            peak = peak.max(x.abs());
        }
        let rms = (power / pcm.len() as f64).sqrt() as f32;
        let seconds = pcm.len() as f32 / RATE as f32;
        let load = |cell: &AtomicU32| f32::from_bits(cell.load(Ordering::Relaxed));
        let version = self.version.load(Ordering::Relaxed);
        let peak = peak.max(load(&self.peak) * db(-PEAK_DECAY_DB_PER_SECOND * seconds));
        let floor = if version == 0 {
            rms
        } else {
            let risen = load(&self.noise_floor).max(FLOOR_RESTART);
            rms.min(risen * db(FLOOR_RISE_DB_PER_SECOND * seconds))
        };

        self.version
            .store(version.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.rms.store(rms.to_bits(), Ordering::Relaxed);
        self.peak.store(peak.to_bits(), Ordering::Relaxed);
        self.noise_floor.store(floor.to_bits(), Ordering::Relaxed);
        self.limiter_active.store(limiter_active, Ordering::Relaxed);
        // Skip zero on wraparound: it marks a meter that was never written.
        let next = version.wrapping_add(2);
        self.version
            .store(if next == 0 { 2 } else { next }, Ordering::Release);
    }
    pub fn snapshot(&self) -> MeterSnapshot {
        loop {
            let before = self.version.load(Ordering::Acquire);
            let load = |cell: &AtomicU32| f32::from_bits(cell.load(Ordering::Relaxed));
            let snapshot = MeterSnapshot {
                rms: load(&self.rms),
                peak: load(&self.peak),
                noise_floor: load(&self.noise_floor),
                limiter_active: self.limiter_active.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if before.is_multiple_of(2) && self.version.load(Ordering::Relaxed) == before {
                return snapshot;
            }
            std::hint::spin_loop();
        }
    }
}
fn db(db: f32) -> f32 {
    10f32.powf(db / 20.)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn levels() {
        let meter = Meter::new();
        assert_eq!(meter.snapshot(), MeterSnapshot::default());
        meter.update(&[0.01; 480], false);
        assert!((meter.snapshot().noise_floor - 0.01).abs() < 1e-6);
        meter.update(&[0.5, -0.5, f32::NAN, 0.5], true);
        let s = meter.snapshot();
        assert!((s.rms - 0.4330).abs() < 1e-3);
        assert!(s.peak == 0.5 && s.limiter_active && s.noise_floor < 0.011);
        for _ in 0..100 {
            meter.update(&[0.; 480], false);
        }
        let s = meter.snapshot();
        assert!((s.peak - 0.05).abs() < 1e-3);
        assert!(s.rms == 0. && s.noise_floor == 0. && !s.limiter_active);
    }
    #[test]
    fn readers_never_see_a_torn_snapshot() {
        let meter = Meter::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..50_000u32 {
                    let loud = n % 2 == 0;
                    meter.update(&[if loud { 0.5 } else { 0. }; 8], loud);
                }
            });
            for _ in 0..50_000 {
                let s = meter.snapshot();
                assert_eq!(s.limiter_active, s.rms > 0.);
            }
        });
    }
}
