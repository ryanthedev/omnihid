pub mod config;
pub mod control;
pub mod devices;
pub mod log_tail;
pub mod logger;
pub mod net;
pub mod router;
pub mod sink;
pub mod slot_fsm;
pub mod state;
#[cfg(test)]
mod tests;
pub mod transport;

// Workspace components available to the daemon and integration tests.
pub use omnimic_audio as audio;
pub use omnimic_dsp as dsp;
pub use omnimic_proto as proto;
