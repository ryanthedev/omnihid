//! Shared audio ring buffer for OmniMic.
//!
//! One producer owns a POSIX shared-memory object and writes mono 48 kHz samples into it.
//! `OmniMic.driver` maps the object read-only and plays it through a [`GateEngine`], which
//! never allocates, locks or makes a system call.
//!
//! Every time in nanoseconds shared between the two processes is `mach_continuous_time`,
//! which keeps running while the system sleeps.
mod gate;
mod layout;
mod moment;
mod shm;

pub use gate::{Client, Cycle, GateEngine};
pub use layout::{Ring, RingHeader, pack_fence, unpack_fence};
pub use moment::{Clock, Moment, ROUNDING_NS};
pub use shm::{RingError, RingReader, RingWriter, heap_ring_for_test};

/// Samples per second.
pub const RATE: u32 = 48_000;
/// Samples in one 10 ms block.
pub const BLOCK: usize = 480;
/// Capacity of the ring in samples.
pub const N: usize = 16_384;
/// Age of the producer's heartbeat at which its audio is no longer played.
pub const EXPIRY_US: u64 = 250_000;
/// Samples over which output that is cut off falls to zero, and new output rises.
pub const RELEASE: usize = 96;
/// Samples between the producer's position and playback after the gate opens.
pub const TARGET_DELAY: u64 = 960;
/// Playback further behind the producer than this closes the gate.
pub const MAX_LAG: u64 = 8_192;
pub const OMNIMIC_NAME: &str = "OmniMic";
pub const OMNIMIC_UID: &str = "OmniMic_UID";
pub const DRIVER_BUNDLE_ID: &str = "com.omnihid.omnimic.driver";
/// Device property that takes the name of the ring to attach.
pub const PROP_RING_SELECTOR: u32 = u32::from_be_bytes(*b"omrg");
/// Device property that reports the driver's status.
pub const PROP_STATUS_SELECTOR: u32 = u32::from_be_bytes(*b"omst");
pub const RING_MAGIC: u64 = u64::from_le_bytes(*b"OMNIRING");
pub const RING_VERSION: u32 = 1;
