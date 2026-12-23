//! Real shared memory within this process.
use omnimic_ring::*;
use std::{
    ffi::CString,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

fn uid() -> u32 {
    // SAFETY: has no preconditions.
    unsafe { libc::geteuid() }
}
fn shm_open(name: &str, flags: i32, mode: u32) -> io::Result<OwnedFd> {
    let name = CString::new(name).unwrap();
    // SAFETY: a valid C string.
    let fd = unsafe { libc::shm_open(name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}
/// A hand-made object that is removed on drop.
struct Object(String, OwnedFd);
impl Object {
    fn new(tag: &str, mode: u32, size: i64) -> Self {
        let name = format!("/omt.{}.{tag}", std::process::id());
        let fd = shm_open(&name, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, mode).unwrap();
        // SAFETY: a valid descriptor.
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), size) }, 0);
        Self(name, fd)
    }
}
impl Drop for Object {
    fn drop(&mut self) {
        let name = CString::new(self.0.as_str()).unwrap();
        // SAFETY: a valid C string.
        unsafe { libc::shm_unlink(name.as_ptr()) };
    }
}
fn stat(fd: &OwnedFd) -> libc::stat {
    // SAFETY: all-zero is a valid `stat`, and the arguments are valid.
    unsafe {
        let mut stat = std::mem::zeroed();
        assert_eq!(libc::fstat(fd.as_raw_fd(), &raw mut stat), 0);
        stat
    }
}
fn os_code(error: &RingError) -> Option<i32> {
    match error {
        RingError::Os(_, error) => error.raw_os_error(),
        _ => None,
    }
}
fn ring_bytes() -> i64 {
    i64::try_from(size_of::<Ring>()).unwrap()
}

#[test]
fn names_fit_the_limit_and_differ() {
    let (a, b) = (RingWriter::create().unwrap(), RingWriter::create().unwrap());
    assert_ne!(a.name(), b.name());
    assert_ne!(a.session_id(), b.session_id());
    for ring in [&a, &b] {
        assert!(i64::try_from(ring.session_id()).is_ok_and(|id| id > 0));
        let random = ring.name().strip_prefix("/omnimic.").unwrap();
        assert_eq!((ring.name().len(), random.len()), (30, 21));
        let valid = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_';
        assert!(random.bytes().all(valid));
        assert!(RingReader::open_readonly(ring.name(), uid()).is_ok());
    }
    // One more than macOS allows.
    let long = format!("/{}", "x".repeat(31));
    assert_eq!(long.len(), 32);
    let error = RingReader::open_readonly(&long, uid()).err().unwrap();
    assert_eq!(os_code(&error), Some(libc::ENAMETOOLONG));
    assert!(matches!(
        RingReader::open_readonly("/a\0b", uid()),
        Err(RingError::Name)
    ));
}

#[test]
fn the_mode_is_exact_whatever_the_umask() {
    for umask in [0, 0o022, 0o077, 0o777] {
        // SAFETY: has no preconditions. Nothing else here depends on the umask.
        let old = unsafe { libc::umask(umask) };
        let ring = RingWriter::create();
        // SAFETY: as above.
        unsafe { libc::umask(old) };
        let ring = ring.unwrap();
        let fd = shm_open(ring.name(), libc::O_RDONLY, 0).unwrap();
        assert_eq!(stat(&fd).st_mode & 0o7777, 0o604, "umask {umask:o}");
        assert_eq!(stat(&fd).st_uid, uid());
    }
}

#[test]
fn a_mapping_survives_unlink_and_the_writer() {
    let mut writer = RingWriter::create().unwrap();
    let name = writer.name().to_owned();
    let reader = RingReader::open_readonly(&name, uid()).unwrap();
    assert_eq!(reader.session_id(), writer.session_id());
    writer.unlink().unwrap();
    writer.unlink().unwrap();
    let error = RingReader::open_readonly(&name, uid()).err().unwrap();
    assert_eq!(os_code(&error), Some(libc::ENOENT));

    // Both sides still share the memory.
    let gate = GateEngine::new();
    let client = Client::new();
    let now = Moment::from_readings(5, 5, 5);
    let mut out = [0.; 480];
    writer.set_fence(9, true);
    assert_eq!(reader.fence(), (9, true));
    for n in 1..=8 {
        writer.write_samples(&[0.5; 480], 5);
        let cycle = Cycle {
            input_sample_time: (n - 1) * 480,
            current_sample_time: n * 480,
        };
        gate.read_cycle(&client, Some(&reader), cycle, &now, &mut out);
    }
    assert_eq!(out, [0.5; 480]);
    drop(writer);
    assert!(reader.is_fresh(5));
    assert!(!reader.is_fresh(5 + EXPIRY_US * 1000));
}

#[test]
fn dropping_the_writer_removes_the_name() {
    let writer = RingWriter::create().unwrap();
    let name = writer.name().to_owned();
    assert!(shm_open(&name, libc::O_RDONLY, 0).is_ok());
    drop(writer);
    let error = shm_open(&name, libc::O_RDONLY, 0).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn a_removed_name_is_not_an_error() {
    let mut writer = RingWriter::create().unwrap();
    let name = CString::new(writer.name()).unwrap();
    // SAFETY: a valid C string.
    assert_eq!(unsafe { libc::shm_unlink(name.as_ptr()) }, 0);
    writer.unlink().unwrap();
}

#[test]
fn read_only_objects_cannot_be_mapped_writable() {
    let writer = RingWriter::create().unwrap();
    let fd = shm_open(writer.name(), libc::O_RDONLY, 0).unwrap();
    // SAFETY: a new mapping, which must fail.
    let address = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size_of::<Ring>(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    assert_eq!(address, libc::MAP_FAILED);
}

#[test]
fn the_size_is_final() {
    let writer = RingWriter::create().unwrap();
    let fd = shm_open(writer.name(), libc::O_RDWR, 0).unwrap();
    // SAFETY: a valid descriptor.
    assert_ne!(unsafe { libc::ftruncate(fd.as_raw_fd(), 0) }, 0);
}

#[test]
fn foreign_objects_are_rejected() {
    let writer = RingWriter::create().unwrap();
    let other = uid() + 1;
    assert!(matches!(
        RingReader::open_readonly(writer.name(), other),
        Err(RingError::Owner(owner)) if owner == uid()
    ));
    for mode in [0o624, 0o606, 0o666] {
        let object = Object::new(&format!("m{mode:o}"), mode, ring_bytes());
        assert!(matches!(
            RingReader::open_readonly(&object.0, uid()),
            Err(RingError::Mode(found)) if found == mode
        ));
    }
    // One page less and one page more than a ring.
    let page = 16_384;
    for (tag, size) in [
        ("small", ring_bytes() - page),
        ("large", ring_bytes() + page),
    ] {
        let object = Object::new(tag, 0o604, size);
        assert!(matches!(
            RingReader::open_readonly(&object.0, uid()),
            Err(RingError::Size(found)) if found == stat(&object.1).st_size
        ));
    }
    // Everything fits, but nobody wrote a header.
    let object = Object::new("blank", 0o604, ring_bytes());
    assert!(matches!(
        RingReader::open_readonly(&object.0, uid()),
        Err(RingError::Header("magic"))
    ));
}
