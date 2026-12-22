//! Hook for an optional voice processor, such as a neural denoiser.
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSpec {
    pub sample_rate: u32,
    pub channels: u16,
    /// The largest slice ever passed to `process`.
    pub max_block: usize,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareError(pub String);
impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "audio processor cannot start: {}", self.0)
    }
}
impl std::error::Error for PrepareError {}

pub trait AudioProcessor: Send {
    /// Runs off the real-time path. All allocation belongs here.
    fn prepare(&mut self, spec: StreamSpec) -> Result<(), PrepareError>;
    /// Runs in place on the real-time path and must not allocate or block.
    fn process(&mut self, pcm: &mut [f32]);
    fn latency_frames(&self) -> usize;
    /// Discards all audio history. Must not allocate.
    fn reset(&mut self);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Bypass;
impl AudioProcessor for Bypass {
    fn prepare(&mut self, _: StreamSpec) -> Result<(), PrepareError> {
        Ok(())
    }
    fn process(&mut self, _: &mut [f32]) {}
    fn latency_frames(&self) -> usize {
        0
    }
    fn reset(&mut self) {}
}

#[cfg(test)]
#[test]
fn bypass_is_zero_sized() {
    assert_eq!(size_of::<Bypass>(), 0);
    assert_eq!(Bypass.latency_frames(), 0);
}
