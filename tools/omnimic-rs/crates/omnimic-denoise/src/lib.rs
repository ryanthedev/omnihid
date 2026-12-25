//! Mono 48 kHz suppression. Supply exactly one 480-sample hop per call.
//! Prepare on the DSP thread before entering real-time scheduling.
mod dfn3;
mod metrics;
mod rnnoise;
pub mod wav;
pub use dfn3::AsyncDfn3Processor;
pub use metrics::{DenoiserHealth, DenoiserMetrics};
use omnimic_dsp::{
    BLOCK, RATE,
    processor::{AudioProcessor, Bypass, PrepareError, StreamSpec},
};
pub use rnnoise::{RnnoiseProcessor, warm_rnnoise_thread};
use std::sync::Arc;

type Hop = [f32; BLOCK];
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenoiserKind {
    #[default]
    Off,
    Rnnoise,
    Dfn3,
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverloadPolicy {
    Silence,
    /// Unfiltered voice is better than a hole.
    #[default]
    DelayedDry,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DenoiserConfig {
    pub kind: DenoiserKind,
    /// DFN3 attenuation limit. None requests unrestricted suppression.
    pub attenuation_limit_db: Option<f32>,
    pub mix: f32,
    pub overload_policy: OverloadPolicy,
}
impl Default for DenoiserConfig {
    fn default() -> Self {
        Self {
            kind: DenoiserKind::Off,
            attenuation_limit_db: Some(15.),
            mix: 1.,
            overload_policy: OverloadPolicy::default(),
        }
    }
}
impl DenoiserConfig {
    pub fn validate(&self) -> Result<(), PrepareError> {
        if !(0.0..=1.0).contains(&self.mix) {
            return Err(error("mix outside [0,1]"));
        }
        if self
            .attenuation_limit_db
            .is_some_and(|x| !(0.0..=60.0).contains(&x))
        {
            return Err(error("attenuation outside [0,60] dB"));
        }
        Ok(())
    }
}
fn error(e: impl ToString) -> PrepareError {
    PrepareError(e.to_string())
}
fn check(spec: StreamSpec) -> Result<(), PrepareError> {
    if spec.sample_rate != RATE || spec.channels != 1 || spec.max_block != BLOCK {
        return Err(error("expected 48 kHz mono, 480 samples"));
    }
    Ok(())
}
fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0. }
}
fn normalized(pcm: &[f32]) -> Hop {
    std::array::from_fn(|i| finite(pcm[i]).clamp(-1., 1.))
}
fn blend(dry: f32, wet: f32, mix: f32) -> f32 {
    dry * (1. - mix) + wet * mix
}

/// Real-time scheduling for the thread that runs an asynchronous denoiser. Both calls act on
/// the calling thread. A policy that cannot be set is the implementation's to report.
pub trait Realtime: Send + Sync {
    fn enter(&self);
    fn leave(&self);
}

