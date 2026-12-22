//! The fixed-size unit passed between real-time threads.
use std::ops::{BitOr, BitOrAssign};

pub const RATE: u32 = 48_000;
pub const BLOCK: usize = 480;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameFlags(u32);
impl FrameFlags {
    pub const NONE: Self = Self(0);
    /// Samples were lost before this frame.
    pub const DISCONTINUITY: Self = Self(1);
    /// The samples are silence replacing missing or untrusted input.
    pub const SUBSTITUTED_SILENCE: Self = Self(1 << 1);
    pub const fn bits(self) -> u32 {
        self.0
    }
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}
impl BitOr for FrameFlags {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}
impl BitOrAssign for FrameFlags {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub seq: u64,
    pub host_ns: u64,
    pub route_gen: u32,
    pub flags: FrameFlags,
    pub pcm: [f32; BLOCK],
}
impl Default for Frame {
    fn default() -> Self {
        Self {
            seq: 0,
            host_ns: 0,
            route_gen: 0,
            flags: FrameFlags::NONE,
            pcm: [0.; BLOCK],
        }
    }
}
