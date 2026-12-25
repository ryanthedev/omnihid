pub mod alloc_count;
pub mod bench;
pub mod chords;
pub mod config;
pub mod control;
pub mod deploy;
pub mod devices;
pub mod diag;
pub mod driver;
pub mod dropouts;
pub mod install;
pub mod log_tail;
pub mod logger;
pub mod losses;
#[cfg(test)]
mod mic_pattern;
pub mod net;
pub mod ops;
pub mod process;
pub mod realtime;
pub mod router;
pub mod selftest;
pub mod sink;
pub mod slot_fsm;
pub mod state;
#[cfg(test)]
mod tests;
pub mod transport;

// Workspace components available to the daemon and integration tests.
pub use omnimic_audio as audio;
pub use omnimic_denoise as denoise;
pub use omnimic_dsp as dsp;
pub use omnimic_proto as proto;
