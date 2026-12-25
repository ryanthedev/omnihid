use crate::config::RebootMutePolicy;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Snapshot {
    pub route_gen: u32,
    pub observed_slot: Option<u8>,
    pub locked_slot: Option<u8>,
    pub muted: bool,
    pub effective_target: Option<u8>,
}
/// A single publication makes the target and its generation inseparable. Sequential
/// consistency orders route changes against each remote's record of sent audio.
pub struct Routing(AtomicU64);
impl Routing {
    pub fn new(muted: bool) -> Self {
        Self(AtomicU64::new((1 << 32) | u64::from(muted)))
    }
    pub fn load(&self) -> Snapshot {
        let word = self.0.load(Ordering::SeqCst);
        let slot = |shift: u32| u8::try_from((word >> shift) & 7).unwrap().checked_sub(1);
        Snapshot {
            route_gen: u32::try_from(word >> 32).unwrap(),
            observed_slot: slot(1),
            locked_slot: slot(4),
            muted: word & 1 != 0,
            effective_target: slot(7),
        }
    }
    /// The control loop is the sole writer. A locked route does not depend on `observed`,
    /// which is `None` while the slot is unknown. Only a new target starts a generation, so
    /// that nothing else interrupts the audio, or `interrupted`, if it must not go on.
    pub(crate) fn publish(
        &self,
        observed: Option<u8>,
        locked: Option<u8>,
        muted: bool,
        interrupted: bool,
    ) {
        let encode = |s: Option<u8>| {
            s.map_or(0, |n| {
                assert!(n < 4);
                u64::from(n) + 1
            })
        };
        let target = if muted { None } else { locked.or(observed) };
        let bits = u64::from(muted)
            | (encode(observed) << 1)
            | (encode(locked) << 4)
            | (encode(target) << 7);
        let old = self.load();
        let generation = if interrupted || old.effective_target != target {
            old.route_gen
                .checked_add(1)
                .expect("route generation exhausted")
        } else {
            old.route_gen
        };
        self.0
            .store((u64::from(generation) << 32) | bits, Ordering::SeqCst);
    }
}
fn valid_boot_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}
pub fn boot_id() -> io::Result<String> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()?;
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || !valid_boot_id(&id) {
        return Err(io::Error::other(format!(
            "sysctl kern.bootsessionuuid failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(id)
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    boot_session_uuid: String,
    muted: bool,
}
pub fn restore(path: &Path, boot: &str, policy: RebootMutePolicy) -> io::Result<bool> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(matches!(policy, RebootMutePolicy::AlwaysMuted));
        }
        Err(e) => return Err(e),
    };
    let Ok(saved) = serde_json::from_slice::<Saved>(&bytes) else {
        return Ok(true);
    };
    if !valid_boot_id(&saved.boot_session_uuid) {
        return Ok(true);
    }
    if saved.boot_session_uuid.eq_ignore_ascii_case(boot) {
        return Ok(saved.muted);
    }
    Ok(match policy {
        RebootMutePolicy::Reset => false,
        RebootMutePolicy::Preserve => saved.muted,
        RebootMutePolicy::AlwaysMuted => true,
    })
}
pub fn save(path: &Path, boot: &str, muted: bool) -> io::Result<()> {
    atomic_json(
        path,
        &Saved {
            boot_session_uuid: boot.into(),
            muted,
        },
    )
}
pub(crate) fn atomic_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes, 0o600)
}
/// Replace a file so that a crash leaves either the old or the new one.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut nonce = [0; 8];
    getrandom::getrandom(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
    let tmp = parent.join(format!(".omnimic-{}.tmp", u64::from_ne_bytes(nonce)));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result?;
    File::open(parent)?.sync_all()
}
