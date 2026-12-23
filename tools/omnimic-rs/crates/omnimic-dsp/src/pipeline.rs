//! The complete capture chain in processing order.
use crate::{
    BLOCK, Frame, RATE,
    biquad::Highpass,
    gain::Gain,
    limiter::{DEFAULT_CEILING_DBFS, Limiter},
    processor::{AudioProcessor, Bypass, PrepareError, StreamSpec},
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub gain_db: f64,
    pub hpf_hz: f64,
    pub limiter_ceiling_dbfs: f64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            gain_db: 0.,
            hpf_hz: 0.,
            limiter_ceiling_dbfs: DEFAULT_CEILING_DBFS,
        }
    }
}

#[derive(Debug)]
pub struct Pipeline<P: AudioProcessor = Bypass> {
    highpass: Highpass,
    processor: P,
    gain: Gain,
    limiter: Limiter,
    route_gen: Option<u32>,
    sanitized: u64,
}
impl Pipeline {
    pub fn new(settings: Settings) -> Self {
        Self::build(settings, Bypass)
    }
}
impl<P: AudioProcessor> Pipeline<P> {
    pub fn with_processor(settings: Settings, mut processor: P) -> Result<Self, PrepareError> {
        processor.prepare(StreamSpec {
            sample_rate: RATE,
            channels: 1,
            max_block: BLOCK,
        })?;
        Ok(Self::build(settings, processor))
    }
    fn build(settings: Settings, processor: P) -> Self {
        Self {
            highpass: Highpass::new(settings.hpf_hz),
            processor,
            gain: Gain::new(settings.gain_db),
            limiter: Limiter::new(settings.limiter_ceiling_dbfs),
            route_gen: None,
            sanitized: 0,
        }
    }
    pub fn configure(&mut self, settings: Settings) {
        self.highpass.set_hz(settings.hpf_hz);
        self.gain.set_db(settings.gain_db);
        self.limiter.set_ceiling_dbfs(settings.limiter_ceiling_dbfs);
    }
    pub fn process(&mut self, pcm: &mut [f32]) {
        for block in pcm.chunks_mut(BLOCK) {
            self.sanitized += sanitize(block);
            self.highpass.process(block);
            self.processor.process(block);
            // A processor can produce non-finite samples from finite input.
            self.sanitized += sanitize(block);
            self.gain.process(block);
            self.limiter.process(block);
        }
    }
    /// Resets first when the route generation changes, so routes never share audio.
    pub fn process_frame(&mut self, frame: &mut Frame) {
        if self.route_gen.replace(frame.route_gen) != Some(frame.route_gen) {
            self.reset();
        }
        self.process(&mut frame.pcm);
    }
    /// Clears every filter, processor and lookahead history.
    pub fn reset(&mut self) {
        self.highpass.reset();
        self.processor.reset();
        self.gain.reset();
        self.limiter.reset();
    }
    pub fn latency_frames(&self) -> usize {
        self.processor.latency_frames() + self.limiter.latency_frames()
    }
    /// Inspect processor telemetry or synchronize an offline render between hops.
    pub fn processor(&self) -> &P {
        &self.processor
    }
    pub fn limiter(&self) -> &Limiter {
        &self.limiter
    }
    /// Non-finite samples replaced with silence since creation.
    pub fn sanitized(&self) -> u64 {
        self.sanitized
    }
}
fn sanitize(pcm: &mut [f32]) -> u64 {
    let mut replaced = 0;
    for x in pcm {
        if !x.is_finite() {
            *x = 0.;
            replaced += 1;
        }
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_route_never_hears_the_old_one() {
        let mut pipeline = Pipeline::new(Settings {
            gain_db: 6.,
            hpf_hz: 80.,
            ..Settings::default()
        });
        let mut frame = Frame {
            route_gen: 1,
            pcm: [0.9; BLOCK],
            ..Frame::default()
        };
        pipeline.process_frame(&mut frame);
        frame.route_gen = 2;
        frame.pcm = [0.; BLOCK];
        pipeline.process_frame(&mut frame);
        assert_eq!(frame.pcm, [0.; BLOCK]);
    }
    struct Broken;
    impl AudioProcessor for Broken {
        fn prepare(&mut self, spec: StreamSpec) -> Result<(), PrepareError> {
            assert_eq!(spec.max_block, BLOCK);
            Ok(())
        }
        fn process(&mut self, pcm: &mut [f32]) {
            assert!(pcm.len() <= BLOCK && pcm.iter().all(|x| x.is_finite()));
            pcm.fill(f32::NAN);
        }
        fn latency_frames(&self) -> usize {
            10
        }
        fn reset(&mut self) {}
    }
    #[test]
    fn contains_a_broken_processor() {
        let mut pipeline = Pipeline::with_processor(Settings::default(), Broken).unwrap();
        let mut pcm = [f32::INFINITY; 1_000];
        pipeline.process(&mut pcm);
        assert_eq!(pcm, [0.; 1_000]);
        assert_eq!(pipeline.sanitized(), 2_000);
        assert_eq!(pipeline.latency_frames(), 250);
    }
}
