pub mod config;
pub mod control;
pub mod log_tail;
pub mod logger;
pub mod net;
pub mod router;
pub mod sink;
pub mod slot_fsm;
pub mod state;
pub mod transport;
#[cfg(test)]
mod tests;

// Workspace components available to the daemon and integration tests.
pub use omnimic_audio as audio;
pub use omnimic_dsp as dsp;
pub use omnimic_proto as proto;
