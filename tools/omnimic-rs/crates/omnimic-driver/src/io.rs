//! Lock-free, allocation-free realtime IO engine (`GetZeroTimeStamp`, `DoIOOperation`).
#![deny(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use mach2::mach_time::{
    mach_absolute_time, mach_continuous_time, mach_timebase_info, mach_timebase_info_data_t,
};
use omnimic_ring::{Client, Clock, Cycle, GateEngine, Moment, RATE, RingReader};
use std::{
    ptr::null_mut,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence},
    },
};

/// Samples per zero-timestamp period (`kAudioDevicePropertyZeroTimeStampPeriod`).
pub const PERIOD: u64 = 16_384;
/// Maximum simultaneously tracked per-client fade states.
pub const MAX_CLIENTS: usize = 64;

const UNUSED_CLIENT: u64 = u64::MAX;
const NS_PER_SEC: u128 = 1_000_000_000;

/// Clock abstraction so `GetZeroTimeStamp` and `DoIOOperation` can be tested with a fake clock.
pub trait DriverClock: Send + Sync {
    fn timebase(&self) -> (u32, u32);
    fn absolute_ticks(&self) -> u64;
    fn continuous_ticks(&self) -> u64;
}

/// Real macOS Mach clock (`mach_absolute_time` + `mach_continuous_time`).
pub struct MachClock {
    numer: u32,
    denom: u32,
}

impl MachClock {
    pub fn system() -> Self {
        let mut info = mach_timebase_info_data_t { numer: 0, denom: 0 };
        // SAFETY: `info` is a valid out-pointer.
        unsafe { mach_timebase_info(&raw mut info) };
        let numer = if info.numer == 0 { 1 } else { info.numer };
        let denom = if info.denom == 0 { 1 } else { info.denom };
        Self { numer, denom }
    }
}

impl DriverClock for MachClock {
    fn timebase(&self) -> (u32, u32) {
        (self.numer, self.denom)
    }

    fn absolute_ticks(&self) -> u64 {
        // SAFETY: reads a monotonic hardware counter with no preconditions.
        unsafe { mach_absolute_time() }
    }

    fn continuous_ticks(&self) -> u64 {
        // SAFETY: reads a monotonic hardware counter with no preconditions.
        unsafe { mach_continuous_time() }
    }
}

/// Exact `u128` timebase conversion and period math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timebase {
    numer: u32,
    denom: u32,
    ticks_per_period: u128,
}

impl Timebase {
    pub fn new(numer: u32, denom: u32) -> Self {
        let numer = if numer == 0 { 1 } else { numer };
        let denom = if denom == 0 { 1 } else { denom };
        let num = u128::from(PERIOD)
            .saturating_mul(NS_PER_SEC)
            .saturating_mul(u128::from(denom));
        let den = u128::from(RATE).saturating_mul(u128::from(numer));
        let ticks_per_period = num.checked_div(den).unwrap_or(1).max(1);
        Self {
            numer,
            denom,
            ticks_per_period,
        }
    }

    pub fn ticks_per_period(self) -> u128 {
        self.ticks_per_period
    }

    pub fn ticks_to_ns(self, ticks: u64) -> u64 {
        let scaled = u128::from(ticks)
            .saturating_mul(u128::from(self.numer))
            .checked_div(u128::from(self.denom))
            .unwrap_or(0);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

struct MomentClock<'a> {
    clock: &'a dyn DriverClock,
    timebase: Timebase,
}

impl Clock for MomentClock<'_> {
    fn now_ns(&self) -> u64 {
        self.timebase.ticks_to_ns(self.clock.absolute_ticks())
    }

    fn continuous_ns(&self) -> u64 {
        self.timebase.ticks_to_ns(self.clock.continuous_ticks())
    }
}

/// Lock-free IO-epoch guard around an `AtomicPtr<RingReader>`.
///
/// The IO thread enters an epoch slot, verifies the epoch did not advance, reads `current`,
/// and decrements the slot on drop. Control-plane ring swaps advance `epoch` and wait for
/// the previous slot's active reader count to hit zero before dropping (`munmap`ing) the old ring.
pub struct RingSlot {
    current: AtomicPtr<RingReader>,
    epoch: AtomicU64,
    active0: AtomicUsize,
    active1: AtomicUsize,
    swap_lock: Mutex<()>,
}

