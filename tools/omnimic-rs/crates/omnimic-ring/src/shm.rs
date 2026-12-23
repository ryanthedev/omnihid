//! The producer's and the driver's side of the shared mapping.
use crate::{
    BLOCK, EXPIRY_US, N, RATE, RING_MAGIC, RING_VERSION, Ring, RingHeader, pack_fence, unpack_fence,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use std::{
    ffi::{CStr, CString},
    fmt, io,
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr::{NonNull, null_mut},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering, fence},
    },
};

const PREFIX: &str = "/omnimic.";
/// 126 random bits. With the prefix that makes 30 bytes, and macOS allows 31.
const RANDOM_CHARS: usize = 21;
/// The producer may write. Others, including the driver's user, may only read.
const MODE: libc::mode_t = 0o604;
const PERMISSIONS: libc::mode_t = 0o7777;
const WRITABLE_BY_OTHERS: libc::mode_t = 0o022;
const EXPIRY_NS: u64 = EXPIRY_US * 1000;

#[derive(Debug)]
pub enum RingError {
    /// A system call failed.
    Os(&'static str, io::Error),
    /// The name contains a zero byte.
    Name,
    /// The object belongs to this user instead of the expected one.
    Owner(u32),
    /// The object has these permissions, which are not acceptable.
    Mode(u32),
    /// The object has this size, which is not that of a [`Ring`].
    Size(i64),
    /// This header field does not match.
    Header(&'static str),
}
impl fmt::Display for RingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Os(call, error) => write!(f, "{call} failed: {error}"),
            Self::Name => f.write_str("ring name contains a zero byte"),
            Self::Owner(uid) => write!(f, "ring is owned by unexpected user {uid}"),
            Self::Mode(mode) => write!(f, "ring has unacceptable mode {mode:o}"),
            Self::Size(size) => write!(f, "ring has unexpected size {size}"),
            Self::Header(field) => write!(f, "ring header has unexpected {field}"),
        }
    }
}
impl std::error::Error for RingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Os(_, error) => Some(error),
            _ => None,
        }
    }
}
/// The error of the system call that just failed.
fn os(call: &'static str) -> RingError {
    RingError::Os(call, io::Error::last_os_error())
}