pub enum Denoiser {
    Off(Bypass),
    Rnnoise(RnnoiseProcessor),
    Dfn3(AsyncDfn3Processor),
}
impl Denoiser {
    /// For offline rendering and measurements: nothing runs under a real-time policy.
    pub fn new(config: DenoiserConfig) -> Result<Self, PrepareError> {
        Self::scheduled(config, None)
    }
    /// For live audio. A worker thread is real-time while it processes or awaits hops.
    pub fn live(config: DenoiserConfig, realtime: Arc<dyn Realtime>) -> Result<Self, PrepareError> {
        Self::scheduled(config, Some(realtime))
    }
    fn scheduled(
        config: DenoiserConfig,
        realtime: Option<Arc<dyn Realtime>>,
    ) -> Result<Self, PrepareError> {
        config.validate()?;
        Ok(match config.kind {
            DenoiserKind::Off => Self::Off(Bypass),
            DenoiserKind::Rnnoise => Self::Rnnoise(RnnoiseProcessor::new(config)?),
            DenoiserKind::Dfn3 => Self::Dfn3(AsyncDfn3Processor::new(config, realtime)?),
        })
    }
    /// Off-thread snapshot. Percentiles cover the last 256 inferences.
    pub fn metrics(&self) -> DenoiserMetrics {
        match self {
            Self::Off(_) => Default::default(),
            Self::Rnnoise(p) => p.metrics(),
            Self::Dfn3(p) => p.metrics(),
        }
    }
    /// Allocation-free real-time health snapshot.
    pub fn health(&self) -> DenoiserHealth {
        match self {
            Self::Off(_) => DenoiserHealth::default(),
            Self::Rnnoise(p) => p.health(),
            Self::Dfn3(p) => p.health(),
        }
    }
    /// Whether an async denoiser hop is in flight and its result is not yet in the output ring.
    pub fn awaiting_async_output(&self) -> bool {
        match self {
            Self::Off(_) | Self::Rnnoise(_) => false,
            Self::Dfn3(p) => p.awaiting_async_output(),
        }
    }
    fn processor(&mut self) -> &mut dyn AudioProcessor {
        match self {
            Self::Off(p) => p,
            Self::Rnnoise(p) => p,
            Self::Dfn3(p) => p,
        }
    }
}
impl AudioProcessor for Denoiser {
    fn prepare(&mut self, spec: StreamSpec) -> Result<(), PrepareError> {
        self.processor().prepare(spec)
    }
    fn process(&mut self, pcm: &mut [f32]) {
        if matches!(self, Self::Off(_)) {
            for x in pcm.iter_mut() {
                *x = finite(*x);
            }
        }
        self.processor().process(pcm)
    }
    fn latency_frames(&self) -> usize {
        match self {
            Self::Off(p) => p.latency_frames(),
            Self::Rnnoise(p) => p.latency_frames(),
            Self::Dfn3(p) => p.latency_frames(),
        }
    }
    fn reset(&mut self) {
        self.processor().reset()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn denoise_dependencies_link() {
        let _state = nnnoiseless::DenoiseState::new();
        let _params = df::tract::DfParams::default();
        assert!(hound::WavReader::new(&b""[..]).is_err());
    }

    #[test]
    fn validate_bounds() {
        let mut c = DenoiserConfig::default();
        assert_eq!(c.attenuation_limit_db, Some(15.));
        assert_eq!(c.mix, 1.);
        assert_eq!(c.overload_policy, OverloadPolicy::DelayedDry);
        for x in [None, Some(0.), Some(60.)] {
            c.attenuation_limit_db = x;
            c.validate().unwrap();
        }
        for x in [-0.1, 60.1, f32::NAN, f32::INFINITY] {
            c.attenuation_limit_db = Some(x);
            assert!(c.validate().is_err());
            c.attenuation_limit_db = None;
            c.mix = x;
            assert!(c.validate().is_err());
            c.mix = 1.;
        }
    }
    fn render(p: &mut Denoiser, impulse: bool) -> Vec<f32> {
        let mut audio = vec![0.; 8 * BLOCK];
        if impulse {
            audio[19] = 0.8;
        }
        for hop in audio.as_chunks_mut::<BLOCK>().0 {
            p.process(hop);
            if let Denoiser::Dfn3(worker) = p {
                worker.wait_offline().unwrap();
            }
        }
        assert_eq!(p.metrics().missed_deadlines, 0);
        audio
    }
    #[test]
    fn latency_and_privacy() {
        for kind in [DenoiserKind::Off, DenoiserKind::Rnnoise, DenoiserKind::Dfn3] {
            for mix in [1., 0., 0.5] {
                let config = DenoiserConfig {
                    kind,
                    mix,
                    ..Default::default()
                };
                let mut p = Denoiser::new(config).unwrap();
                let fresh = render(&mut p, false);
                let signal = render(&mut p, true);
                let peak = signal
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                    .unwrap();
                assert_eq!(peak.0, 19 + p.latency_frames(), "{kind:?} {mix}");
                assert!(peak.1.abs() > 0.001);
                if mix == 0. {
                    assert_eq!(*peak.1, 0.8);
                }
                for _ in 0..3 {
                    p.process(&mut [0.9; BLOCK]);
                    if let Denoiser::Dfn3(worker) = &p {
                        worker.wait_offline().unwrap();
                    }
                }
                p.reset();
                let after = render(&mut p, false);
                assert!(
                    after
                        .iter()
                        .zip(fresh)
                        .all(|(a, b)| a.to_bits() == b.to_bits()),
                    "{kind:?} {mix}"
                );
            }
        }
    }
}