impl RingSlot {
    pub const fn new() -> Self {
        Self {
            current: AtomicPtr::new(null_mut()),
            epoch: AtomicU64::new(0),
            active0: AtomicUsize::new(0),
            active1: AtomicUsize::new(0),
            swap_lock: Mutex::new(()),
        }
    }

    pub fn is_attached(&self) -> bool {
        !self.current.load(Ordering::Acquire).is_null()
    }

    /// Enter the current IO epoch without locking or allocating.
    pub fn enter(&self) -> RingGuard<'_> {
        let mut e = self.epoch.load(Ordering::Acquire);
        let slot = loop {
            let slot = if e & 1 == 0 {
                &self.active0
            } else {
                &self.active1
            };
            slot.fetch_add(1, Ordering::SeqCst);
            let e2 = self.epoch.load(Ordering::SeqCst);
            if e2 == e {
                break slot;
            }
            slot.fetch_sub(1, Ordering::Release);
            e = e2;
        };
        let ptr = self.current.load(Ordering::Acquire);
        RingGuard { slot, ptr }
    }

    /// Replace the attached ring and wait for all in-flight IO reads from the previous epoch
    /// to finish before returning the old ring for reclamation.
    ///
    /// Writer serialization is enforced internally by `swap_lock` (off the IO thread).
    pub fn swap_and_retire(&self, new_ring: Option<Box<RingReader>>) -> Option<Box<RingReader>> {
        let _writer_guard = match self.swap_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let new_ptr = match new_ring {
            Some(boxed) => Box::into_raw(boxed),
            None => null_mut(),
        };
        let old_ptr = self.current.swap(new_ptr, Ordering::SeqCst);
        let old_epoch = self.epoch.fetch_add(1, Ordering::SeqCst);
        let old_slot = if old_epoch & 1 == 0 {
            &self.active0
        } else {
            &self.active1
        };
        while old_slot.load(Ordering::Acquire) != 0 {
            std::hint::spin_loop();
            std::thread::yield_now();
        }
        if old_ptr.is_null() {
            None
        } else {
            // SAFETY: `old_ptr` came from `Box::into_raw`, writers are serialized by
            // `swap_lock`, and no IO thread can reference it once `old_slot` has drained
            // after `epoch` advanced past `old_epoch`.
            Some(unsafe { Box::from_raw(old_ptr) })
        }
    }
}

impl Default for RingSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RingSlot {
    fn drop(&mut self) {
        let old = self.swap_and_retire(None);
        drop(old);
    }
}

pub struct RingGuard<'a> {
    slot: &'a AtomicUsize,
    ptr: *const RingReader,
}

impl RingGuard<'_> {
    pub fn ring(&self) -> Option<&RingReader> {
        if self.ptr.is_null() {
            None
        } else {
            // SAFETY: while `RingGuard` is alive, `self.slot` is > 0, preventing
            // `swap_and_retire` from freeing `self.ptr`.
            Some(unsafe { &*self.ptr })
        }
    }
}

impl Drop for RingGuard<'_> {
    fn drop(&mut self) {
        self.slot.fetch_sub(1, Ordering::Release);
    }
}

struct ClientSlot {
    client_id: AtomicU64,
    client: Client,
}

impl ClientSlot {
    const fn new() -> Self {
        Self {
            client_id: AtomicU64::new(UNUSED_CLIENT),
            client: Client::new(),
        }
    }
}

/// Fixed-capacity per-client state table for lock-free lookup on the IO thread.
pub struct ClientTable {
    slots: [ClientSlot; MAX_CLIENTS],
    fallback: Client,
}

impl ClientTable {
    pub const fn new() -> Self {
        Self {
            slots: [const { ClientSlot::new() }; MAX_CLIENTS],
            fallback: Client::new(),
        }
    }