/// Shared memory, or a heap allocation in tests.
struct Mapping {
    ring: NonNull<Ring>,
    heap: bool,
}
// SAFETY: the memory stays valid until drop from any thread. After creation it is only
// accessed atomically, except for header fields that never change.
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}
impl Mapping {
    fn shared(fd: &OwnedFd, protection: libc::c_int) -> Result<Self, RingError> {
        // SAFETY: a new mapping at an address of the kernel's choice.
        let address = unsafe {
            libc::mmap(
                null_mut(),
                size_of::<Ring>(),
                protection,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(os("mmap"));
        }
        let ring = NonNull::new(address.cast()).ok_or(RingError::Header("address"))?;
        Ok(Self { ring, heap: false })
    }
    fn heap(ring: Box<Ring>) -> Self {
        let ring = NonNull::from(Box::leak(ring));
        Self { ring, heap: true }
    }
    fn write_pos(&self) -> &AtomicU64 {
        // SAFETY: valid until drop, and only accessed atomically.
        unsafe { &(*self.ring.as_ptr()).header.write_pos }
    }
    fn heartbeat_ns(&self) -> &AtomicU64 {
        // SAFETY: as above.
        unsafe { &(*self.ring.as_ptr()).header.heartbeat_ns }
    }
    fn fence_pos(&self) -> &AtomicU64 {
        // SAFETY: as above.
        unsafe { &(*self.ring.as_ptr()).header.fence_pos }
    }
    fn fence(&self) -> &AtomicU64 {
        // SAFETY: as above.
        unsafe { &(*self.ring.as_ptr()).header.fence }
    }
    /// The bits of the sample at `position`. The producer can overwrite one while it is
    /// read, so samples must be atomic, too.
    fn sample(&self, position: u64) -> &AtomicU32 {
        // Lossless, because N is far below any integer limit.
        let index = (position % N as u64) as usize;
        // SAFETY: `index` is below N. `AtomicU32` has the size and alignment of `f32`.
        unsafe {
            let samples = &raw const (*self.ring.as_ptr()).samples;
            &*samples.cast::<AtomicU32>().add(index)
        }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        if self.heap {
            // SAFETY: `heap` leaked this box, and nothing refers to it any more.
            drop(unsafe { Box::from_raw(self.ring.as_ptr()) });
        } else {
            // SAFETY: `shared` made this mapping, and nothing refers to it any more.
            unsafe { libc::munmap(self.ring.as_ptr().cast(), size_of::<Ring>()) };
        }
    }
}

/// The name of an object that this process created, removed on drop.
struct Link {
    name: CString,
    linked: bool,
}
impl Link {
    fn remove(&mut self) -> Result<(), RingError> {
        if !self.linked {
            return Ok(());
        }
        // SAFETY: a valid C string.
        if unsafe { libc::shm_unlink(self.name.as_ptr()) } != 0 {
            let error = io::Error::last_os_error();
            // Somebody else already removed it, which is just as good.
            if error.raw_os_error() != Some(libc::ENOENT) {
                return Err(RingError::Os("shm_unlink", error));
            }
        }
        self.linked = false;
        Ok(())
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        // There is nobody to tell. The object then lasts until the next restart.
        let _ = self.remove();
    }
}

fn open(name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> Result<OwnedFd, RingError> {
    // SAFETY: a valid C string, and the mode as the variadic argument, promoted to `int`.
    let fd = unsafe { libc::shm_open(name.as_ptr(), flags, libc::c_uint::from(mode)) };
    if fd < 0 {
        return Err(os("shm_open"));
    }
    // SAFETY: a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}
fn status(fd: &OwnedFd) -> Result<libc::stat, RingError> {
    let mut stat = MaybeUninit::uninit();
    // SAFETY: a valid descriptor and out-pointer.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(os("fstat"));
    }
    // SAFETY: `fstat` succeeded, so it filled this in.
    Ok(unsafe { stat.assume_init() })
}
/// Set the exact permissions whatever the umask. On macOS `shm_open` ignores the umask, and
/// `fchmod` fails with EINVAL for shared memory. So change the mode only if it is wrong, and
/// fail when that is impossible.
fn set_mode(fd: &OwnedFd) -> Result<(), RingError> {
    if status(fd)?.st_mode & PERMISSIONS == MODE {
        return Ok(());
    }
    // SAFETY: a valid descriptor.
    if unsafe { libc::fchmod(fd.as_raw_fd(), MODE) } != 0 {
        return Err(os("fchmod"));
    }
    match status(fd)?.st_mode & PERMISSIONS {
        MODE => Ok(()),
        mode => Err(RingError::Mode(mode.into())),
    }
}
/// The size that `fstat` reports for a ring. macOS rounds shared memory up to whole pages.
fn object_size() -> Result<i64, RingError> {
    // SAFETY: has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(page)
        .ok()
        .filter(|page| *page > 0)
        .and_then(|page| i64::try_from(size_of::<Ring>().next_multiple_of(page)).ok())
        .ok_or_else(|| os("sysconf"))
}
fn random<const L: usize>() -> Result<[u8; L], RingError> {
    let mut bytes = [0; L];
    getrandom::getrandom(&mut bytes).map_err(|e| {
        let code = e.raw_os_error();
        let unknown = || io::Error::other(e.to_string());
        RingError::Os(
            "getrandom",
            code.map_or_else(unknown, io::Error::from_raw_os_error),
        )
    })?;
    Ok(bytes)
}

/// The producer's side. Dropping it removes the name, but readers keep their mapping.
pub struct RingWriter {
    map: Arc<Mapping>,
    /// `None` on the heap.
    link: Option<Link>,
    session_id: u64,
}
impl RingWriter {
    /// Create a ring under a new random name.
    pub fn create() -> Result<Self, RingError> {
        let mut name = BASE64_URL_SAFE_NO_PAD.encode(random::<16>()?);
        name.truncate(RANDOM_CHARS);
        let name = CString::new(format!("{PREFIX}{name}")).map_err(|_| RingError::Name)?;
        // Positive as an `i64`, too, because that is what a `CFNumber` can hold. Zero means
        // no session.
        let session_id = (u64::from_ne_bytes(random()?) >> 1).max(1);

        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;
        let fd = open(&name, flags, MODE)?;
        // From here on, an early return removes the name.
        let link = Link { name, linked: true };
        set_mode(&fd)?;
        let size = i64::try_from(size_of::<Ring>()).map_err(|_| RingError::Size(i64::MAX))?;
        // macOS allows this only once, so the object can never shrink under a reader.
        // SAFETY: a valid descriptor.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } != 0 {
            return Err(os("ftruncate"));
        }
        let map = Mapping::shared(&fd, libc::PROT_READ | libc::PROT_WRITE)?;
        // SAFETY: the mapping is writable, large enough and page-aligned. Nobody else knows
        // its name yet. New shared memory is zero, so the samples are already silent.
        unsafe { (&raw mut (*map.ring.as_ptr()).header).write(RingHeader::new(session_id)) };
        Ok(Self {
            map: Arc::new(map),
            link: Some(link),
            session_id,
        })
    }
    /// The name to give to [`RingReader::open_readonly`]. Empty for a heap ring.
    pub fn name(&self) -> &str {
        let link = self.link.as_ref();
        link.and_then(|l| l.name.to_str().ok()).unwrap_or_default()
    }
    pub fn session_id(&self) -> u64 {
        self.session_id
    }
    /// Samples written so far.
    pub fn write_pos(&self) -> u64 {
        // Only this side ever changes it.
        self.map.write_pos().load(Ordering::Relaxed)
    }
    /// Hide everything written so far, and say whether what follows may be heard.
    pub fn set_fence(&mut self, route_gen: u32, active: bool) {
        let position = self.write_pos();
        self.map.fence_pos().store(position, Ordering::Release);
        let word = pack_fence(route_gen, active);
        self.map.fence().store(word, Ordering::Release);
    }
    /// Append samples. An empty slice only renews the heartbeat.
    pub fn write_samples(&mut self, samples: &[f32], now_continuous_ns: u64) {
        let mut position = self.write_pos();
        // Readers rely on at most one block being written ahead of `write_pos`.
        for chunk in samples.chunks(BLOCK) {
            // Whoever sees a sample from below then also sees the current `write_pos`.
            fence(Ordering::Release);
            for sample in chunk {
                let slot = self.map.sample(position);
                slot.store(sample.to_bits(), Ordering::Relaxed);
                position = position.wrapping_add(1);
            }
            self.map.write_pos().store(position, Ordering::Release);
        }
        let heartbeat = self.map.heartbeat_ns();
        heartbeat.store(now_continuous_ns, Ordering::Release);
    }
    /// Remove the name, so that nobody else can open the ring. Safe to call again.
    pub fn unlink(&mut self) -> Result<(), RingError> {
        self.link.as_mut().map_or(Ok(()), Link::remove)
    }
}

/// What a reader sees of the producer at one time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Progress {
    pub heartbeat_ns: u64,
    pub write_pos: u64,
    pub active: bool,
    pub fence_pos: u64,
}

