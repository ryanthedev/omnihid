//! The memory layout that both processes agree on.
use crate::{N, RATE, RING_MAGIC, RING_VERSION};
use std::{
    mem::{offset_of, size_of},
    sync::atomic::AtomicU64,
};

/// The first 64 bytes never change after creation. The producer writes the rest.
#[derive(Debug)]
#[repr(C, align(64))]
pub struct RingHeader {
    pub magic: u64,
    pub version: u32,
    pub header_bytes: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub capacity: u32,
    pub _pad0: u32,
    pub session_id: u64,
    pub _pad1: [u8; 24],
    /// Samples written since creation. Sample `n` is stored at index `n % N`.
    pub write_pos: AtomicU64,
    /// When the producer last wrote, on the continuous clock.
    pub heartbeat_ns: AtomicU64,
    /// Samples before this position belong to an earlier fence and must not be heard.
    pub fence_pos: AtomicU64,
    /// Route generation and activity, see [`pack_fence`].
    pub fence: AtomicU64,
    pub _pad2: [u8; 32],
}
const _: () = {
    assert!(size_of::<RingHeader>() == 128);
    assert!(align_of::<RingHeader>() == 64);
    assert!(offset_of!(RingHeader, magic) == 0);
    assert!(offset_of!(RingHeader, version) == 8);
    assert!(offset_of!(RingHeader, header_bytes) == 12);
    assert!(offset_of!(RingHeader, sample_rate) == 16);
    assert!(offset_of!(RingHeader, channels) == 20);
    assert!(offset_of!(RingHeader, capacity) == 24);
    assert!(offset_of!(RingHeader, _pad0) == 28);
    assert!(offset_of!(RingHeader, session_id) == 32);
    assert!(offset_of!(RingHeader, _pad1) == 40);
    assert!(offset_of!(RingHeader, write_pos) == 64);
    assert!(offset_of!(RingHeader, heartbeat_ns) == 72);
    assert!(offset_of!(RingHeader, fence_pos) == 80);
    assert!(offset_of!(RingHeader, fence) == 88);
    assert!(offset_of!(RingHeader, _pad2) == 96);
};
impl RingHeader {
    pub const BYTES: u32 = 128;
    pub const CAPACITY: u32 = 16_384;

    pub fn new(session_id: u64) -> Self {
        Self {
            magic: RING_MAGIC,
            version: RING_VERSION,
            header_bytes: Self::BYTES,
            sample_rate: RATE,
            channels: 1,
            capacity: Self::CAPACITY,
            _pad0: 0,
            session_id,
            _pad1: [0; 24],
            write_pos: AtomicU64::new(0),
            heartbeat_ns: AtomicU64::new(0),
            fence_pos: AtomicU64::new(0),
            fence: AtomicU64::new(0),
            _pad2: [0; 32],
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct Ring {
    pub header: RingHeader,
    pub samples: [f32; N],
}
const _: () = {
    assert!(RingHeader::BYTES as usize == size_of::<RingHeader>());
    assert!(RingHeader::CAPACITY as usize == N);
    assert!(N.is_power_of_two());
    assert!(offset_of!(Ring, samples) == 128);
    assert!(size_of::<Ring>() == 128 + N * size_of::<f32>());
};
impl Ring {
    pub fn new(session_id: u64) -> Self {
        Self {
            header: RingHeader::new(session_id),
            samples: [0.; N],
        }
    }
}

/// The generation is in the upper half, so newer fences compare greater.
pub fn pack_fence(route_gen: u32, active: bool) -> u64 {
    (u64::from(route_gen) << 32) | u64::from(active)
}
pub fn unpack_fence(word: u64) -> (u32, bool) {
    let [a, b, c, d, ..] = word.to_be_bytes();
    (u32::from_be_bytes([a, b, c, d]), word & 1 != 0)
}