    pub fn add_client(&self, client_id: u32) {
        let id = u64::from(client_id);
        for slot in self.slots.iter() {
            if slot.client_id.load(Ordering::Acquire) == id {
                slot.client.reset();
                return;
            }
        }
        for slot in self.slots.iter() {
            if slot
                .client_id
                .compare_exchange(UNUSED_CLIENT, id, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                slot.client.reset();
                return;
            }
        }
    }

    pub fn remove_client(&self, client_id: u32) {
        let id = u64::from(client_id);
        for slot in self.slots.iter() {
            if slot.client_id.load(Ordering::Acquire) == id {
                slot.client_id.store(UNUSED_CLIENT, Ordering::Release);
                return;
            }
        }
    }

    /// Look up or claim a slot for `client_id` without locking or allocating.
    pub fn get_or_claim(&self, client_id: u32) -> &Client {
        let id = u64::from(client_id);
        for slot in self.slots.iter() {
            if slot.client_id.load(Ordering::Acquire) == id {
                return &slot.client;
            }
        }
        for slot in self.slots.iter() {
            if slot
                .client_id
                .compare_exchange(UNUSED_CLIENT, id, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                slot.client.reset();
                return &slot.client;
            }
        }
        &self.fallback
    }
}

impl Default for ClientTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Number of preallocated clock snapshot slots (must be a power of two).
const CLOCK_SLOTS: usize = 8;
const CLOCK_SLOT_MASK: usize = CLOCK_SLOTS.wrapping_sub(1);
const CLOCK_MAX_LAG: u64 = (CLOCK_SLOTS as u64).wrapping_sub(1);

struct ClockSlot {
    anchor_host_time: AtomicU64,
    clock_seed: AtomicU64,
}

impl ClockSlot {
    const fn new() -> Self {
        Self {
            anchor_host_time: AtomicU64::new(0),
            clock_seed: AtomicU64::new(0),
        }
    }
}

/// Wait-free versioned multi-slot snapshot for `(anchor_host_time, clock_seed)`.
///
/// Writers are serialized off the IO thread by `write_lock`, write into `slots[next & MASK]`
/// without touching the currently published slot, and then publish `next` with `SeqCst`.
/// Readers load `g = published.load(Acquire)`, read `slots[g & MASK]`, and only retry
/// (bounded) if the writer lapped `CLOCK_SLOTS - 1` full publications mid-read.
pub struct ClockSnapshotRing {
    slots: [ClockSlot; CLOCK_SLOTS],
    published: AtomicU64,
    write_lock: Mutex<()>,
}

impl ClockSnapshotRing {
    pub const fn new() -> Self {
        Self {
            slots: [const { ClockSlot::new() }; CLOCK_SLOTS],
            published: AtomicU64::new(0),
            write_lock: Mutex::new(()),
        }
    }

    /// Publish a new `(anchor, next_seed)` snapshot into the next ring slot.
    pub fn publish(&self, anchor: u64) {
        let _guard = match self.write_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let cur = self.published.load(Ordering::Relaxed);
        let next = cur.wrapping_add(1);
        let idx = (next as usize) & CLOCK_SLOT_MASK;
        if let Some(slot) = self.slots.get(idx) {
            slot.anchor_host_time.store(anchor, Ordering::Relaxed);
            slot.clock_seed.store(next, Ordering::Relaxed);
        }
        self.published.store(next, Ordering::SeqCst);
    }

    /// Test hook that invokes `on_mid_write` after writing `anchor_host_time` into the
    /// next slot but before writing `clock_seed` or advancing `published`.
    #[cfg(test)]
    pub(crate) fn publish_with_mid_hook<F: FnOnce()>(&self, anchor: u64, on_mid_write: F) {
        let _guard = match self.write_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let cur = self.published.load(Ordering::Relaxed);
        let next = cur.wrapping_add(1);
        let idx = (next as usize) & CLOCK_SLOT_MASK;
        if let Some(slot) = self.slots.get(idx) {
            slot.anchor_host_time.store(anchor, Ordering::Relaxed);
            on_mid_write();
            slot.clock_seed.store(next, Ordering::Relaxed);
        }
        self.published.store(next, Ordering::SeqCst);
    }