/// The driver's side. It cannot modify the ring.
pub struct RingReader {
    map: Arc<Mapping>,
    session_id: u64,
}
impl RingReader {
    /// Map the ring called `name` if `expected_uid` owns it and only they can write to it.
    /// This makes system calls, so never call it on an audio thread.
    pub fn open_readonly(name: &str, expected_uid: u32) -> Result<Self, RingError> {
        let name = CString::new(name).map_err(|_| RingError::Name)?;
        let fd = open(&name, libc::O_RDONLY, 0)?;
        let stat = status(&fd)?;
        if stat.st_uid != expected_uid {
            return Err(RingError::Owner(stat.st_uid));
        }
        if stat.st_mode & WRITABLE_BY_OTHERS != 0 {
            let mode = stat.st_mode & PERMISSIONS;
            return Err(RingError::Mode(mode.into()));
        }
        if stat.st_size != object_size()? {
            return Err(RingError::Size(stat.st_size));
        }
        Self::validated(Mapping::shared(&fd, libc::PROT_READ)?)
    }
    /// A reader of plain memory, for tests in this and other crates.
    #[doc(hidden)]
    pub fn from_box_for_test(ring: Box<Ring>) -> Result<Self, RingError> {
        Self::validated(Mapping::heap(ring))
    }
    fn validated(map: Mapping) -> Result<Self, RingError> {
        // SAFETY: valid memory. The producer never changes these fields after creation.
        let header = unsafe { &raw const (*map.ring.as_ptr()).header };
        macro_rules! expect {
            ($($field:ident == $value:expr),* $(,)?) => {$(
                // SAFETY: as above.
                if unsafe { (*header).$field } != $value {
                    return Err(RingError::Header(stringify!($field)));
                }
            )*};
        }
        expect!(
            magic == RING_MAGIC,
            version == RING_VERSION,
            header_bytes == RingHeader::BYTES,
            sample_rate == RATE,
            channels == 1,
            capacity == RingHeader::CAPACITY,
        );
        // SAFETY: as above.
        let session_id = unsafe { (*header).session_id };
        let map = Arc::new(map);
        Ok(Self { map, session_id })
    }
    pub fn session_id(&self) -> u64 {
        self.session_id
    }
    /// The route generation, and whether the producer lets its audio be heard.
    pub fn fence(&self) -> (u32, bool) {
        unpack_fence(acquire(self.map.fence()))
    }
    /// Whether the producer wrote recently, at a time on the continuous clock.
    pub fn is_fresh(&self, now_continuous_ns: u64) -> bool {
        is_fresh(acquire(self.map.heartbeat_ns()), now_continuous_ns)
    }
    /// The reverse of the order in which the producer writes. So `write_pos` is as new as
    /// the heartbeat, no sample before it is newer than the fence, and `fence_pos` belongs
    /// to `active` or to a later fence.
    pub(crate) fn progress(&self) -> Progress {
        let heartbeat_ns = acquire(self.map.heartbeat_ns());
        let write_pos = self.write_pos();
        let (_, active) = self.fence();
        let fence_pos = acquire(self.map.fence_pos());
        Progress {
            heartbeat_ns,
            write_pos,
            active,
            fence_pos,
        }
    }
    pub(crate) fn write_pos(&self) -> u64 {
        acquire(self.map.write_pos())
    }
    pub(crate) fn sample(&self, position: u64) -> f32 {
        f32::from_bits(self.map.sample(position).load(Ordering::Relaxed))
    }
    /// Whether every sample since `position` that was read before this call is intact.
    pub(crate) fn still_holds(&self, position: u64) -> bool {
        // Whoever saw an overwritten sample now also sees how far the producer was.
        fence(Ordering::Acquire);
        let written = self.map.write_pos().load(Ordering::Relaxed);
        written.wrapping_sub(position) <= (N - BLOCK) as u64
    }
}

