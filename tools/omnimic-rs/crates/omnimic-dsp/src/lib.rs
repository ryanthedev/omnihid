#![forbid(unsafe_code)]
//! Platform-independent 48 kHz mono voice processing.
pub mod biquad;
pub mod dither;
pub mod fade;
pub mod frame;
pub mod frozen;
pub mod gain;
pub mod limiter;
pub mod meter;
pub mod pipeline;
pub mod processor;
pub mod resample;

pub use frame::{BLOCK, Frame, FrameFlags, RATE};