    /// Wait-free snapshot read on the realtime IO thread.
    pub fn read(&self) -> (u64, u64) {
        let mut g = self.published.load(Ordering::Acquire);
        for _ in 0..CLOCK_SLOTS {
            let idx = (g as usize) & CLOCK_SLOT_MASK;
            if let Some(slot) = self.slots.get(idx) {
                let anchor = slot.anchor_host_time.load(Ordering::Relaxed);
                let seed = slot.clock_seed.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                let g2 = self.published.load(Ordering::Acquire);
                if g2.wrapping_sub(g) < CLOCK_MAX_LAG {
                    return (anchor, seed);
                }
                g = g2;
            }
        }
        let idx = (g as usize) & CLOCK_SLOT_MASK;
        match self.slots.get(idx) {
            Some(slot) => (
                slot.anchor_host_time.load(Ordering::Acquire),
                slot.clock_seed.load(Ordering::Acquire),
            ),
            None => (0, 0),
        }
    }
}

impl Default for ClockSnapshotRing {
    fn default() -> Self {
        Self::new()
    }
}

/// Realtime-safe state shared between control plane and IO thread.
pub struct RtState {
    pub gate: GateEngine,
    pub ring: RingSlot,
    pub clients: ClientTable,
    pub clock: Box<dyn DriverClock>,
    pub timebase: Timebase,
    pub clock_ring: ClockSnapshotRing,
    pub io_client_count: AtomicU32,
    pub last_session_id: AtomicU64,
    pub poisoned: AtomicBool,
}

impl RtState {
    pub fn new(clock: Box<dyn DriverClock>) -> Self {
        let (numer, denom) = clock.timebase();
        let timebase = Timebase::new(numer, denom);
        Self {
            gate: GateEngine::new(),
            ring: RingSlot::new(),
            clients: ClientTable::new(),
            clock,
            timebase,
            clock_ring: ClockSnapshotRing::new(),
            io_client_count: AtomicU32::new(0),
            last_session_id: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
        }
    }

    pub fn mark_poisoned(&self) {
        self.poisoned.store(true, Ordering::Release);
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    pub fn now_continuous_ns(&self) -> u64 {
        self.timebase.ticks_to_ns(self.clock.continuous_ticks())
    }

    pub fn now_moment(&self) -> Moment {
        let mc = MomentClock {
            clock: self.clock.as_ref(),
            timebase: self.timebase,
        };
        Moment::now(&mc)
    }

    /// Anchor the clock on `0 -> 1` client transition in `StartIO`.
    ///
    /// Reads `DriverClock::absolute_ticks()` BEFORE mutating any snapshot slot so a panic
    /// in the clock implementation cannot wedge publication or readers.
    pub fn anchor_clock(&self) {
        let now = self.clock.absolute_ticks();
        self.clock_ring.publish(now);
        self.gate.close();
    }

    /// Wait-free zero timestamp calculation.
    ///
    /// Returns `(sample_time, host_time, seed)`.
    pub fn get_zero_time_stamp(&self) -> (f64, u64, u64) {
        let (anchor, seed) = self.clock_ring.read();
        let now_ticks = self.clock.absolute_ticks();
        let elapsed_ticks = now_ticks.saturating_sub(anchor);
        let tpp = self.timebase.ticks_per_period();
        let periods = u128::from(elapsed_ticks).checked_div(tpp).unwrap_or(0);
        let sample_frames =
            u64::try_from(periods.saturating_mul(u128::from(PERIOD))).unwrap_or(u64::MAX);
        let host_offset = u64::try_from(periods.saturating_mul(tpp)).unwrap_or(u64::MAX);
        let host_time = anchor.saturating_add(host_offset);
        (sample_frames as f64, host_time, seed)
    }

    /// Lock-free, allocation-free `ReadInput` IO operation.
    pub fn do_io_read_input(&self, client_id: u32, cycle: Cycle, out: &mut [f32]) {
        if self.is_poisoned() {
            out.fill(0.0);
            return;
        }
        let guard = self.ring.enter();
        let now = self.now_moment();
        let client = self.clients.get_or_claim(client_id);
        self.gate.read_cycle(client, guard.ring(), cycle, &now, out);
    }
}