pub(crate) fn is_fresh(heartbeat_ns: u64, now_ns: u64) -> bool {
    // The producer may have written after `now_ns` was read.
    now_ns.saturating_sub(heartbeat_ns) < EXPIRY_NS
}
/// Rust only promises that relaxed loads work on a read-only mapping.
fn acquire(cell: &AtomicU64) -> u64 {
    let value = cell.load(Ordering::Relaxed);
    fence(Ordering::Acquire);
    value
}

/// Both sides of a ring in plain memory, for tests in this and other crates.
#[doc(hidden)]
pub fn heap_ring_for_test(session_id: u64) -> (RingWriter, RingReader) {
    let map = Arc::new(Mapping::heap(Box::new(Ring::new(session_id))));
    let writer = RingWriter {
        map: Arc::clone(&map),
        link: None,
        session_id,
    };
    (writer, RingReader { map, session_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwritten_samples_are_noticed_one_block_early() {
        let (mut writer, reader) = heap_ring_for_test(1);
        writer.write_samples(&vec![1.; N - BLOCK], 0);
        assert!(reader.still_holds(0));
        // From here on, the next block may already be replacing sample 0.
        writer.write_samples(&[1.], 0);
        assert!(!reader.still_holds(0));
        assert!(reader.still_holds(1));
    }
    #[test]
    fn samples_wrap_around_the_capacity() {
        let (mut writer, reader) = heap_ring_for_test(1);
        let samples: Vec<f32> = (0..N + 1000).map(|n| n as f32).collect();
        writer.write_samples(&samples, 0);
        assert_eq!(writer.write_pos(), (N + 1000) as u64);
        assert_eq!(reader.sample(N as u64), N as f32);
        assert_eq!(reader.sample(0), N as f32);
        assert_eq!(reader.sample(1000), 1000.);
    }
    #[test]
    fn a_fence_hides_everything_written_before() {
        let (mut writer, reader) = heap_ring_for_test(1);
        writer.write_samples(&[1.; 700], 5);
        writer.set_fence(u32::MAX, true);
        writer.write_samples(&[2.; 10], 6);
        let progress = reader.progress();
        assert_eq!((progress.fence_pos, progress.write_pos), (700, 710));
        assert_eq!((progress.heartbeat_ns, progress.active), (6, true));
        assert_eq!(reader.fence(), (u32::MAX, true));
        writer.set_fence(0, false);
        assert_eq!(reader.fence(), (0, false));
    }
}
