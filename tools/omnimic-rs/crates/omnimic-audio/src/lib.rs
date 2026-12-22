//! Platform boundary for the macOS audio engine.
pub mod backend;
pub mod capture;
pub mod hal;
pub mod playback;
pub mod rt;
pub mod supervisor;
pub mod tcc;

pub use omnimic_dsp as dsp;
