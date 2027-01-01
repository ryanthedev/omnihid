//! `omnimic driver`: build, sign, inspect, install, and uninstall `OmniMic.driver`.
use crate::{
    audio::{
        backend::{AudioBackend, Direction},
        hal::HalBackend,
    },
    config::Config,
    ops::{Call, Identity, Input, Ops, quote, remote_path, utf8, workspace_root},
    sink::RingDriverBridge,
};
use omnimic_ring::{DRIVER_BUNDLE_ID, OMNIMIC_UID, RATE};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, OsStr},
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const HAL_DIR: &str = "/Library/Audio/Plug-Ins/HAL";
pub const INSTALLED_BUNDLE: &str = "/Library/Audio/Plug-Ins/HAL/OmniMic.driver";
pub const BACKUP_DIR: &str = "/Library/Application Support/OmniMic/backup";
pub const STAGE_DIR: &str = "/Library/Application Support/OmniMic/stage";
pub const DRIVER_LOCK: &str = "/Library/Application Support/OmniMic/driver.lock";
pub const DRIVER_TEAM_ID: &str = "L766335HP7";
pub const DRIVER_TARGET: &str = "aarch64-apple-darwin";
pub const DRIVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const VERIFY_POLL: Duration = Duration::from_millis(150);
/// How long `coreaudiod` may take to exit after SIGTERM before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(1);
/// Proves that `sudo -n true` succeeded on a remote host. Some SSH transports report exit 0
/// for a failed remote command, so the exit status alone proves nothing.
const REMOTE_SUDO_TOKEN: &str = "OMNIMIC_SUDO_OK";
const REMOTE_SUDO_PROBE: &str = "sudo -n true 2>/dev/null && printf OMNIMIC_SUDO_OK";
const MAX_BUNDLE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;
const MAX_BUNDLE_FILES: usize = 32;
const PLUTIL_OUTPUT_CAP: usize = 4096;
const PLUTIL_TIMEOUT: Duration = Duration::from_secs(5);

/// Render `Info.plist` from `Info.plist.template`, substituting version and producer UID.
pub fn render_info_plist(template: &str, version: &str, producer_uid: u32) -> io::Result<String> {
    if version.is_empty() || version.contains('<') || version.contains('>') || version.contains('&')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bundle version {version:?}"),
        ));
    }
    let rendered = template
        .replace("__VERSION__", version)
        .replace("__PRODUCER_UID__", &producer_uid.to_string());
    if rendered.contains("__VERSION__") || rendered.contains("__PRODUCER_UID__") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsubstituted placeholder remained in Info.plist",
        ));
    }
    Ok(rendered)
}

/// Pure-Rust SHA-256 (FIPS 180-4) so `omnimic` needs no extra Cargo dependency.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, bytes) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

/// Strip signature-dependent Mach-O fields (`LC_CODE_SIGNATURE` blob + dataoff/datasize and
/// `__LINKEDIT` vmsize/filesize) so re-signing identical Mach-O bytes with `--timestamp`
/// produces the exact same digest. Non-Mach-O inputs are returned unchanged.
fn normalize_macho_for_hash(bytes: &[u8]) -> Vec<u8> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_CODE_SIGNATURE: u32 = 0x1d;
    const HEADER_LEN: usize = 32;

    if bytes.len() < HEADER_LEN {
        return bytes.to_vec();
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != MH_MAGIC_64 {
        return bytes.to_vec();
    }
    let ncmds = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    let sizeofcmds = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as usize;
    let Some(cmds_end) = HEADER_LEN.checked_add(sizeofcmds) else {
        return bytes.to_vec();
    };
    if cmds_end > bytes.len() {
        return bytes.to_vec();
    }

    let mut off = HEADER_LEN;
    let mut linkedit_off: Option<usize> = None;
    let mut codesig_off: Option<(usize, usize)> = None;
    for _ in 0..ncmds {
        if off + 8 > cmds_end {
            return bytes.to_vec();
        }
        let cmd = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        let cmdsize = u32::from_le_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]) as usize;
        if cmdsize < 8 || off.checked_add(cmdsize).is_none_or(|end| end > cmds_end) {
            return bytes.to_vec();
        }
        if cmd == LC_SEGMENT_64 && cmdsize >= 72 && &bytes[off + 8..off + 19] == b"__LINKEDIT\0" {
            linkedit_off = Some(off);
        } else if cmd == LC_CODE_SIGNATURE && cmdsize >= 16 {
            let dataoff = u32::from_le_bytes([
                bytes[off + 8],
                bytes[off + 9],
                bytes[off + 10],
                bytes[off + 11],
            ]) as usize;
            codesig_off = Some((off, dataoff));
        }
        off += cmdsize;
    }

    let Some((cs_off, dataoff)) = codesig_off else {
        return bytes.to_vec();
    };
    if dataoff < cmds_end || dataoff > bytes.len() {
        return bytes.to_vec();
    }
    let mut out = bytes[..dataoff].to_vec();
    // Zero LC_CODE_SIGNATURE dataoff + datasize.
    out[cs_off + 8..cs_off + 16].fill(0);
    // Zero __LINKEDIT vmsize (offset 32..40) and filesize (offset 48..56).
    if let Some(le_off) = linkedit_off {
        out[le_off + 32..le_off + 40].fill(0);
        out[le_off + 48..le_off + 56].fill(0);
    }
    out
}

/// Open a directory root without following a symlink on the final component.
fn open_dir_pinned(path: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated string.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "bundle root is not a real directory (or is a symlink): {}",
                    path.display()
                ),
            ));
        }
        return Err(err);
    }
    // SAFETY: `fd` is a valid, newly opened owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open a direct child directory of `parent` without following symlinks.
fn openat_dir(parent: &OwnedFd, name: &CStr, label: &str) -> io::Result<OwnedFd> {
    // SAFETY: `parent` is a valid directory fd and `name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink or non-directory in driver bundle: {label}"),
            ));
        }
        return Err(err);
    }
    // SAFETY: `fd` is a valid, newly opened owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open a direct child regular file of `parent` without following symlinks or blocking on FIFOs,
/// verifying `S_ISREG` and `max_bytes` via `fstat` on the opened descriptor.
fn openat_regular_file(
    parent: &OwnedFd,
    name: &CStr,
    label: &str,
    max_bytes: u64,
) -> io::Result<File> {
    // SAFETY: `parent` is a valid directory fd and `name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink in driver bundle: {label}"),
            ));
        }
        return Err(err);
    }
    // SAFETY: `fd` is a valid, newly opened owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-regular file in driver bundle: {label}"),
        ));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bundle file {label} exceeds {max_bytes} bytes"),
        ));
    }
    Ok(file)
}

fn read_regular_file_at(
    parent: &OwnedFd,
    name: &CStr,
    label: &str,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    let mut file = openat_regular_file(parent, name, label, max_bytes)?;
    let mut buf = Vec::new();
    (&mut file).take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bundle file {label} exceeded {max_bytes} bytes during read"),
        ));
    }
    Ok(buf)
}

/// Snapshot of a bundle's normalized digest and `Info.plist` fields read ONCE through
/// pinned `openat` (`O_NOFOLLOW | O_NONBLOCK`) + `fstat` bounded readers.
#[derive(Debug, Clone)]
pub struct BundleSnapshot {
    pub sha256: String,
    pub version: Option<String>,
    pub producer_uid: Option<u64>,
}

struct PlutilBoundedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run `/usr/bin/plutil` on already-read bounded `Info.plist` bytes over stdin, enforcing
/// a strict per-stream output cap (`PLUTIL_OUTPUT_CAP`) and a shared execution `deadline`.
/// Kills the child immediately if either limit is exceeded or `try_wait` fails.
fn run_plutil_bounded(
    args: &[&str],
    stdin_bytes: &[u8],
    deadline: Instant,
) -> io::Result<PlutilBoundedOutput> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("plutil timed out after {}s", PLUTIL_TIMEOUT.as_secs()),
        ));
    }

    let mut child = Command::new("/usr/bin/plutil")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("failed to capture plutil stdin"));
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("failed to capture plutil stdout"));
    };
    let Some(mut stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("failed to capture plutil stderr"));
    };

    let input = stdin_bytes.to_vec();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });

    let cap_exceeded = Arc::new(AtomicBool::new(false));
    let cap_out = Arc::clone(&cap_exceeded);
    let stdout_reader = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        (&mut stdout)
            .take((PLUTIL_OUTPUT_CAP + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > PLUTIL_OUTPUT_CAP {
            cap_out.store(true, Ordering::Release);
        }
        drop(stdout);
        Ok(buf)
    });

    let cap_err = Arc::clone(&cap_exceeded);
    let stderr_reader = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        (&mut stderr)
            .take((PLUTIL_OUTPUT_CAP + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > PLUTIL_OUTPUT_CAP {
            cap_err.store(true, Ordering::Release);
        }
        drop(stderr);
        Ok(buf)
    });

    let mut timed_out = false;
    let mut wait_err: Option<io::Error> = None;
    let mut status = None;
    loop {
        if cap_exceeded.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                wait_err = Some(e);
                break;
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let _ = writer.join();
    let stdout_res = stdout_reader.join();
    let stderr_res = stderr_reader.join();

    if let Some(e) = wait_err {
        return Err(e);
    }

    let stdout_buf =
        stdout_res.map_err(|_| io::Error::other("plutil stdout reader thread panicked"))??;
    let stderr_buf =
        stderr_res.map_err(|_| io::Error::other("plutil stderr reader thread panicked"))??;

    if cap_exceeded.load(Ordering::Acquire)
        || stdout_buf.len() > PLUTIL_OUTPUT_CAP
        || stderr_buf.len() > PLUTIL_OUTPUT_CAP
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("plutil output exceeded {PLUTIL_OUTPUT_CAP}-byte cap"),
        ));
    }
    if timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("plutil timed out after {}s", PLUTIL_TIMEOUT.as_secs()),
        ));
    }
    let status = status.ok_or_else(|| io::Error::other("plutil exited without status"))?;
    Ok(PlutilBoundedOutput {
        status,
        stdout: stdout_buf,
        stderr: stderr_buf,
    })
}

fn extract_plist_body(xml: &str) -> io::Result<&str> {
    let start_tag = xml.find("<plist").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "plutil output missing <plist> tag",
        )
    })?;
    let after_open = xml[start_tag..].find('>').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "plutil output has unclosed <plist> tag",
        )
    })?;
    let body_start = start_tag + after_open + 1;
    let body_end = xml[body_start..].rfind("</plist>").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "plutil output missing </plist> tag",
        )
    })?;
    Ok(xml[body_start..body_start + body_end].trim())
}

fn unescape_xml_entities(input: &str) -> io::Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let semi = after_amp.find(';').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "unterminated XML entity in plist string",
            )
        })?;
        let entity = &after_amp[..semi];
        match entity {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "apos" => out.push('\''),
            "quot" => out.push('"'),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                let code = u32::from_str_radix(&entity[2..], 16).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid hex XML entity &{entity};"),
                    )
                })?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid Unicode scalar &{entity};"),
                    )
                })?;
                out.push(ch);
            }
            _ if entity.starts_with('#') => {
                let code = entity[1..].parse::<u32>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid decimal XML entity &{entity};"),
                    )
                })?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid Unicode scalar &{entity};"),
                    )
                })?;
                out.push(ch);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown XML entity &{entity};"),
                ));
            }
        }
        rest = &after_amp[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_extracted_plist_string(xml_bytes: &[u8]) -> io::Result<Option<String>> {
    let xml = std::str::from_utf8(xml_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF-8 plutil XML output: {e}"),
        )
    })?;
    let body = extract_plist_body(xml)?;
    if body == "<string/>" || body == "<string />" {
        return Ok(Some(String::new()));
    }
    let Some(inner) = body
        .strip_prefix("<string>")
        .and_then(|s| s.strip_suffix("</string>"))
    else {
        return Ok(None);
    };
    if inner.contains('<') {
        return Ok(None);
    }
    unescape_xml_entities(inner).map(Some)
}

fn parse_extracted_plist_integer(xml_bytes: &[u8]) -> io::Result<Option<u64>> {
    let xml = std::str::from_utf8(xml_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF-8 plutil XML output: {e}"),
        )
    })?;
    let body = extract_plist_body(xml)?;
    let Some(inner) = body
        .strip_prefix("<integer>")
        .and_then(|s| s.strip_suffix("</integer>"))
    else {
        return Ok(None);
    };
    if inner.contains('<') {
        return Ok(None);
    }
    let Ok(val) = inner.trim().parse::<u64>() else {
        return Ok(None);
    };
    if val <= u64::from(u32::MAX) {
        Ok(Some(val))
    } else {
        Ok(None)
    }
}

fn plutil_key_type(plist_bytes: &[u8], key: &str, deadline: Instant) -> io::Result<Option<String>> {
    let out = run_plutil_bounded(&["-type", key, "--", "-"], plist_bytes, deadline)?;
    if out.status.success() {
        let ty = std::str::from_utf8(&out.stdout)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("non-UTF-8 plutil -type output for {key}: {e}"),
                )
            })?
            .trim()
            .to_owned();
        return Ok(Some(ty));
    }
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if combined.contains("No value at that key path") {
        return Ok(None);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "plutil -type {key} failed ({}): {}",
            out.status,
            combined.trim()
        ),
    ))
}

fn extract_plist_key_xml(
    plist_bytes: &[u8],
    key: &str,
    expected_type: &str,
    deadline: Instant,
) -> io::Result<Option<Vec<u8>>> {
    let Some(actual_type) = plutil_key_type(plist_bytes, key, deadline)? else {
        return Ok(None);
    };
    if actual_type != expected_type {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Info.plist key {key} has type '{actual_type}', expected '{expected_type}'"),
        ));
    }
    let out = run_plutil_bounded(
        &["-extract", key, "xml1", "-o", "-", "--", "-"],
        plist_bytes,
        deadline,
    )?;
    if out.status.success() {
        return Ok(Some(out.stdout));
    }
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if combined.contains("No value at that key path") {
        return Ok(None);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "plutil -extract {key} failed ({}): {}",
            out.status,
            combined.trim()
        ),
    ))
}

/// Parse top-level `CFBundleShortVersionString` and `OmniMicProducerUID` from already-read
/// bounded `Info.plist` bytes by validating with `plutil -lint -s -- -`, verifying each key's
/// scalar type via `plutil -type <KEY> -- -` BEFORE serializing, and extracting each scalar key
/// independently via `plutil -extract <KEY> xml1 -o - -- -` under strict output-size caps and a
/// single shared execution deadline. Supports both XML and binary plists, allows unrelated
/// `<date>` / `<data>` keys, and rejects non-scalar collections without ever serializing them.
fn parse_info_plist_fields(plist_bytes: &[u8]) -> io::Result<(Option<String>, Option<u64>)> {
    let deadline = Instant::now() + PLUTIL_TIMEOUT;
    let lint = run_plutil_bounded(&["-lint", "-s", "--", "-"], plist_bytes, deadline)?;
    if !lint.status.success() {
        let combined = format!(
            "{} {}",
            String::from_utf8_lossy(&lint.stdout),
            String::from_utf8_lossy(&lint.stderr)
        );
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid Info.plist: {}", combined.trim()),
        ));
    }

    let version = match extract_plist_key_xml(
        plist_bytes,
        "CFBundleShortVersionString",
        "string",
        deadline,
    )? {
        Some(xml) => parse_extracted_plist_string(&xml)?,
        None => None,
    };
    let producer_uid =
        match extract_plist_key_xml(plist_bytes, "OmniMicProducerUID", "integer", deadline)? {
            Some(xml) => parse_extracted_plist_integer(&xml)?,
            None => None,
        };
    Ok((version, producer_uid))
}

fn read_bounded_bundle_files(bundle: &Path) -> io::Result<(String, Vec<u8>)> {
    let root_fd = open_dir_pinned(bundle)?;
    let contents_fd = openat_dir(&root_fd, c"Contents", "Contents")?;
    let macos_fd = openat_dir(&contents_fd, c"MacOS", "Contents/MacOS")?;
    let raw_bin = read_regular_file_at(
        &macos_fd,
        c"OmniMic",
        "Contents/MacOS/OmniMic",
        MAX_BUNDLE_FILE_BYTES,
    )?;
    let plist_bytes = read_regular_file_at(
        &contents_fd,
        c"Info.plist",
        "Contents/Info.plist",
        MAX_INFO_PLIST_BYTES,
    )?;

    let bin = normalize_macho_for_hash(&raw_bin);
    let mut combined = Vec::with_capacity(bin.len() + plist_bytes.len() + 16);
    combined.extend_from_slice(&(bin.len() as u64).to_le_bytes());
    combined.extend_from_slice(&bin);
    combined.extend_from_slice(&(plist_bytes.len() as u64).to_le_bytes());
    combined.extend_from_slice(&plist_bytes);
    let sha256 = sha256_hex(&combined);
    Ok((sha256, plist_bytes))
}

/// Read `Contents/MacOS/OmniMic` and `Contents/Info.plist` ONCE through pinned `openat`
/// (`O_NOFOLLOW | O_NONBLOCK`) + `fstat` bounded readers, deriving both the normalized
/// SHA-256 fingerprint and parsed `Info.plist` fields from the same snapshot.
pub fn read_bounded_bundle_snapshot(bundle: &Path) -> io::Result<BundleSnapshot> {
    let (sha256, plist_bytes) = read_bounded_bundle_files(bundle)?;
    let (version, producer_uid) = parse_info_plist_fields(&plist_bytes)?;

    Ok(BundleSnapshot {
        sha256,
        version,
        producer_uid,
    })
}

/// Deterministic, signature-independent SHA-256 fingerprint of an `OmniMic.driver` bundle
/// (normalized Mach-O binary + Info.plist). Re-signing with `--timestamp` yields the same hash.
/// Uses pinned `openat` + `fstat` readers to avoid path-reopen TOCTOU and FIFO blocking.
pub fn bundle_sha256(bundle: &Path) -> io::Result<String> {
    read_bounded_bundle_snapshot(bundle).map(|s| s.sha256)
}

fn find_workspace(running: &Path) -> io::Result<PathBuf> {
    if let Some(root) = workspace_root(running)
        && root
            .join("crates/omnimic-driver/Info.plist.template")
            .exists()
    {
        return Ok(root);
    }
    if let Ok(cwd) = std::env::current_dir() {
        for dir in cwd.ancestors() {
            if dir
                .join("crates/omnimic-driver/Info.plist.template")
                .exists()
            {
                return Ok(dir.to_path_buf());
            }
            let nested = dir.join("tools/omnimic-rs");
            if nested
                .join("crates/omnimic-driver/Info.plist.template")
                .exists()
            {
                return Ok(nested);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cannot locate omnimic-rs workspace containing crates/omnimic-driver/Info.plist.template",
    ))
}

/// Build and sign `OmniMic.driver` into `out_dir/OmniMic.driver`.
pub fn build(
    ops: &Ops<'_>,
    running: &Path,
    out_dir: Option<&Path>,
    producer_uid: Option<u32>,
    allow_adhoc: bool,
) -> io::Result<PathBuf> {
    let root = find_workspace(running)?;
    let uid = producer_uid.unwrap_or(ops.layout.uid);
    let manifest = root.join("Cargo.toml");
    let target_dir = root.join("target");
    ops.say(format!(
        "building omnimic-driver ({DRIVER_TARGET}, producer_uid={uid}) in {}",
        root.display()
    ));
    let args = [
        "build",
        "--release",
        "--locked",
        "--target",
        DRIVER_TARGET,
        "--package",
        "omnimic-driver",
        "--manifest-path",
        utf8(&manifest)?,
        "--target-dir",
        utf8(&target_dir)?,
    ];
    ops.check(&Call {
        timeout: Duration::from_secs(900),
        ..Call::new("cargo", args)
    })?;

    let dylib = target_dir
        .join(DRIVER_TARGET)
        .join("release/libomnimic_driver.dylib");
    let template_path = root.join("crates/omnimic-driver/Info.plist.template");
    let default_out = target_dir.join(DRIVER_TARGET).join("release");
    let out = out_dir.unwrap_or(&default_out);
    assemble_and_sign(ops, &dylib, &template_path, out, uid, allow_adhoc)
}

/// Assemble `OmniMic.driver` from a compiled dylib + `Info.plist.template`, strip xattrs,
/// sign with Developer ID `L766335HP7` (or ad-hoc if allowed), and verify.
pub fn assemble_and_sign(
    ops: &Ops<'_>,
    dylib: &Path,
    template_path: &Path,
    out_dir: &Path,
    producer_uid: u32,
    allow_adhoc: bool,
) -> io::Result<PathBuf> {
    let template = fs::read_to_string(template_path)?;
    let plist_xml = render_info_plist(&template, DRIVER_VERSION, producer_uid)?;

    let bundle = out_dir.join("OmniMic.driver");
    let contents = bundle.join("Contents");
    let macos = contents.join("MacOS");
    if bundle.exists() {
        fs::remove_dir_all(&bundle)?;
    }
    fs::create_dir_all(&macos)?;
    fs::set_permissions(&bundle, Permissions::from_mode(0o755))?;
    fs::set_permissions(&contents, Permissions::from_mode(0o755))?;
    fs::set_permissions(&macos, Permissions::from_mode(0o755))?;

    let plist_path = contents.join("Info.plist");
    fs::write(&plist_path, plist_xml)?;
    fs::set_permissions(&plist_path, Permissions::from_mode(0o644))?;

    let exec_path = macos.join("OmniMic");
    fs::copy(dylib, &exec_path)?;
    fs::set_permissions(&exec_path, Permissions::from_mode(0o755))?;

    ops.check(&Call::new("/usr/bin/xattr", ["-cr", utf8(&bundle)?]))?;

    let identity = ops.identity_for(allow_adhoc, Some(DRIVER_TEAM_ID))?;
    let bundle_str = utf8(&bundle)?;
    let sign_args: Vec<&str> = match &identity {
        Some(Identity { hash, name }) => {
            ops.say(format!("signing OmniMic.driver as {name}"));
            vec![
                "--force",
                "--timestamp",
                "--options",
                "runtime",
                "-i",
                DRIVER_BUNDLE_ID,
                "-s",
                hash,
                bundle_str,
            ]
        }
        None => {
            ops.say("WARNING: --allow-adhoc: signing OmniMic.driver ad hoc without Developer ID.");
            vec![
                "--force",
                "--timestamp=none",
                "-i",
                DRIVER_BUNDLE_ID,
                "-s",
                "-",
                bundle_str,
            ]
        }
    };
    let reply = ops.runner.run(&Call {
        timeout: Duration::from_secs(60),
        ..Call::new("/usr/bin/codesign", sign_args)
    })?;
    if !reply.ok() {
        return Err(io::Error::other(format!(
            "codesign failed for OmniMic.driver: {}",
            reply.explain()
        )));
    }

    ops.check(&Call::new(
        "/usr/bin/codesign",
        ["--verify", "--deep", "--strict", bundle_str],
    ))?;
    ops.check(&Call::new("/usr/bin/plutil", ["-lint", utf8(&plist_path)?]))?;

    Ok(bundle)
}

#[derive(Debug, Clone)]
pub struct HalProbeResult {
    pub live: bool,
    pub input_channels: u32,
    pub output_channels: u32,
    pub sample_rate: f64,
    pub driver_clients: u32,
    pub attached: bool,
    pub session_id: u64,
    pub poisoned: bool,
}
impl HalProbeResult {
    pub fn healthy(&self) -> bool {
        self.live
            && !self.poisoned
            && self.input_channels == 1
            && self.output_channels == 0
            && (self.sample_rate - f64::from(RATE)).abs() < 0.5
    }
}

/// Probe the live CoreAudio HAL for `OmniMic_UID`.
/// Distinguishes confirmed absence (`Ok(HalProbeResult { live: false, .. })`) from HAL
/// enumeration errors (`Err(...)`).
pub fn probe_live_hal() -> Result<HalProbeResult, String> {
    let hal = HalBackend::new().map_err(|e| e.to_string())?;
    probe_hal_with(&hal)
}

fn probe_hal_with<B: AudioBackend + RingDriverBridge>(
    backend: &B,
) -> Result<HalProbeResult, String> {
    let devices = backend.list_devices().map_err(|e| e.to_string())?;
    let Some(dev) = devices.into_iter().find(|d| d.uid == OMNIMIC_UID) else {
        return Ok(HalProbeResult {
            live: false,
            input_channels: 0,
            output_channels: 0,
            sample_rate: 0.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        });
    };
    backend
        .check_format(dev.id, Direction::Input)
        .map_err(|e| e.to_string())?;
    let status = backend.driver_status(dev.id).map_err(|e| e.to_string())?;
    Ok(HalProbeResult {
        live: true,
        input_channels: dev.input_channels,
        output_channels: dev.output_channels,
        sample_rate: dev.sample_rate,
        driver_clients: status.client_count,
        attached: status.attached,
        session_id: status.session_id,
        poisoned: status.poisoned,
    })
}

/// Serializable status of an `OmniMic.driver` installation and live HAL state.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DriverStatus {
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub bundle_path: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub signing: Option<String>,
    /// True ONLY when `codesign --verify --deep --strict` succeeded on the installed bundle.
    #[serde(default)]
    pub signing_verified: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub producer_uid: Option<u64>,
    #[serde(default)]
    pub hal_live: bool,
    #[serde(default)]
    pub hal_healthy: bool,
    #[serde(default)]
    pub input_channels: u32,
    #[serde(default)]
    pub output_channels: u32,
    #[serde(default)]
    pub sample_rate: f64,
    #[serde(default)]
    pub driver_clients: u32,
    #[serde(default)]
    pub attached: bool,
    #[serde(default)]
    pub session_id: u64,
    #[serde(default)]
    pub poisoned: bool,
    #[serde(default)]
    pub hal_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_error: Option<String>,
}

/// Inspect the installed bundle's signing policy (`developer_id`, `adhoc`, or `invalid`) and
/// whether `codesign --verify --deep --strict` succeeded.
/// Runs `codesign --verify --deep --strict` before inspecting identity metadata (`codesign -dvv`)
/// so a tampered or invalidly signed bundle never qualifies for idempotent skip.
fn inspect_bundle_signing(ops: &Ops<'_>, bundle_path: &Path) -> (Option<&'static str>, bool) {
    let Ok(path_str) = utf8(bundle_path) else {
        return (None, false);
    };
    let Ok(verify) = ops.runner.run(&Call::new(
        "/usr/bin/codesign",
        ["--verify", "--deep", "--strict", path_str],
    )) else {
        return (Some("invalid"), false);
    };
    if !verify.ok() {
        return (Some("invalid"), false);
    }
    let Ok(reply) = ops
        .runner
        .run(&Call::new("/usr/bin/codesign", ["-dvv", path_str]))
    else {
        return (Some("invalid"), true);
    };
    if !reply.ok() {
        return (Some("invalid"), true);
    }
    let combined = format!("{}\n{}", reply.stdout, reply.stderr);
    if verify_signing_policy(&combined, false).is_ok() {
        (Some("developer_id"), true)
    } else if verify_signing_policy(&combined, true).is_ok() {
        (Some("adhoc"), true)
    } else {
        (Some("invalid"), true)
    }
}

/// Read installed bundle metadata and live HAL status on this machine.
pub fn local_status(
    ops: &Ops<'_>,
    bundle_path: &Path,
    hal: Result<HalProbeResult, String>,
) -> Value {
    let installed = bundle_path.exists();
    let (sha256, version, producer_uid, bundle_error) = if installed {
        match read_bounded_bundle_files(bundle_path) {
            Ok((sha, plist_bytes)) => match parse_info_plist_fields(&plist_bytes) {
                Ok((ver, uid)) => (Some(sha), ver, uid, None),
                Err(e) => (Some(sha), None, None, Some(e.to_string())),
            },
            Err(e) => (None, None, None, Some(e.to_string())),
        }
    } else {
        (None, None, None, None)
    };
    let (signing, signing_verified) = if installed {
        inspect_bundle_signing(ops, bundle_path)
    } else {
        (None, false)
    };
    let (
        hal_live,
        hal_healthy,
        input_channels,
        output_channels,
        sample_rate,
        driver_clients,
        attached,
        session_id,
        poisoned,
        hal_error,
    ) = match hal {
        Ok(h) => (
            h.live,
            h.healthy(),
            h.input_channels,
            h.output_channels,
            h.sample_rate,
            h.driver_clients,
            h.attached,
            h.session_id,
            h.poisoned,
            None,
        ),
        Err(e) => (false, false, 0, 0, 0.0, 0, false, 0, false, Some(e)),
    };
    let status = DriverStatus {
        installed,
        bundle_path: bundle_path.display().to_string(),
        sha256,
        signing: signing.map(str::to_owned),
        signing_verified,
        version,
        producer_uid,
        hal_live,
        hal_healthy,
        input_channels,
        output_channels,
        sample_rate,
        driver_clients,
        attached,
        session_id,
        poisoned,
        hal_error,
        bundle_error,
    };
    serde_json::to_value(status).unwrap_or_else(|_| json!({}))
}

fn resolve_remote_aliases(config: &Config, target: &str) -> io::Result<Vec<String>> {
    if target == "all" {
        let mut aliases: Vec<String> = config
            .slots
            .values()
            .filter_map(|s| s.ssh.clone())
            .collect();
        aliases.sort();
        aliases.dedup();
        if aliases.is_empty() {
            return Err(io::Error::other(
                "no remote slots configured in config.json",
            ));
        }
        return Ok(aliases);
    }
    if let Some(slot) = config
        .slots
        .values()
        .find(|s| s.name == target || s.ssh.as_deref() == Some(target))
    {
        if let Some(ssh) = &slot.ssh {
            return Ok(vec![ssh.clone()]);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("slot {target:?} is local, not a remote SSH host"),
        ));
    }
    Ok(vec![target.to_owned()])
}

/// `omnimic driver status [--json] [--remote <alias|all>]`
pub fn status(ops: &Ops<'_>, config: Option<&Config>, remote: Option<&str>) -> io::Result<Value> {
    let Some(remote) = remote else {
        return Ok(local_status(
            ops,
            Path::new(INSTALLED_BUNDLE),
            probe_live_hal(),
        ));
    };
    let config = config.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "config.json is required for --remote",
        )
    })?;
    let aliases = resolve_remote_aliases(config, remote)?;
    let bin = remote_path(&config.remote_bin);
    let mut map = serde_json::Map::new();
    for alias in aliases {
        let call = Call::ssh(
            &alias,
            format!("exec {bin} driver status --json"),
            Duration::from_secs(20),
        );
        let entry = match ops.runner.run(&call) {
            Ok(r) if r.ok() => serde_json::from_str::<Value>(r.stdout.trim()).unwrap_or_else(
                |e| json!({"ok": false, "error": format!("invalid json from {alias}: {e}")}),
            ),
            Ok(r) => json!({"ok": false, "error": r.explain()}),
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        };
        map.insert(alias, entry);
    }
    Ok(Value::Object(map))
}

pub fn format_status(value: &Value, is_remote: bool) -> String {
    if is_remote {
        let mut lines = Vec::new();
        for (alias, entry) in value.as_object().into_iter().flatten() {
            lines.push(format!("{alias}: {}", format_one_status(entry)));
        }
        return lines.join("\n");
    }
    format_one_status(value)
}

fn format_one_status(v: &Value) -> String {
    if let Some(err) = v["error"].as_str() {
        return format!("error: {err}");
    }
    let mut line = format!(
        "installed={} hal_live={} version={} producer_uid={} clients={} attached={} poisoned={} sha256={}",
        v["installed"],
        v["hal_live"],
        v["version"].as_str().unwrap_or("-"),
        v["producer_uid"]
            .as_u64()
            .map_or_else(|| "-".into(), |u| u.to_string()),
        v["driver_clients"],
        v["attached"],
        v["poisoned"],
        v["sha256"]
            .as_str()
            .map(|s| &s[..s.len().min(12)])
            .unwrap_or("-"),
    );
    if let Some(err) = v["bundle_error"].as_str() {
        line.push_str(&format!(" bundle_error={err:?}"));
    }
    line
}

/// Whether `installed_status` already matches `candidate_sha256` and `expected_uid` with a
/// healthy live HAL device, verified strict code signature (`signing_verified == true`), AND
/// satisfies the requested signing policy (`allow_adhoc == false` requires Developer ID).
pub fn is_idempotent_match(
    installed_status: &Value,
    candidate_sha256: &str,
    expected_uid: u32,
    allow_adhoc: bool,
) -> bool {
    let Ok(installed) = serde_json::from_value::<DriverStatus>(installed_status.clone()) else {
        return false;
    };
    let signing_ok = match installed.signing.as_deref() {
        Some("developer_id") => true,
        Some("adhoc") => allow_adhoc,
        _ => false,
    };
    installed.installed
        && installed.hal_healthy
        && !installed.poisoned
        && installed.signing_verified
        && installed.bundle_error.is_none()
        && installed.sha256.as_deref() == Some(candidate_sha256)
        && installed.producer_uid == Some(u64::from(expected_uid))
        && signing_ok
}

pub struct InstallOpts {
    pub bundle: Option<PathBuf>,
    pub remote: Option<String>,
    pub force: bool,
    pub allow_adhoc: bool,
    pub is_tty: bool,
}

fn run_interactive(program: &str, args: &[String]) -> io::Result<()> {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{program} exited with status {:?}",
            status.code()
        )))
    }
}

/// Probe `sudo -n true` locally; run via `sudo -n` if permitted, interactive `sudo` if TTY,
/// or fail immediately with the exact runnable command if headless.
pub fn run_local_sudo(ops: &Ops<'_>, sudo_args: &[String], is_tty: bool) -> io::Result<()> {
    let exact = format!(
        "sudo {}",
        sudo_args
            .iter()
            .map(|a| quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let probe = ops
        .runner
        .run(&Call::new("/usr/bin/sudo", ["-n", "true"]))?;
    if probe.ok() {
        let mut args = vec!["-n".to_owned()];
        args.extend(sudo_args.iter().cloned());
        ops.check(&Call {
            timeout: Duration::from_secs(60),
            ..Call::new("/usr/bin/sudo", args)
        })?;
        return Ok(());
    }
    if is_tty {
        return run_interactive("/usr/bin/sudo", sudo_args);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("sudo requires a password in non-interactive mode. Run interactively:\n  {exact}"),
    ))
}

/// Whether `alias` permits `sudo` without a password: exit 0 AND the token on stdout.
fn remote_sudo_ready(ops: &Ops<'_>, alias: &str) -> io::Result<bool> {
    let probe = ops.runner.run(&Call::ssh(
        alias,
        REMOTE_SUDO_PROBE.into(),
        Duration::from_secs(15),
    ))?;
    Ok(probe.ok() && probe.stdout.trim() == REMOTE_SUDO_TOKEN)
}

/// Run `driver status --json` on `alias` with `bin`, which must already be a shell word.
/// Any failure to obtain JSON is an error.
fn remote_driver_status(ops: &Ops<'_>, alias: &str, bin: &str) -> io::Result<Value> {
    let reply = ops.check(&Call::ssh(
        alias,
        format!("{bin} driver status --json"),
        Duration::from_secs(20),
    ))?;
    serde_json::from_str(reply.stdout.trim()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid driver status JSON {:?}: {e}", reply.stdout.trim()),
        )
    })
}

/// Confirm independently of `apply-root`'s exit status that the candidate is live on `alias`.
fn verify_remote_installed(
    ops: &Ops<'_>,
    alias: &str,
    bin: &str,
    candidate_sha: &str,
    remote_uid: u32,
    allow_adhoc: bool,
) -> io::Result<()> {
    let status = remote_driver_status(ops, alias, bin).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("post-install verification failed: cannot read driver status: {e}"),
        )
    })?;
    if is_idempotent_match(&status, candidate_sha, remote_uid, allow_adhoc) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "post-install verification failed: expected a healthy driver with sha256={candidate_sha} \
         producer_uid={remote_uid} allow_adhoc={allow_adhoc}, but remote status is {status}"
    )))
}

/// Confirm independently of `uninstall-root`'s exit status that the driver is gone from `alias`.
/// Reads the raw JSON because `DriverStatus` defaults missing fields to "absent", and rejects
/// `hal_error` because `hal_live` is also false when the HAL could not be probed.
fn verify_remote_uninstalled(ops: &Ops<'_>, alias: &str, bin: &str) -> io::Result<()> {
    let status = remote_driver_status(ops, alias, bin).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("post-uninstall verification failed: cannot read driver status: {e}"),
        )
    })?;
    if status["installed"].as_bool() == Some(false)
        && status["hal_live"].as_bool() == Some(false)
        && status["hal_error"].is_null()
    {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "post-uninstall verification failed: expected installed=false and hal_live=false, \
         but remote status is {status}"
    )))
}

/// Probe `sudo -n true` on `alias`; run via `ssh -oBatchMode=yes` if permitted, interactive
/// `ssh -t` if TTY, or fail immediately with the exact runnable command if headless.
pub fn run_remote_sudo(
    ops: &Ops<'_>,
    alias: &str,
    remote_cmd: &str,
    is_tty: bool,
) -> io::Result<()> {
    run_remote_sudo_with_retry(ops, alias, remote_cmd, is_tty, None)
}

fn run_remote_sudo_with_retry(
    ops: &Ops<'_>,
    alias: &str,
    remote_cmd: &str,
    is_tty: bool,
    retry_override: Option<&str>,
) -> io::Result<()> {
    let exact = retry_override.map(str::to_owned).unwrap_or_else(|| {
        format!(
            "ssh -t {} {}",
            quote(alias),
            quote(&format!("sudo {remote_cmd}"))
        )
    });
    if remote_sudo_ready(ops, alias)? {
        ops.check(&Call::ssh(
            alias,
            format!("sudo -n {remote_cmd}"),
            Duration::from_secs(60),
        ))?;
        return Ok(());
    }
    if is_tty {
        let args = vec![
            "-t".to_owned(),
            alias.to_owned(),
            format!("sudo {remote_cmd}"),
        ];
        return run_interactive("/usr/bin/ssh", &args);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "remote sudo on {alias} requires a password in non-interactive mode. Run interactively:\n  {exact}"
        ),
    ))
}

/// `omnimic driver install [--bundle <path>] [--remote <alias|all>] [--force] [--allow-adhoc]`
pub fn install(
    ops: &Ops<'_>,
    config: Option<&Config>,
    running: &Path,
    opts: InstallOpts,
) -> io::Result<()> {
    if let Some(remote) = opts.remote.as_deref() {
        let config = config.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "config.json is required for --remote",
            )
        })?;
        return install_remote(ops, config, running, remote, &opts);
    }
    install_local(
        ops,
        running,
        &opts,
        Path::new(INSTALLED_BUNDLE),
        probe_live_hal(),
    )
}

fn validate_snapshot_producer_uid(
    bundle: &Path,
    producer_uid: Option<u64>,
    expected_uid: u32,
) -> io::Result<()> {
    if producer_uid != Some(u64::from(expected_uid)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "bundle {} has OmniMicProducerUID={producer_uid:?}, but target requires {expected_uid}; \
                 rebuild with `omnimic driver build --producer-uid {expected_uid}` or omit --bundle",
                bundle.display()
            ),
        ));
    }
    Ok(())
}

fn format_install_retry_cmd(running: &Path, remote: Option<&str>, opts: &InstallOpts) -> String {
    let mut parts = vec![
        quote(&running.display().to_string()),
        "driver".to_owned(),
        "install".to_owned(),
    ];
    if let Some(alias) = remote {
        parts.push("--remote".to_owned());
        parts.push(quote(alias));
    }
    if let Some(bundle) = &opts.bundle {
        parts.push("--bundle".to_owned());
        parts.push(quote(&bundle.display().to_string()));
    }
    if opts.force {
        parts.push("--force".to_owned());
    }
    if opts.allow_adhoc {
        parts.push("--allow-adhoc".to_owned());
    }
    parts.join(" ")
}

fn format_uninstall_retry_cmd(running: &Path, remote: Option<&str>) -> String {
    let mut parts = vec![
        quote(&running.display().to_string()),
        "driver".to_owned(),
        "uninstall".to_owned(),
    ];
    if let Some(alias) = remote {
        parts.push("--remote".to_owned());
        parts.push(quote(alias));
    }
    parts.join(" ")
}

/// Build the privileged `sh -c` command passed to `sudo` on a remote host: creates a root-owned
/// `0700` temp dir (`/usr/bin/mktemp -d /tmp/omnimic-root.XXXXXX`, cleaned via `trap ... EXIT`),
/// copies the staged binary into it via `/usr/bin/perl` using `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`,
/// `stat($fh)` asserting regular file and exact `expected_size`, reading at most `expected_size + 1`
/// bytes, verifies `/usr/bin/shasum -a 256 -c` against `expected_sha256` on that root-owned copy,
/// restores `umask 022`, and runs the verified binary with `subcommand_args`.
fn build_verified_root_exec_cmd(
    staged_bin: &str,
    expected_sha256: &str,
    expected_size: u64,
    subcommand_args: &[&str],
) -> String {
    const SCRIPT: &str = "set -eu; umask 077; \
        r=$(/usr/bin/mktemp -d /tmp/omnimic-root.XXXXXX); \
        trap '/bin/rm -rf \"$r\"' EXIT; \
        /bin/chmod 0700 \"$r\"; \
        /usr/bin/perl -e 'use strict; use warnings; use Fcntl qw(O_RDONLY O_NOFOLLOW O_NONBLOCK O_WRONLY O_CREAT O_EXCL); \
            my ($src, $dst, $want) = @ARGV; \
            die \"invalid size\\n\" unless defined $want && $want =~ /\\A[0-9]+\\z/; \
            sysopen(my $in, $src, O_RDONLY | O_NOFOLLOW | O_NONBLOCK) or die \"open src: $!\\n\"; \
            my @st = stat($in) or die \"stat src: $!\\n\"; \
            die \"not a regular file\\n\" unless -f $in; \
            die \"size mismatch: got $st[7], want $want\\n\" unless $st[7] == $want; \
            sysopen(my $out, $dst, O_WRONLY | O_CREAT | O_EXCL, 0700) or die \"open dst: $!\\n\"; \
            binmode($in); binmode($out); \
            my ($total, $buf) = (0, \"\"); \
            while ($total <= $want) { \
                my $rem = ($want + 1) - $total; \
                my $chunk = $rem > 65536 ? 65536 : $rem; \
                my $n = sysread($in, $buf, $chunk); \
                die \"read src: $!\\n\" unless defined $n; \
                last if $n == 0; \
                $total += $n; \
                die \"file grew past $want bytes\\n\" if $total > $want; \
                my $off = 0; \
                while ($off < $n) { \
                    my $w = syswrite($out, $buf, $n - $off, $off); \
                    die \"write dst: $!\\n\" unless defined $w; \
                    $off += $w; \
                } \
            } \
            die \"short read: got $total, want $want\\n\" unless $total == $want; \
            close($out) or die \"close dst: $!\\n\";' -- \"$1\" \"$r/omnimic\" \"$3\"; \
        /bin/chmod 0700 \"$r/omnimic\"; \
        printf '%s  %s\\n' \"$2\" \"$r/omnimic\" | /usr/bin/shasum -a 256 -c - >/dev/null; \
        shift 3; \
        umask 022; \
        \"$r/omnimic\" \"$@\"";
    let size_str = expected_size.to_string();
    let mut parts = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        quote(SCRIPT),
        "_".to_owned(),
        quote(staged_bin),
        quote(expected_sha256),
        quote(&size_str),
    ];
    for arg in subcommand_args {
        parts.push(quote(arg));
    }
    parts.join(" ")
}

struct RemoteStage {
    dir: String,
    bin: String,
    bundle: Option<String>,
}

/// Upload a verified temporary `omnimic` installer (and optional driver bundle) into an exclusive
/// `0700` staging directory on `alias`, verifying SHA-256 and `--version` with cleanup on failure.
fn upload_verified_temp_installer(
    ops: &Ops<'_>,
    alias: &str,
    installer_bytes: &[u8],
    installer_sha: &str,
    installer_version: &str,
    bundle: Option<&Path>,
) -> io::Result<RemoteStage> {
    let tar_dir = tempfile::tempdir()?;
    let stage_root = tar_dir.path().join("payload");
    fs::create_dir_all(&stage_root)?;
    let staged_bin = stage_root.join("omnimic");
    fs::write(&staged_bin, installer_bytes)?;
    fs::set_permissions(&staged_bin, Permissions::from_mode(0o755))?;

    let mut tar_args = vec![
        "-C".to_owned(),
        utf8(&stage_root)?.to_owned(),
        "-cf".to_owned(),
    ];
    let tar_path = tar_dir.path().join("driver-payload.tar");
    tar_args.push(utf8(&tar_path)?.to_owned());
    tar_args.push("omnimic".to_owned());

    let bundle_file_name = if let Some(bundle_path) = bundle {
        let name = bundle_path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bundle path has no name"))?
            .to_string_lossy()
            .into_owned();
        stage_bundle_checked(bundle_path, &stage_root.join(&name))?;
        tar_args.push(name.clone());
        Some(name)
    } else {
        None
    };

    ops.check(&Call::new("/usr/bin/tar", tar_args))?;

    let upload_cmd = format!(
        "set -eu; umask 077; \
         s=$(/usr/bin/mktemp -d /tmp/omnimic-driver.XXXXXXXX); \
         trap 'rm -rf \"$s\"' EXIT; \
         chmod 0700 \"$s\" && tar -C \"$s\" -xf - && \
         chmod 0755 \"$s/omnimic\" && \
         got_sha=$(/usr/bin/shasum -a 256 \"$s/omnimic\" | awk '{{print $1}}') && \
         [ \"$got_sha\" = {sha} ] && \
         got_ver=$(\"$s/omnimic\" --version) && \
         [ \"$got_ver\" = {ver} ] && \
         trap - EXIT && printf '%s\\n' \"$s\"",
        sha = quote(installer_sha),
        ver = quote(installer_version),
    );
    let mut upload = Call::ssh(alias, upload_cmd, Duration::from_secs(60));
    upload.stdin = Input::File(tar_path);
    let upload_reply = ops.check(&upload)?;
    let dir = upload_reply.stdout.trim().to_owned();
    if !dir.starts_with("/tmp/omnimic-driver.") || dir.chars().any(char::is_whitespace) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{alias}: unexpected remote staging directory {dir:?}"),
        ));
    }
    let bin = format!("{dir}/omnimic");
    let bundle = bundle_file_name.map(|name| format!("{dir}/{name}"));
    Ok(RemoteStage { dir, bin, bundle })
}

pub fn install_local(
    ops: &Ops<'_>,
    running: &Path,
    opts: &InstallOpts,
    installed_bundle: &Path,
    hal: Result<HalProbeResult, String>,
) -> io::Result<()> {
    let prebuilt_snapshot = if let Some(path) = &opts.bundle {
        let snap = read_bounded_bundle_snapshot(path)?;
        validate_snapshot_producer_uid(path, snap.producer_uid, ops.layout.uid)?;
        Some(snap)
    } else {
        if !opts.is_tty {
            // Probe sudo before spending time on cargo build + codesign, and return a
            // re-runnable command that does not reference a dropped temporary directory.
            let probe = ops
                .runner
                .run(&Call::new("/usr/bin/sudo", ["-n", "true"]))?;
            if !probe.ok() {
                let retry = format_install_retry_cmd(running, None, opts);
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "sudo requires a password in non-interactive mode. Run interactively:\n  {retry}"
                    ),
                ));
            }
        }
        None
    };

    let (bundle, candidate_sha) = match (&opts.bundle, prebuilt_snapshot) {
        (Some(path), Some(snap)) => (path.clone(), snap.sha256),
        // Build into the workspace's persistent target output directory so the artifact
        // remains on disk if a later step requires an interactive retry.
        _ => {
            let built = build(ops, running, None, Some(ops.layout.uid), opts.allow_adhoc)?;
            let sha = read_bounded_bundle_snapshot(&built)?.sha256;
            (built, sha)
        }
    };
    if !opts.force {
        let current = local_status(ops, installed_bundle, hal);
        if is_idempotent_match(&current, &candidate_sha, ops.layout.uid, opts.allow_adhoc) {
            ops.say(format!(
                "OmniMic.driver is already installed and live ({})",
                &candidate_sha[..12]
            ));
            return Ok(());
        }
    }
    let mut sudo_args = vec![
        utf8(running)?.to_owned(),
        "driver".to_owned(),
        "apply-root".to_owned(),
        "--bundle".to_owned(),
        utf8(&bundle)?.to_owned(),
        "--expected-uid".to_owned(),
        ops.layout.uid.to_string(),
    ];
    if opts.allow_adhoc {
        sudo_args.push("--allow-adhoc".to_owned());
    }
    run_local_sudo(ops, &sudo_args, opts.is_tty)?;
    ops.say("OmniMic.driver installed and verified");
    Ok(())
}

fn install_remote(
    ops: &Ops<'_>,
    config: &Config,
    running: &Path,
    target: &str,
    opts: &InstallOpts,
) -> io::Result<()> {
    let aliases = resolve_remote_aliases(config, target)?;
    let installer_bytes = fs::read(running)?;
    let installer_sha = sha256_hex(&installer_bytes);
    let installer_version = ops.version(running)?;
    let remote_bin_configured = remote_path(&config.remote_bin);
    let mut failed = Vec::new();
    for alias in aliases {
        let result = (|| -> io::Result<()> {
            let uid_reply =
                ops.check(&Call::ssh(&alias, "id -u".into(), Duration::from_secs(15)))?;
            let remote_uid: u32 = uid_reply.stdout.trim().parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{alias}: invalid uid {:?}: {e}", uid_reply.stdout.trim()),
                )
            })?;

            let persistent_retry = format_install_retry_cmd(running, Some(&alias), opts);

            // When `--bundle` is already available, read it ONCE via the bounded snapshot helper,
            // validate its UID from those bytes, and check read-only idempotency BEFORE rejecting
            // headless sudo, so no-op runs never require sudo.
            let prebuilt_sha = if let Some(path) = &opts.bundle {
                let snap = read_bounded_bundle_snapshot(path)?;
                validate_snapshot_producer_uid(path, snap.producer_uid, remote_uid)?;
                if !opts.force
                    && let Ok(val) = remote_driver_status(ops, &alias, &remote_bin_configured)
                    && is_idempotent_match(&val, &snap.sha256, remote_uid, opts.allow_adhoc)
                {
                    ops.say(format!(
                        "{alias}: OmniMic.driver already installed and live ({})",
                        &snap.sha256[..12]
                    ));
                    return Ok(());
                }
                Some(snap.sha256)
            } else {
                None
            };

            if !opts.is_tty && !remote_sudo_ready(ops, &alias)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "remote sudo on {alias} requires a password in non-interactive mode. \
                         Run interactively:\n  {persistent_retry}"
                    ),
                ));
            }

            let _tmp_dir;
            let (bundle, candidate_sha) = match (&opts.bundle, prebuilt_sha) {
                (Some(path), Some(sha)) => (path.clone(), sha),
                _ => {
                    _tmp_dir = tempfile::tempdir()?;
                    let built = build(
                        ops,
                        running,
                        Some(_tmp_dir.path()),
                        Some(remote_uid),
                        opts.allow_adhoc,
                    )?;
                    let sha = read_bounded_bundle_snapshot(&built)?.sha256;
                    (built, sha)
                }
            };

            let stage = upload_verified_temp_installer(
                ops,
                &alias,
                &installer_bytes,
                &installer_sha,
                &installer_version,
                Some(&bundle),
            )?;
            let cleanup = || {
                let _ = ops.runner.run(&Call::ssh(
                    &alias,
                    format!("rm -rf {}", quote(&stage.dir)),
                    Duration::from_secs(15),
                ));
            };

            if !opts.force
                && let Ok(val) = remote_driver_status(ops, &alias, &quote(&stage.bin))
                && is_idempotent_match(&val, &candidate_sha, remote_uid, opts.allow_adhoc)
            {
                cleanup();
                ops.say(format!(
                    "{alias}: OmniMic.driver already installed and live ({})",
                    &candidate_sha[..12]
                ));
                return Ok(());
            }

            let remote_bundle = stage
                .bundle
                .as_deref()
                .ok_or_else(|| io::Error::other("missing staged remote bundle path"))?;
            let remote_uid_str = remote_uid.to_string();
            let mut sub_args = vec![
                "driver",
                "apply-root",
                "--bundle",
                remote_bundle,
                "--expected-uid",
                &remote_uid_str,
            ];
            if opts.allow_adhoc {
                sub_args.push("--allow-adhoc");
            }
            let apply_cmd = build_verified_root_exec_cmd(
                &stage.bin,
                &installer_sha,
                installer_bytes.len() as u64,
                &sub_args,
            );
            let apply_res = run_remote_sudo_with_retry(
                ops,
                &alias,
                &apply_cmd,
                opts.is_tty,
                Some(&persistent_retry),
            );
            // Verify with the staged binary, so before it is cleaned up.
            let verified = apply_res.and_then(|()| {
                verify_remote_installed(
                    ops,
                    &alias,
                    &quote(&stage.bin),
                    &candidate_sha,
                    remote_uid,
                    opts.allow_adhoc,
                )
            });
            cleanup();
            verified?;
            ops.say(format!("{alias}: OmniMic.driver installed and verified"));
            Ok(())
        })();
        if let Err(e) = result {
            ops.say(format!("{alias}: FAILED: {e}"));
            failed.push(format!("{alias}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failed.join("; ")))
    }
}

/// Paths used by `apply_root`. Parameterized for deterministic unit testing.
pub struct ApplyPaths {
    pub hal_bundle: PathBuf,
    pub backup_dir: PathBuf,
    pub stage_dir: PathBuf,
    pub lock_file: PathBuf,
    pub require_root: bool,
    pub verify_timeout: Duration,
    pub verify_poll: Duration,
    /// How long `coreaudiod` may take to exit after SIGTERM before SIGKILL.
    pub term_grace: Duration,
}
impl ApplyPaths {
    pub fn system() -> Self {
        Self {
            hal_bundle: PathBuf::from(INSTALLED_BUNDLE),
            backup_dir: PathBuf::from(BACKUP_DIR),
            stage_dir: PathBuf::from(STAGE_DIR),
            lock_file: PathBuf::from(DRIVER_LOCK),
            require_root: true,
            verify_timeout: VERIFY_TIMEOUT,
            verify_poll: VERIFY_POLL,
            term_grace: TERM_GRACE,
        }
    }
}

fn is_allowed_bundle_dir(rel: &Path) -> bool {
    rel == Path::new("Contents")
        || rel == Path::new("Contents/MacOS")
        || rel == Path::new("Contents/_CodeSignature")
}

fn allowed_bundle_file_mode(rel: &Path) -> Option<u32> {
    if rel == Path::new("Contents/MacOS/OmniMic") {
        Some(0o755)
    } else if rel == Path::new("Contents/Info.plist")
        || (rel.parent() == Some(Path::new("Contents/_CodeSignature")) && rel.file_name().is_some())
    {
        Some(0o644)
    } else {
        None
    }
}

fn copy_regular_file_at(
    parent: &OwnedFd,
    name: &CStr,
    dst: &Path,
    mode: u32,
    label: &str,
    max_bytes: u64,
) -> io::Result<()> {
    let mut reader = openat_regular_file(parent, name, label, max_bytes)?;
    let mut writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(dst)?;
    let mut limited = (&mut reader).take(max_bytes + 1);
    let copied = io::copy(&mut limited, &mut writer)?;
    if copied > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bundle file {label} exceeded {max_bytes} bytes during copy"),
        ));
    }
    writer.flush()?;
    fs::set_permissions(dst, Permissions::from_mode(mode))?;
    Ok(())
}

struct DirStream(*mut libc::DIR);
impl Drop for DirStream {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `fdopendir` and has not been closed yet.
            unsafe { libc::closedir(self.0) };
        }
    }
}

/// Copy only allowlisted regular files and directories of an `OmniMic.driver` bundle,
/// traversing exclusively via pinned directory descriptors (`openat` with `O_NOFOLLOW`)
/// so symlinks, FIFOs, special files, unexpected paths, and path-reopen TOCTOU are rejected.
pub fn stage_bundle_checked(src: &Path, dst: &Path) -> io::Result<()> {
    let root_fd = open_dir_pinned(src)?;
    fs::create_dir_all(dst)?;
    fs::set_permissions(dst, Permissions::from_mode(0o755))?;
    let mut file_count = 0usize;
    stage_walk_fd(&root_fd, dst, Path::new(""), 0, &mut file_count)?;
    if !dst.join("Contents/Info.plist").is_file() || !dst.join("Contents/MacOS/OmniMic").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is missing Contents/Info.plist or Contents/MacOS/OmniMic",
                src.display()
            ),
        ));
    }
    Ok(())
}

fn stage_walk_fd(
    dir_fd: &OwnedFd,
    dst_root: &Path,
    rel: &Path,
    depth: usize,
    file_count: &mut usize,
) -> io::Result<()> {
    if depth > 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bundle directory nesting exceeds maximum depth",
        ));
    }
    // Duplicate the pinned directory descriptor for `fdopendir` so `dir_fd` stays open
    // for `fstatat`/`openat` calls and `DirStream::drop` closes only the duplicate.
    // SAFETY: `dir_fd` is a valid open directory fd.
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dup_fd` is a valid owned directory fd; `fdopendir` takes ownership on success.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `dup_fd`.
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }
    let stream = DirStream(dirp);

    loop {
        // Clear errno before `readdir` so EOF (NULL + errno == 0) is distinguished from errors.
        // SAFETY: `__error()` returns a valid thread-local errno pointer on macOS.
        unsafe { *libc::__error() = 0 };
        // SAFETY: `stream.0` is a valid open `DIR*`.
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            // SAFETY: `__error()` returns a valid thread-local errno pointer on macOS.
            let err_no = unsafe { *libc::__error() };
            if err_no != 0 {
                return Err(io::Error::from_raw_os_error(err_no));
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is a NUL-terminated C string.
        let name_cstr = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let name_bytes = name_cstr.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let name_os = OsStr::from_bytes(name_bytes);
        let entry_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(name_os)
        } else {
            rel.join(name_os)
        };
        let label = entry_rel.display().to_string();
        let to = dst_root.join(&entry_rel);

        // SAFETY: `dir_fd` is a valid directory fd and `name_cstr` is NUL-terminated.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                name_cstr.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing symlink in driver bundle: {label}"),
                ));
            }
            libc::S_IFDIR => {
                if !is_allowed_bundle_dir(&entry_rel) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing unexpected directory in driver bundle: {label}"),
                    ));
                }
                let child_fd = openat_dir(dir_fd, name_cstr, &label)?;
                fs::create_dir(&to)?;
                fs::set_permissions(&to, Permissions::from_mode(0o755))?;
                stage_walk_fd(&child_fd, dst_root, &entry_rel, depth + 1, file_count)?;
            }
            libc::S_IFREG => {
                *file_count += 1;
                if *file_count > MAX_BUNDLE_FILES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "bundle exceeds maximum file count",
                    ));
                }
                let mode = allowed_bundle_file_mode(&entry_rel).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing unexpected file in driver bundle: {label}"),
                    )
                })?;
                let max_bytes = if entry_rel == Path::new("Contents/Info.plist") {
                    MAX_INFO_PLIST_BYTES
                } else {
                    MAX_BUNDLE_FILE_BYTES
                };
                copy_regular_file_at(dir_fd, name_cstr, &to, mode, &label, max_bytes)?;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing special file in driver bundle: {label}"),
                ));
            }
        }
    }
    Ok(())
}

/// Verify `codesign -dvv` output enforces the required bundle identifier and signing policy.
pub fn verify_signing_policy(codesign_output: &str, allow_adhoc: bool) -> io::Result<()> {
    let mut identifier = None;
    let mut team_id = None;
    let mut has_dev_id_authority = false;
    let mut is_adhoc = false;
    for line in codesign_output.lines() {
        let line = line.trim();
        if let Some(val) = line.strip_prefix("Identifier=") {
            identifier = Some(val.trim());
        } else if let Some(val) = line.strip_prefix("TeamIdentifier=") {
            team_id = Some(val.trim());
        } else if let Some(val) = line.strip_prefix("Authority=") {
            if val.trim().starts_with("Developer ID Application:") {
                has_dev_id_authority = true;
            }
        } else if line == "Signature=adhoc" {
            is_adhoc = true;
        }
    }
    if identifier != Some(DRIVER_BUNDLE_ID) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "driver bundle identifier {identifier:?} does not match required {DRIVER_BUNDLE_ID:?}"
            ),
        ));
    }
    let valid_dev_id = team_id == Some(DRIVER_TEAM_ID) && has_dev_id_authority;
    if valid_dev_id {
        return Ok(());
    }
    let adhoc_signature = is_adhoc || team_id == Some("not set");
    if allow_adhoc && adhoc_signature {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "driver signature policy rejected bundle (team={team_id:?}, dev_id_authority={has_dev_id_authority}, allow_adhoc={allow_adhoc}); \
             expected Developer ID Application for team {DRIVER_TEAM_ID}"
        ),
    ))
}

/// Atomically exchange two existing paths on the same volume via macOS `renamex_np(RENAME_SWAP)`.
fn atomic_swap_dirs(a: &Path, b: &Path) -> io::Result<()> {
    let c_a = CString::new(a.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let c_b = CString::new(b.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `c_a` and `c_b` are valid NUL-terminated C strings.
    let rc = unsafe { libc::renamex_np(c_a.as_ptr(), c_b.as_ptr(), libc::RENAME_SWAP) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct StageGuard(Option<PathBuf>);
impl StageGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for StageGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn acquire_driver_lock(lock_path: &Path) -> io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path)?;
    file.lock()?;
    Ok(file)
}

/// PIDs of every running `coreaudiod`; empty when there is none.
fn coreaudiod_pids(ops: &Ops<'_>) -> io::Result<Vec<u32>> {
    let reply = ops
        .runner
        .run(&Call::new("/usr/bin/pgrep", ["-x", "coreaudiod"]))?;
    match reply.code {
        Some(0) => reply
            .stdout
            .split_whitespace()
            .map(|pid| {
                pid.parse().map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("pgrep reported an invalid coreaudiod pid {pid:?}: {e}"),
                    )
                })
            })
            .collect(),
        // pgrep exits 1 when nothing matched, and higher when it failed.
        Some(1) => Ok(Vec::new()),
        _ => Err(io::Error::other(format!(
            "pgrep coreaudiod failed: {}",
            reply.explain()
        ))),
    }
}

/// Signal `coreaudiod` by name. That it is not running is not an error.
fn killall_coreaudiod(ops: &Ops<'_>, signal: Option<&str>) -> io::Result<()> {
    let args = signal.into_iter().chain(["coreaudiod"]);
    let reply = ops.runner.run(&Call::new("/usr/bin/killall", args))?;
    if reply.ok() || reply.explain().contains("No matching processes") {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "killall coreaudiod failed: {}",
        reply.explain()
    )))
}

/// Restart `coreaudiod` and wait until launchd has respawned it and `ready` succeeds.
///
/// System Integrity Protection forbids `launchctl kickstart -k` on this service, but root may
/// still signal the process. Sends SIGTERM, then SIGKILL if the old process outlives
/// `paths.term_grace`. After that, `ready` has `paths.verify_timeout` to succeed, and is only
/// tried while a single new PID is stable, never against the outgoing process.
/// `what` names the operation in the timeout error.
fn restart_coreaudiod(
    ops: &Ops<'_>,
    paths: &ApplyPaths,
    what: &str,
    ready: &dyn Fn() -> Result<(), String>,
) -> io::Result<()> {
    let old = coreaudiod_pids(ops)?;
    killall_coreaudiod(ops, None)?;
    let grace = Instant::now() + paths.term_grace;
    // launchd may respawn at once, so wait for the old PID to go, not for a gap.
    while coreaudiod_pids(ops)?.iter().any(|pid| old.contains(pid)) {
        if Instant::now() >= grace {
            killall_coreaudiod(ops, Some("-9"))?;
            break;
        }
        thread::sleep(paths.verify_poll.min(paths.term_grace));
    }

    let deadline = Instant::now() + paths.verify_timeout;
    let mut previous: Option<u32> = None;
    let mut last_reason = String::from("coreaudiod did not stabilize");
    while Instant::now() < deadline {
        let current = match coreaudiod_pids(ops) {
            Ok(pids) => match pids[..] {
                [] => Err("coreaudiod not running".into()),
                [pid] if old.contains(&pid) => {
                    Err(format!("old coreaudiod (pid {pid}) has not exited"))
                }
                [pid] => Ok(pid),
                _ => Err(format!(
                    "several coreaudiod processes are running: {pids:?}"
                )),
            },
            Err(e) => Err(e.to_string()),
        };
        match current {
            Ok(pid) if previous == Some(pid) => match ready() {
                Ok(()) => return Ok(()),
                Err(reason) => last_reason = reason,
            },
            Ok(pid) => previous = Some(pid),
            Err(reason) => {
                previous = None;
                last_reason = reason;
            }
        }
        thread::sleep(paths.verify_poll);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "{what} failed after {:?}: {last_reason}",
            paths.verify_timeout
        ),
    ))
}

fn verify_coreaudiod_and_hal(
    ops: &Ops<'_>,
    paths: &ApplyPaths,
    hal_probe: &dyn Fn() -> Result<HalProbeResult, String>,
) -> io::Result<()> {
    restart_coreaudiod(ops, paths, "driver verification", &|| match hal_probe() {
        Ok(h) if h.healthy() => Ok(()),
        Ok(h) => Err(format!(
            "OmniMic_UID not healthy (live={}, rate={}, in={}, out={}, poisoned={})",
            h.live, h.sample_rate, h.input_channels, h.output_channels, h.poisoned
        )),
        Err(e) => Err(format!("HAL probe failed: {e}")),
    })
}

/// Hidden transactional root installer:
/// `omnimic driver apply-root --bundle <path> --expected-uid <uid> [--allow-adhoc]`.
pub fn apply_root(
    ops: &Ops<'_>,
    candidate: &Path,
    expected_uid: u32,
    allow_adhoc: bool,
    paths: &ApplyPaths,
    hal_probe: &dyn Fn() -> Result<HalProbeResult, String>,
) -> io::Result<()> {
    if paths.require_root {
        // SAFETY: always succeeds and takes no arguments.
        if unsafe { libc::geteuid() } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "omnimic driver apply-root must be run as root (via sudo)",
            ));
        }
    }
    if paths.backup_dir.starts_with(HAL_DIR) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup_dir must be outside /Library/Audio/Plug-Ins/HAL/",
        ));
    }

    // Serialize all driver mutations across processes.
    let _tx_lock = acquire_driver_lock(&paths.lock_file)?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tx_id = format!("tx-{}-{nanos}", std::process::id());

    // 1. Stage outside HAL with strict file/path checks, set root:wheel + 0755/0644,
    //    clear xattrs, and verify codesign integrity + signing policy + plist + producer UID.
    let staged_root = paths.stage_dir.join(&tx_id);
    if staged_root.exists() {
        fs::remove_dir_all(&staged_root)?;
    }
    let mut stage_guard = StageGuard::new(staged_root.clone());
    let staged_bundle = staged_root.join("OmniMic.driver");
    stage_bundle_checked(candidate, &staged_bundle)?;
    if paths.require_root {
        ops.check(&Call::new(
            "/usr/sbin/chown",
            ["-R", "root:wheel", utf8(&staged_bundle)?],
        ))?;
    }
    ops.check(&Call::new("/usr/bin/xattr", ["-cr", utf8(&staged_bundle)?]))?;
    ops.check(&Call::new(
        "/usr/bin/codesign",
        ["--verify", "--deep", "--strict", utf8(&staged_bundle)?],
    ))?;
    let info_reply = ops.check(&Call::new(
        "/usr/bin/codesign",
        ["-dvv", utf8(&staged_bundle)?],
    ))?;
    verify_signing_policy(
        &format!("{}\n{}", info_reply.stdout, info_reply.stderr),
        allow_adhoc,
    )?;
    let plist_rel = Path::new("Contents/Info.plist");
    ops.check(&Call::new(
        "/usr/bin/plutil",
        ["-lint", utf8(&staged_bundle.join(plist_rel))?],
    ))?;
    // Validate OmniMicProducerUID directly on the staged immutable Info.plist before RENAME_SWAP.
    let staged_snap = read_bounded_bundle_snapshot(&staged_bundle)?;
    validate_snapshot_producer_uid(&staged_bundle, staged_snap.producer_uid, expected_uid)?;

    // 2. Atomically install into HAL and preserve any previous bundle in a
    //    transaction-specific backup directory OUTSIDE /Library/Audio/Plug-Ins/HAL/.
    if let Some(parent) = paths.hal_bundle.parent() {
        let existed = parent.exists();
        fs::create_dir_all(parent)?;
        if !existed {
            fs::set_permissions(parent, Permissions::from_mode(0o755))?;
        }
    }
    let tx_backup = paths.backup_dir.join(&tx_id);
    let backup_bundle = tx_backup.join("OmniMic.driver");
    let had_previous = paths.hal_bundle.exists();
    if had_previous {
        fs::create_dir_all(&tx_backup)?;
        // Single-syscall atomic directory exchange: `hal_bundle` never disappears.
        atomic_swap_dirs(&staged_bundle, &paths.hal_bundle)?;
        // `staged_bundle` now holds the previous installed bundle; move it to `backup_bundle`.
        if let Err(e) = fs::rename(&staged_bundle, &backup_bundle) {
            let mut details = vec![format!("failed to archive previous bundle to backup: {e}")];
            if let Err(re) = atomic_swap_dirs(&staged_bundle, &paths.hal_bundle) {
                details.push(format!(
                    "failed to swap previous bundle back into HAL (previous bundle remains at {}): {re}",
                    staged_bundle.display()
                ));
                stage_guard.disarm();
            }
            return Err(io::Error::other(details.join("; ")));
        }
    } else {
        fs::rename(&staged_bundle, &paths.hal_bundle)?;
    }
    // Staging directory is now empty; clean it up.
    drop(stage_guard);

    // 3. Restart coreaudiod and verify a new stable PID + live OmniMic_UID.
    let verify = verify_coreaudiod_and_hal(ops, paths, hal_probe);

    if let Err(err) = verify {
        ops.say(format!(
            "apply-root verification failed ({err}); rolling back"
        ));
        let mut rollback_errors = Vec::new();
        if had_previous {
            let restore_res = if paths.hal_bundle.exists() {
                atomic_swap_dirs(&backup_bundle, &paths.hal_bundle)
            } else {
                fs::rename(&backup_bundle, &paths.hal_bundle)
            };
            match restore_res {
                Ok(()) => {
                    // `backup_bundle` now holds the failed candidate (if swapped); move it aside
                    // so it cannot be mistaken for a good backup.
                    if backup_bundle.exists() {
                        let failed_copy = tx_backup.join("failed-candidate.driver");
                        if let Err(e) = fs::rename(&backup_bundle, &failed_copy) {
                            rollback_errors
                                .push(format!("failed to quarantine failed candidate: {e}"));
                        }
                    }
                    if !paths.hal_bundle.join("Contents/MacOS/OmniMic").is_file()
                        || !paths.hal_bundle.join("Contents/Info.plist").is_file()
                    {
                        rollback_errors
                            .push("restored bundle is missing required Contents files".into());
                    }
                    if let Err(e) = verify_coreaudiod_and_hal(ops, paths, hal_probe) {
                        rollback_errors.push(format!("rollback verification failed: {e}"));
                    }
                }
                Err(e) => {
                    rollback_errors.push(format!(
                        "failed to restore backup from {}: {e}",
                        backup_bundle.display()
                    ));
                    if let Err(ke) =
                        restart_coreaudiod(ops, paths, "coreaudiod restart", &|| Ok(()))
                    {
                        rollback_errors.push(format!("rollback coreaudiod restart failed: {ke}"));
                    }
                }
            }
        } else {
            if paths.hal_bundle.exists()
                && let Err(e) = fs::remove_dir_all(&paths.hal_bundle)
            {
                rollback_errors.push(format!("failed to remove unverified bundle: {e}"));
            }
            if let Err(e) = restart_coreaudiod(ops, paths, "coreaudiod restart", &|| Ok(())) {
                rollback_errors.push(format!("rollback coreaudiod restart failed: {e}"));
            }
        }
        if !rollback_errors.is_empty() {
            return Err(io::Error::new(
                err.kind(),
                format!("{err}; rollback failed: {}", rollback_errors.join("; ")),
            ));
        }
        return Err(err);
    }
    Ok(())
}

/// Hidden transactional root uninstaller: `omnimic driver uninstall-root`.
/// Acquires the same `DRIVER_LOCK` as `apply_root`, removes the bundle, restarts
/// `coreaudiod`, and verifies `OmniMic_UID` is no longer live in HAL.
pub fn uninstall_root(
    ops: &Ops<'_>,
    paths: &ApplyPaths,
    hal_probe: &dyn Fn() -> Result<HalProbeResult, String>,
) -> io::Result<()> {
    if paths.require_root {
        // SAFETY: always succeeds and takes no arguments.
        if unsafe { libc::geteuid() } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "omnimic driver uninstall-root must be run as root (via sudo)",
            ));
        }
    }

    // Serialize with `apply_root` via the exact same DRIVER_LOCK.
    let _tx_lock = acquire_driver_lock(&paths.lock_file)?;

    if paths.hal_bundle.exists() {
        fs::remove_dir_all(&paths.hal_bundle)?;
    }
    restart_coreaudiod(ops, paths, "driver uninstall verification", &|| {
        if paths.hal_bundle.exists() {
            return Err(format!("{} still exists", paths.hal_bundle.display()));
        }
        match hal_probe() {
            Ok(h) if !h.live => Ok(()),
            Ok(_) => Err("OmniMic_UID is still live in HAL after uninstall".into()),
            Err(e) => Err(format!("HAL probe failed: {e}")),
        }
    })
}

/// `omnimic driver uninstall [--remote <alias|all>]`
pub fn uninstall(
    ops: &Ops<'_>,
    config: Option<&Config>,
    running: &Path,
    remote: Option<&str>,
    is_tty: bool,
) -> io::Result<()> {
    if let Some(remote) = remote {
        let config = config.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "config.json is required for --remote",
            )
        })?;
        let aliases = resolve_remote_aliases(config, remote)?;
        let installer_bytes = fs::read(running)?;
        let installer_sha = sha256_hex(&installer_bytes);
        let installer_version = ops.version(running)?;
        let mut failed = Vec::new();
        for alias in aliases {
            let result = (|| -> io::Result<()> {
                let persistent_retry = format_uninstall_retry_cmd(running, Some(&alias));
                if !is_tty && !remote_sudo_ready(ops, &alias)? {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "remote sudo on {alias} requires a password in non-interactive mode. \
                             Run interactively:\n  {persistent_retry}"
                        ),
                    ));
                }
                let stage = upload_verified_temp_installer(
                    ops,
                    &alias,
                    &installer_bytes,
                    &installer_sha,
                    &installer_version,
                    None,
                )?;
                let cleanup = || {
                    let _ = ops.runner.run(&Call::ssh(
                        &alias,
                        format!("rm -rf {}", quote(&stage.dir)),
                        Duration::from_secs(15),
                    ));
                };
                let uninstall_cmd = build_verified_root_exec_cmd(
                    &stage.bin,
                    &installer_sha,
                    installer_bytes.len() as u64,
                    &["driver", "uninstall-root"],
                );
                let res = run_remote_sudo_with_retry(
                    ops,
                    &alias,
                    &uninstall_cmd,
                    is_tty,
                    Some(&persistent_retry),
                )
                .and_then(|()| verify_remote_uninstalled(ops, &alias, &quote(&stage.bin)));
                cleanup();
                res
            })();
            if let Err(e) = result {
                ops.say(format!("{alias}: FAILED: {e}"));
                failed.push(format!("{alias}: {e}"));
            } else {
                ops.say(format!("{alias}: OmniMic.driver uninstalled"));
            }
        }
        return if failed.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failed.join("; ")))
        };
    }
    uninstall_local(ops, running, Path::new(INSTALLED_BUNDLE), is_tty)
}

pub fn uninstall_local(
    ops: &Ops<'_>,
    running: &Path,
    installed_bundle: &Path,
    is_tty: bool,
) -> io::Result<()> {
    if !installed_bundle.exists() {
        ops.say("OmniMic.driver is not installed");
        return Ok(());
    }
    let args = vec![
        utf8(running)?.to_owned(),
        "driver".to_owned(),
        "uninstall-root".to_owned(),
    ];
    run_local_sudo(ops, &args, is_tty)?;
    ops.say("OmniMic.driver uninstalled");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{Layout, Reply, Runner, Timing};
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    };

    /// Generous mock-restart verification deadline: under macOS `taskpolicy -b` background
    /// scheduling, a 5-10 ms `verify_poll` sleep can coalesce to 60-100 ms, which would exhaust
    /// tight sub-second budgets before `restart_coreaudiod` sees two stable polls and probes HAL.
    const TEST_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);

    type MockHandler = Box<dyn Fn(&Call) -> io::Result<Reply> + Sync + Send>;
    struct MockRunner {
        calls: Mutex<Vec<Call>>,
        handler: MockHandler,
    }
    impl MockRunner {
        fn new(handler: impl Fn(&Call) -> io::Result<Reply> + Sync + Send + 'static) -> Self {
            Self {
                calls: Mutex::default(),
                handler: Box::new(handler),
            }
        }
    }
    impl Runner for MockRunner {
        fn run(&self, call: &Call) -> io::Result<Reply> {
            self.calls.lock().unwrap().push(call.clone());
            (self.handler)(call)
        }
    }

    fn ok_reply(stdout: &str) -> Reply {
        Reply {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }
    fn fail_reply(code: i32, stderr: &str) -> Reply {
        Reply {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    /// `coreaudiod` under launchd, as seen through `pgrep` and `killall`. Each kill replaces the
    /// process with one that has a new PID.
    struct FakeCoreaudiod {
        /// 0 while stopped.
        pid: AtomicU32,
        ignores_term: bool,
    }
    impl FakeCoreaudiod {
        fn running() -> Self {
            Self {
                pid: AtomicU32::new(1234),
                ignores_term: false,
            }
        }
        fn reply(&self, call: &Call) -> Reply {
            let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
            let pid = self.pid.load(Ordering::SeqCst);
            match (call.program.as_str(), &args[..]) {
                ("/usr/bin/pgrep", ["-x", "coreaudiod"]) if pid == 0 => fail_reply(1, ""),
                ("/usr/bin/pgrep", ["-x", "coreaudiod"]) => ok_reply(&format!("{pid}\n")),
                ("/usr/bin/killall", ["coreaudiod"]) if self.ignores_term => ok_reply(""),
                ("/usr/bin/killall", ["coreaudiod"] | ["-9", "coreaudiod"]) => {
                    self.pid.store(pid.max(1234) + 1, Ordering::SeqCst);
                    if pid == 0 {
                        fail_reply(1, "No matching processes belonging to you were found")
                    } else {
                        ok_reply("")
                    }
                }
                _ => panic!("unexpected coreaudiod call: {call:?}"),
            }
        }
    }

    /// What `driver status --json` prints once `sha` is installed for `uid` and live.
    fn installed_status(sha: &str, uid: u32, signing: &str) -> String {
        json!({
            "installed": true,
            "hal_live": true,
            "hal_healthy": true,
            "poisoned": false,
            "sha256": sha,
            "producer_uid": uid,
            "signing": signing,
            "signing_verified": true,
        })
        .to_string()
    }
    const ABSENT_STATUS: &str = r#"{"installed":false,"hal_live":false,"hal_healthy":false}"#;

    fn make_bundle(dir: &Path, version: &str, uid: u32, bin_bytes: &[u8]) -> PathBuf {
        let bundle = dir.join("OmniMic.driver");
        let macos = bundle.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let template = include_str!("../../omnimic-driver/Info.plist.template");
        let plist = render_info_plist(template, version, uid).unwrap();
        fs::write(bundle.join("Contents/Info.plist"), plist).unwrap();
        fs::write(macos.join("OmniMic"), bin_bytes).unwrap();
        bundle
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn plist_rendering_substitutes_version_and_uid() {
        let template = include_str!("../../omnimic-driver/Info.plist.template");
        let rendered = render_info_plist(template, "0.1.0", 502).unwrap();
        assert!(rendered.contains("<string>0.1.0</string>"));
        assert!(rendered.contains("<integer>502</integer>"));
        assert!(!rendered.contains("__VERSION__"));
        assert!(!rendered.contains("__PRODUCER_UID__"));
        assert!(render_info_plist(template, "bad<ver>", 501).is_err());
        assert!(render_info_plist(template, "", 501).is_err());
    }

    #[test]
    fn install_is_idempotent_when_sha_and_hal_match() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate_dir = tmp.path().join("cand");
        let hal_dir = tmp.path().join("hal");
        let candidate = make_bundle(&candidate_dir, "0.1.0", 501, b"driver-bytes");
        let installed = make_bundle(&hal_dir, "0.1.0", 501, b"driver-bytes");

        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/codesign" {
                if call.args.first().map(String::as_str) == Some("--verify") {
                    return Ok(ok_reply(""));
                }
                if call.args.first().map(String::as_str) == Some("-dvv") {
                    return Ok(ok_reply(VALID_CODESIGN_DVV));
                }
            }
            panic!("should not invoke sudo or plutil when idempotent: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let said = Mutex::new(Vec::<String>::new());
        let say = |s: &str| said.lock().unwrap().push(s.to_owned());
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let hal = Ok(HalProbeResult {
            live: true,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        });
        let opts = InstallOpts {
            bundle: Some(candidate),
            remote: None,
            force: false,
            allow_adhoc: false,
            is_tty: false,
        };
        install_local(&ops, Path::new("/bin/omnimic"), &opts, &installed, hal).unwrap();
        assert!(
            said.lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("already installed and live"))
        );
    }

    #[test]
    fn non_tty_sudo_fails_fast_with_exact_command() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/sudo" && call.args == ["-n", "true"] {
                return Ok(fail_reply(1, "sudo: a password is required"));
            }
            if call.program == "/usr/bin/ssh"
                && call.args.last().map(String::as_str) == Some(REMOTE_SUDO_PROBE)
            {
                return Ok(fail_reply(1, "sudo: a password is required"));
            }
            panic!("unexpected call in non-tty sudo test: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };

        let local_err = run_local_sudo(
            &ops,
            &[
                "/usr/local/bin/omnimic".into(),
                "driver".into(),
                "apply-root".into(),
                "--bundle".into(),
                "/tmp/OmniMic.driver".into(),
            ],
            false,
        )
        .unwrap_err();
        assert_eq!(local_err.kind(), io::ErrorKind::PermissionDenied);
        let msg = local_err.to_string();
        assert!(
            msg.contains("sudo '/usr/local/bin/omnimic' 'driver' 'apply-root'"),
            "{msg}"
        );

        let remote_err = run_remote_sudo(
            &ops,
            "ska",
            "~/.local/bin/omnimic driver apply-root --bundle '/tmp/OmniMic.driver'",
            false,
        )
        .unwrap_err();
        assert_eq!(remote_err.kind(), io::ErrorKind::PermissionDenied);
        let rmsg = remote_err.to_string();
        assert!(rmsg.contains("ssh -t 'ska'"), "{rmsg}");
        assert!(rmsg.contains("apply-root"), "{rmsg}");
    }

    const VALID_CODESIGN_DVV: &str = "Identifier=com.omnihid.omnimic.driver\n\
        Authority=Developer ID Application: Test Org (L766335HP7)\n\
        TeamIdentifier=L766335HP7\n";

    #[test]
    fn apply_root_swaps_and_rolls_back_on_verification_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let old_dir = tmp.path().join("hal");
        let installed = make_bundle(&old_dir, "0.1.0", 501, b"old-driver");
        let cand_dir = tmp.path().join("cand");
        let candidate = make_bundle(&cand_dir, "0.1.0", 501, b"new-driver");

        let daemon = FakeCoreaudiod::running();
        let runner = MockRunner::new(move |call| match call.program.as_str() {
            "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                Ok(ok_reply(VALID_CODESIGN_DVV))
            }
            "/usr/bin/plutil" if call.args.first().map(String::as_str) == Some("-convert") => Ok(
                ok_reply(r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#),
            ),
            "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
            "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
            _ => panic!("unexpected call: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = ApplyPaths {
            hal_bundle: installed.clone(),
            backup_dir: tmp.path().join("backup"),
            stage_dir: tmp.path().join("stage"),
            lock_file: tmp.path().join("driver.lock"),
            require_root: false,
            verify_timeout: TEST_VERIFY_TIMEOUT,
            verify_poll: Duration::from_millis(10),
            term_grace: Duration::from_millis(20),
        };

        // Fail HAL verification for new-driver, succeed after rollback restores old-driver.
        let installed_probe = installed.clone();
        let err = apply_root(&ops, &candidate, 501, false, &paths, &move || {
            if fs::read(installed_probe.join("Contents/MacOS/OmniMic")).ok()
                == Some(b"old-driver".to_vec())
            {
                Ok(HalProbeResult {
                    live: true,
                    input_channels: 1,
                    output_channels: 0,
                    sample_rate: 48_000.0,
                    driver_clients: 0,
                    attached: false,
                    session_id: 0,
                    poisoned: false,
                })
            } else {
                Err("driver missing".into())
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            !err.to_string().contains("rollback failed"),
            "clean rollback should not report rollback failure: {err}"
        );
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"old-driver"
        );

        // Succeed HAL verification -> must leave new-driver in place and backup outside HAL.
        apply_root(&ops, &candidate, 501, false, &paths, &|| {
            Ok(HalProbeResult {
                live: true,
                input_channels: 1,
                output_channels: 0,
                sample_rate: 48_000.0,
                driver_clients: 0,
                attached: false,
                session_id: 0,
                poisoned: false,
            })
        })
        .unwrap();
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"new-driver"
        );
        // Find the transaction-specific backup containing old-driver.
        let mut found_backup = false;
        for entry in fs::read_dir(&paths.backup_dir).unwrap() {
            let p = entry
                .unwrap()
                .path()
                .join("OmniMic.driver/Contents/MacOS/OmniMic");
            if p.is_file() && fs::read(&p).unwrap() == b"old-driver" {
                found_backup = true;
            }
        }
        assert!(
            found_backup,
            "expected transaction-specific backup of old-driver"
        );
    }

    fn synthetic_macho(code: &[u8], sig_blob: &[u8], linkedit_vmsize: u64) -> Vec<u8> {
        // Minimal 64-bit Mach-O header (32 bytes) + LC_SEGMENT_64(__LINKEDIT, 72 bytes)
        // + LC_CODE_SIGNATURE (16 bytes) + code payload + signature blob.
        let sizeofcmds: u32 = 72 + 16;
        let dataoff: u32 = 32 + sizeofcmds + code.len() as u32;
        let datasize: u32 = sig_blob.len() as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&0xfeed_facf_u32.to_le_bytes()); // MH_MAGIC_64
        out.extend_from_slice(&0x0100_000c_u32.to_le_bytes()); // CPU_TYPE_ARM64
        out.extend_from_slice(&0_u32.to_le_bytes()); // cpusubtype
        out.extend_from_slice(&6_u32.to_le_bytes()); // MH_DYLIB
        out.extend_from_slice(&2_u32.to_le_bytes()); // ncmds = 2
        out.extend_from_slice(&sizeofcmds.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes()); // flags
        out.extend_from_slice(&0_u32.to_le_bytes()); // reserved

        // LC_SEGMENT_64 (72 bytes)
        out.extend_from_slice(&0x19_u32.to_le_bytes());
        out.extend_from_slice(&72_u32.to_le_bytes());
        let mut segname = [0u8; 16];
        segname[..10].copy_from_slice(b"__LINKEDIT");
        out.extend_from_slice(&segname);
        out.extend_from_slice(&0_u64.to_le_bytes()); // vmaddr
        out.extend_from_slice(&linkedit_vmsize.to_le_bytes()); // vmsize (offset 32..40)
        out.extend_from_slice(&(dataoff as u64).to_le_bytes()); // fileoff
        out.extend_from_slice(&(datasize as u64).to_le_bytes()); // filesize (offset 48..56)
        out.extend_from_slice(&0_u32.to_le_bytes()); // maxprot
        out.extend_from_slice(&0_u32.to_le_bytes()); // initprot
        out.extend_from_slice(&0_u32.to_le_bytes()); // nsects
        out.extend_from_slice(&0_u32.to_le_bytes()); // flags

        // LC_CODE_SIGNATURE (16 bytes)
        out.extend_from_slice(&0x1d_u32.to_le_bytes());
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&dataoff.to_le_bytes());
        out.extend_from_slice(&datasize.to_le_bytes());

        out.extend_from_slice(code);
        out.extend_from_slice(sig_blob);
        out
    }

    #[test]
    fn bundle_sha256_is_signature_independent_for_macho() {
        let tmp = tempfile::tempdir().unwrap();
        let b1 = make_bundle(
            &tmp.path().join("b1"),
            "0.1.0",
            501,
            &synthetic_macho(b"CODE_BYTES_V1", b"TIMESTAMP_SIG_1", 16384),
        );
        // Re-signed with different timestamp token & __LINKEDIT vmsize -> identical hash.
        let b2 = make_bundle(
            &tmp.path().join("b2"),
            "0.1.0",
            501,
            &synthetic_macho(b"CODE_BYTES_V1", b"DIFFERENT_LONGER_TIMESTAMP_SIG_2", 32768),
        );
        assert_eq!(bundle_sha256(&b1).unwrap(), bundle_sha256(&b2).unwrap());

        // Different code bytes -> different hash.
        let b3 = make_bundle(
            &tmp.path().join("b3"),
            "0.1.0",
            501,
            &synthetic_macho(b"CODE_BYTES_V2", b"TIMESTAMP_SIG_1", 16384),
        );
        assert_ne!(bundle_sha256(&b1).unwrap(), bundle_sha256(&b3).unwrap());

        // Different Info.plist producer UID -> different hash.
        let b4 = make_bundle(
            &tmp.path().join("b4"),
            "0.1.0",
            502,
            &synthetic_macho(b"CODE_BYTES_V1", b"TIMESTAMP_SIG_1", 16384),
        );
        assert_ne!(bundle_sha256(&b1).unwrap(), bundle_sha256(&b4).unwrap());
    }

    #[test]
    fn install_local_headless_without_bundle_probes_sudo_before_build() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/sudo" && call.args == ["-n", "true"] {
                return Ok(fail_reply(1, "sudo: a password is required"));
            }
            panic!("should probe sudo before invoking cargo or anything else: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let opts = InstallOpts {
            bundle: None,
            remote: None,
            force: false,
            allow_adhoc: true,
            is_tty: false,
        };
        let err = install_local(
            &ops,
            Path::new("/usr/local/bin/omnimic"),
            &opts,
            &tmp.path().join("hal/OmniMic.driver"),
            Err("not live".into()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let msg = err.to_string();
        assert!(msg.contains("driver install --allow-adhoc"), "{msg}");
        assert!(
            !msg.contains("apply-root"),
            "must not reference a dropped tempdir: {msg}"
        );
    }

    #[test]
    fn install_rejects_prebuilt_bundle_with_mismatched_uid_local_and_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"driver");
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();

        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/plutil" {
                return Ok(ok_reply(
                    r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#,
                ));
            }
            if call.program == "/usr/bin/ssh"
                && call.args.last().map(String::as_str) == Some("id -u")
            {
                return Ok(ok_reply("502\n"));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            panic!("unexpected call on UID mismatch: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 502,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let opts = InstallOpts {
            bundle: Some(bundle.clone()),
            remote: None,
            force: false,
            allow_adhoc: false,
            is_tty: false,
        };
        let err = install_local(
            &ops,
            &fake_bin,
            &opts,
            &tmp.path().join("hal/OmniMic.driver"),
            Err("not live".into()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("502"), "{err}");

        // Remote with UID 502 must also reject the UID-501 bundle.
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();
        let remote_opts = InstallOpts {
            bundle: Some(bundle),
            remote: Some("ska".into()),
            force: false,
            allow_adhoc: false,
            is_tty: false,
        };
        let rerr = install(&ops, Some(&cfg), &fake_bin, remote_opts).unwrap_err();
        assert!(rerr.to_string().contains("502"), "{rerr}");
    }

    #[test]
    fn install_remote_provisions_verified_temp_installer_for_clean_host() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 502, b"driver");
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();

        let live = installed_status(&bundle_sha256(&bundle).unwrap(), 502, "adhoc");
        let applied = AtomicBool::new(false);
        let runner = MockRunner::new(move |call| {
            if call.program == "/usr/bin/plutil" {
                return Ok(ok_reply(
                    r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":502}"#,
                ));
            }
            if call.program == "/usr/bin/tar" {
                return Ok(ok_reply(""));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh" {
                let cmd = call.args.last().map(String::as_str).unwrap_or("");
                if cmd == "id -u" {
                    return Ok(ok_reply("502\n"));
                }
                if cmd.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX") {
                    return Ok(ok_reply("/tmp/omnimic-driver.AbCdEf12\n"));
                }
                if cmd == REMOTE_SUDO_PROBE {
                    return Ok(ok_reply(REMOTE_SUDO_TOKEN));
                }
                if cmd.contains("apply-root") {
                    applied.store(true, Ordering::SeqCst);
                    return Ok(ok_reply(""));
                }
                if cmd.starts_with("rm -rf") {
                    return Ok(ok_reply(""));
                }
                if cmd.contains("driver status --json") {
                    return Ok(ok_reply(if applied.load(Ordering::SeqCst) {
                        &live
                    } else {
                        ABSENT_STATUS
                    }));
                }
            }
            panic!("unexpected call in remote install test: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();
        let opts = InstallOpts {
            bundle: Some(bundle),
            remote: Some("ska".into()),
            force: false,
            allow_adhoc: true,
            is_tty: false,
        };
        install(&ops, Some(&cfg), &fake_bin, opts).unwrap();

        let calls = runner.calls.lock().unwrap();
        let ssh_cmds: Vec<String> = calls
            .iter()
            .filter(|c| c.program == "/usr/bin/ssh")
            .filter_map(|c| c.args.last().cloned())
            .collect();
        // Verify exclusive mktemp dir (chmod 0700 + EXIT trap), SHA-256 + --version verification.
        assert!(ssh_cmds.iter().any(|c| {
            c.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX")
                && c.contains("chmod 0700")
                && c.contains("trap 'rm -rf \"$s\"' EXIT")
                && c.contains("shasum -a 256")
                && c.contains("--version")
        }));
        let apply = ssh_cmds
            .iter()
            .find(|c| c.contains("apply-root"))
            .expect("expected apply-root call");
        assert!(apply.contains("/tmp/omnimic-driver.AbCdEf12"), "{apply}");
        assert!(
            apply.contains("mktemp -d /tmp/omnimic-root.XXXXXX"),
            "{apply}"
        );
        assert!(apply.contains("shasum -a 256 -c -"), "{apply}");
        assert!(apply.contains("'--expected-uid' '502'"), "{apply}");
        assert!(apply.contains("'--allow-adhoc'"), "{apply}");
        assert!(
            !apply.contains(".local/bin/omnimic"),
            "must use verified temporary installer, not existing remote_bin: {apply}"
        );
    }

    #[test]
    fn verify_signing_policy_enforces_bundle_id_team_and_adhoc_flag() {
        assert!(verify_signing_policy(VALID_CODESIGN_DVV, false).is_ok());

        // Wrong bundle ID rejected even with valid team.
        let wrong_id = "Identifier=com.other.driver\n\
            Authority=Developer ID Application: Test Org (L766335HP7)\n\
            TeamIdentifier=L766335HP7\n";
        assert!(verify_signing_policy(wrong_id, true).is_err());

        // Wrong team ID rejected even with allow_adhoc.
        let wrong_team = "Identifier=com.omnihid.omnimic.driver\n\
            Authority=Developer ID Application: Other Org (OTHERTEAM1)\n\
            TeamIdentifier=OTHERTEAM1\n";
        assert!(verify_signing_policy(wrong_team, false).is_err());
        assert!(verify_signing_policy(wrong_team, true).is_err());

        // Ad-hoc rejected without allow_adhoc, accepted with allow_adhoc.
        let adhoc = "Identifier=com.omnihid.omnimic.driver\n\
            Signature=adhoc\n\
            TeamIdentifier=not set\n";
        assert!(verify_signing_policy(adhoc, false).is_err());
        assert!(verify_signing_policy(adhoc, true).is_ok());
    }

    #[test]
    fn stage_bundle_checked_rejects_symlinks_and_unexpected_files_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let cand = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"bin");
        // Add an unexpected file.
        fs::write(cand.join("Contents/extra.txt"), b"nope").unwrap();
        let err = stage_bundle_checked(&cand, &tmp.path().join("out1")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        fs::remove_file(cand.join("Contents/extra.txt")).unwrap();

        // Replace Contents/MacOS/OmniMic with a symlink.
        fs::remove_file(cand.join("Contents/MacOS/OmniMic")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", cand.join("Contents/MacOS/OmniMic")).unwrap();

        let runner = MockRunner::new(|call| panic!("should fail during staging: {call:?}"));
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let stage_dir = tmp.path().join("stage");
        let paths = ApplyPaths {
            hal_bundle: tmp.path().join("hal/OmniMic.driver"),
            backup_dir: tmp.path().join("backup"),
            stage_dir: stage_dir.clone(),
            lock_file: tmp.path().join("driver.lock"),
            require_root: false,
            verify_timeout: Duration::from_millis(50),
            verify_poll: Duration::from_millis(10),
            term_grace: Duration::from_millis(20),
        };
        let err =
            apply_root(&ops, &cand, 501, false, &paths, &|| Err("unused".into())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("symlink"), "{err}");
        // Staging directory must have been cleaned up on failure.
        let leftover: Vec<_> = fs::read_dir(&stage_dir).into_iter().flatten().collect();
        assert!(
            leftover.is_empty(),
            "expected stage dir cleanup, found {leftover:?}"
        );
    }

    #[test]
    fn apply_root_preserves_distinct_backups_and_reports_rollback_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = make_bundle(&tmp.path().join("hal"), "0.1.0", 501, b"v1");
        let cand_v2 = make_bundle(&tmp.path().join("c2"), "0.1.0", 501, b"v2");
        let cand_v3 = make_bundle(&tmp.path().join("c3"), "0.1.0", 501, b"v3");

        let daemon = FakeCoreaudiod::running();
        let runner = MockRunner::new(move |call| match call.program.as_str() {
            "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                Ok(ok_reply(VALID_CODESIGN_DVV))
            }
            "/usr/bin/plutil" if call.args.first().map(String::as_str) == Some("-convert") => Ok(
                ok_reply(r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#),
            ),
            "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
            "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
            _ => panic!("unexpected call: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = ApplyPaths {
            hal_bundle: installed.clone(),
            backup_dir: tmp.path().join("backup"),
            stage_dir: tmp.path().join("stage"),
            lock_file: tmp.path().join("driver.lock"),
            require_root: false,
            verify_timeout: TEST_VERIFY_TIMEOUT,
            verify_poll: Duration::from_millis(10),
            term_grace: Duration::from_millis(20),
        };
        let healthy = || {
            Ok(HalProbeResult {
                live: true,
                input_channels: 1,
                output_channels: 0,
                sample_rate: 48_000.0,
                driver_clients: 0,
                attached: false,
                session_id: 0,
                poisoned: false,
            })
        };

        // Install v2, then v3 -> both v1 and v2 backups must be preserved in distinct tx dirs.
        apply_root(&ops, &cand_v2, 501, false, &paths, &healthy).unwrap();
        thread::sleep(Duration::from_millis(2));
        apply_root(&ops, &cand_v3, 501, false, &paths, &healthy).unwrap();
        let backups: Vec<Vec<u8>> = fs::read_dir(&paths.backup_dir)
            .unwrap()
            .filter_map(|e| {
                fs::read(
                    e.unwrap()
                        .path()
                        .join("OmniMic.driver/Contents/MacOS/OmniMic"),
                )
                .ok()
            })
            .collect();
        assert!(backups.contains(&b"v1".to_vec()), "{backups:?}");
        assert!(backups.contains(&b"v2".to_vec()), "{backups:?}");

        // Now test rollback failure reporting when killall fails during rollback.
        let runner2 = MockRunner::new({
            let daemon = FakeCoreaudiod::running();
            let count = AtomicU32::new(0);
            move |call| match call.program.as_str() {
                "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                    Ok(ok_reply(VALID_CODESIGN_DVV))
                }
                "/usr/bin/plutil" if call.args.first().map(String::as_str) == Some("-convert") => {
                    Ok(ok_reply(
                        r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#,
                    ))
                }
                "/usr/bin/killall" if count.fetch_add(1, Ordering::SeqCst) > 0 => {
                    Ok(fail_reply(1, "rollback killall denied"))
                }
                "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
                "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
                _ => panic!("unexpected call: {call:?}"),
            }
        });
        let ops2 = Ops {
            runner: &runner2,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let err = apply_root(&ops2, &cand_v2, 501, false, &paths, &|| {
            Err("unhealthy".into())
        })
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("rollback failed"), "{msg}");
        assert!(msg.contains("rollback killall denied"), "{msg}");
        // Previous v3 bundle must still have been restored to HAL.
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"v3"
        );
    }

    #[test]
    fn apply_root_reports_rollback_verification_failure_when_restored_bundle_unhealthy() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = make_bundle(&tmp.path().join("hal"), "0.1.0", 501, b"old-driver");
        let candidate = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"new-driver");

        let daemon = FakeCoreaudiod::running();
        let runner = MockRunner::new(move |call| match call.program.as_str() {
            "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                Ok(ok_reply(VALID_CODESIGN_DVV))
            }
            "/usr/bin/plutil" if call.args.first().map(String::as_str) == Some("-convert") => Ok(
                ok_reply(r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#),
            ),
            "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
            "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
            _ => panic!("unexpected call: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = ApplyPaths {
            hal_bundle: installed.clone(),
            backup_dir: tmp.path().join("backup"),
            stage_dir: tmp.path().join("stage"),
            lock_file: tmp.path().join("driver.lock"),
            require_root: false,
            verify_timeout: TEST_VERIFY_TIMEOUT,
            verify_poll: Duration::from_millis(10),
            term_grace: Duration::from_millis(20),
        };

        // Both candidate AND restored previous bundle report unhealthy HAL after the restart.
        let err = apply_root(&ops, &candidate, 501, false, &paths, &|| {
            Ok(HalProbeResult {
                live: false,
                input_channels: 0,
                output_channels: 0,
                sample_rate: 0.0,
                driver_clients: 0,
                attached: false,
                session_id: 0,
                poisoned: false,
            })
        })
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("rollback verification failed"), "{msg}");
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"old-driver"
        );
    }

    #[test]
    fn apply_root_rejects_uid_mismatch_on_staged_plist() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = make_bundle(&tmp.path().join("hal"), "0.1.0", 502, b"old");
        let candidate = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"new");
        let stage_dir = tmp.path().join("stage");

        let runner = MockRunner::new(|call| match call.program.as_str() {
            "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                Ok(ok_reply(VALID_CODESIGN_DVV))
            }
            "/usr/bin/plutil" if call.args.first().map(String::as_str) == Some("-convert") => Ok(
                ok_reply(r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#),
            ),
            "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
            _ => panic!("should not restart coreaudiod on UID mismatch: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 502,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = ApplyPaths {
            hal_bundle: installed.clone(),
            backup_dir: tmp.path().join("backup"),
            stage_dir: stage_dir.clone(),
            lock_file: tmp.path().join("driver.lock"),
            require_root: false,
            verify_timeout: Duration::from_millis(50),
            verify_poll: Duration::from_millis(10),
            term_grace: Duration::from_millis(20),
        };
        let err = apply_root(&ops, &candidate, 502, false, &paths, &|| {
            Err("unused".into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("502"), "{err}");
        // Existing HAL bundle must remain untouched and staging cleaned up.
        assert_eq!(
            fs::read(installed.join("Contents/MacOS/OmniMic")).unwrap(),
            b"old"
        );
        let leftover: Vec<_> = fs::read_dir(&stage_dir).into_iter().flatten().collect();
        assert!(leftover.is_empty(), "{leftover:?}");
    }

    #[test]
    fn stage_and_hash_reject_symlinked_subdir_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Symlinked subdirectory (`Contents/MacOS` -> external dir).
        let ext_dir = tmp.path().join("ext_macos");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join("OmniMic"), b"escaped").unwrap();
        let sym_bundle = make_bundle(&tmp.path().join("sym"), "0.1.0", 501, b"ok");
        fs::remove_dir_all(sym_bundle.join("Contents/MacOS")).unwrap();
        std::os::unix::fs::symlink(&ext_dir, sym_bundle.join("Contents/MacOS")).unwrap();

        let err = stage_bundle_checked(&sym_bundle, &tmp.path().join("out_sym")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("symlink"), "{err}");

        let hash_err = bundle_sha256(&sym_bundle).unwrap_err();
        assert_eq!(hash_err.kind(), io::ErrorKind::InvalidInput);
        assert!(hash_err.to_string().contains("symlink"), "{hash_err}");

        // 2. FIFO at `Contents/MacOS/OmniMic` must be rejected immediately without blocking.
        let fifo_bundle = make_bundle(&tmp.path().join("fifo"), "0.1.0", 501, b"ok");
        let fifo_path = fifo_bundle.join("Contents/MacOS/OmniMic");
        fs::remove_file(&fifo_path).unwrap();
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let started = Instant::now();
        let err = stage_bundle_checked(&fifo_bundle, &tmp.path().join("out_fifo")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(started.elapsed() < Duration::from_secs(1));

        let started = Instant::now();
        let hash_err = bundle_sha256(&fifo_bundle).unwrap_err();
        assert_eq!(hash_err.kind(), io::ErrorKind::InvalidInput);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn uninstall_root_serializes_with_apply_root_on_driver_lock() {
        use std::sync::{Arc, mpsc};

        let tmp = tempfile::tempdir().unwrap();
        let installed = make_bundle(&tmp.path().join("hal"), "0.1.0", 501, b"v1");
        let candidate = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"v2");
        let lock_file = tmp.path().join("driver.lock");
        let backup_dir = tmp.path().join("backup");
        let stage_dir = tmp.path().join("stage");

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let apply_done = Arc::new(AtomicBool::new(false));
        let apply_done_bg = Arc::clone(&apply_done);
        let uninstall_saw_apply_done = Arc::new(AtomicBool::new(false));
        let uninstall_saw_bg = Arc::clone(&uninstall_saw_apply_done);

        let home_a = tmp.path().to_path_buf();
        let installed_a = installed.clone();
        let lock_a = lock_file.clone();
        let backup_a = backup_dir.clone();
        let stage_a = stage_dir.clone();
        let apply_thread = thread::spawn(move || {
            let daemon = FakeCoreaudiod::running();
            let runner = MockRunner::new(move |call| match call.program.as_str() {
                "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                    Ok(ok_reply(VALID_CODESIGN_DVV))
                }
                "/usr/bin/plutil" if call.args.first().map(String::as_str) == Some("-convert") => {
                    Ok(ok_reply(
                        r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":501}"#,
                    ))
                }
                "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
                "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
                _ => panic!("unexpected call: {call:?}"),
            });
            let layout = Layout {
                home: home_a,
                uid: 501,
            };
            let say = |_: &str| {};
            let ops = Ops {
                runner: &runner,
                layout: &layout,
                timing: Timing::default(),
                say: &say,
            };
            let paths = ApplyPaths {
                hal_bundle: installed_a,
                backup_dir: backup_a,
                stage_dir: stage_a,
                lock_file: lock_a,
                require_root: false,
                verify_timeout: Duration::from_secs(2),
                verify_poll: Duration::from_millis(10),
                term_grace: Duration::from_millis(20),
            };
            apply_root(&ops, &candidate, 501, false, &paths, &|| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Ok(HalProbeResult {
                    live: true,
                    input_channels: 1,
                    output_channels: 0,
                    sample_rate: 48_000.0,
                    driver_clients: 0,
                    attached: false,
                    session_id: 0,
                    poisoned: false,
                })
            })
            .unwrap();
            apply_done_bg.store(true, Ordering::SeqCst);
        });

        // Wait until `apply_root` holds DRIVER_LOCK inside its verification probe.
        entered_rx.recv().unwrap();

        let home_u = tmp.path().to_path_buf();
        let installed_u = installed.clone();
        let lock_u = lock_file.clone();
        let uninstall_thread = thread::spawn(move || {
            let daemon = FakeCoreaudiod::running();
            let runner = MockRunner::new(move |call| match call.program.as_str() {
                "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
                _ => panic!("unexpected call in uninstall_root: {call:?}"),
            });
            let layout = Layout {
                home: home_u,
                uid: 501,
            };
            let say = |_: &str| {};
            let ops = Ops {
                runner: &runner,
                layout: &layout,
                timing: Timing::default(),
                say: &say,
            };
            let paths = ApplyPaths {
                hal_bundle: installed_u,
                backup_dir,
                stage_dir,
                lock_file: lock_u,
                require_root: false,
                verify_timeout: Duration::from_secs(2),
                verify_poll: Duration::from_millis(10),
                term_grace: Duration::from_millis(20),
            };
            uninstall_root(&ops, &paths, &|| {
                uninstall_saw_bg.store(apply_done.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok(HalProbeResult {
                    live: false,
                    input_channels: 0,
                    output_channels: 0,
                    sample_rate: 0.0,
                    driver_clients: 0,
                    attached: false,
                    session_id: 0,
                    poisoned: false,
                })
            })
            .unwrap();
        });

        // Give `uninstall_root` time to contend on DRIVER_LOCK; bundle must NOT be removed yet.
        thread::sleep(Duration::from_millis(80));
        assert!(
            installed.exists(),
            "uninstall_root must block on DRIVER_LOCK while apply_root holds it"
        );

        // Release `apply_root`; `uninstall_root` then acquires DRIVER_LOCK and completes.
        release_tx.send(()).unwrap();
        apply_thread.join().unwrap();
        uninstall_thread.join().unwrap();
        assert!(uninstall_saw_apply_done.load(Ordering::SeqCst));
        assert!(!installed.exists());

        // Also verify `uninstall` routes both local and remote through `uninstall-root`.
        let fake_installed = make_bundle(&tmp.path().join("hal2"), "0.1.0", 501, b"v1");
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();
        let runner_cli = MockRunner::new(|call| {
            if call.program == "/usr/bin/sudo" || call.program == "/usr/bin/tar" {
                return Ok(ok_reply(""));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh" {
                let cmd = call.args.last().map(String::as_str).unwrap_or("");
                if cmd.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX") {
                    return Ok(ok_reply("/tmp/omnimic-driver.UnInst01\n"));
                }
                if cmd == REMOTE_SUDO_PROBE {
                    return Ok(ok_reply(REMOTE_SUDO_TOKEN));
                }
                if cmd.contains("driver status --json") {
                    return Ok(ok_reply(ABSENT_STATUS));
                }
                return Ok(ok_reply(""));
            }
            panic!("unexpected call: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner_cli,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        uninstall_local(&ops, &fake_bin, &fake_installed, false).unwrap();
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();
        uninstall(&ops, Some(&cfg), &fake_bin, Some("ska"), false).unwrap();
        let calls = runner_cli.calls.lock().unwrap();
        assert!(calls.iter().any(|c| {
            c.program == "/usr/bin/sudo" && c.args.iter().any(|a| a == "uninstall-root")
        }));
        assert!(calls.iter().any(|c| {
            c.program == "/usr/bin/ssh"
                && c.args.last().is_some_and(|a| {
                    a.contains("'driver' 'uninstall-root'")
                        && a.contains("mktemp -d /tmp/omnimic-root.XXXXXX")
                        && a.contains("shasum -a 256 -c -")
                })
        }));
    }

    #[test]
    fn idempotent_match_enforces_signing_policy_for_identical_code_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"identical-code");
        let installed = make_bundle(&tmp.path().join("hal"), "0.1.0", 501, b"identical-code");
        let adhoc_dvv = "Identifier=com.omnihid.omnimic.driver\n\
            Signature=adhoc\n\
            TeamIdentifier=not set\n";

        let invoked_apply = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let invoked_bg = std::sync::Arc::clone(&invoked_apply);
        let runner = MockRunner::new(move |call| {
            if call.program == "/usr/bin/codesign" {
                if call.args.first().map(String::as_str) == Some("--verify") {
                    return Ok(ok_reply(""));
                }
                if call.args.first().map(String::as_str) == Some("-dvv") {
                    return Ok(ok_reply(adhoc_dvv));
                }
            }
            if call.program == "/usr/bin/sudo" {
                if call.args.iter().any(|a| a == "apply-root") {
                    invoked_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                return Ok(ok_reply(""));
            }
            panic!("unexpected call: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let healthy = HalProbeResult {
            live: true,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        };

        // 1. Installed is ad-hoc, caller requests allow_adhoc=true -> idempotent skip.
        install_local(
            &ops,
            Path::new("/bin/omnimic"),
            &InstallOpts {
                bundle: Some(candidate.clone()),
                remote: None,
                force: false,
                allow_adhoc: true,
                is_tty: false,
            },
            &installed,
            Ok(healthy.clone()),
        )
        .unwrap();
        assert!(!invoked_apply.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Installed is ad-hoc, caller requests allow_adhoc=false (Developer ID required)
        //    -> MUST NOT skip; must invoke apply-root to replace ad-hoc install.
        install_local(
            &ops,
            Path::new("/bin/omnimic"),
            &InstallOpts {
                bundle: Some(candidate),
                remote: None,
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
            &installed,
            Ok(healthy),
        )
        .unwrap();
        assert!(invoked_apply.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn install_remote_idempotent_bundle_skips_headless_sudo_and_second_probe_uses_persistent_retry()
    {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 502, b"driver");
        let sha = bundle_sha256(&bundle).unwrap();
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();

        // Part A: Read-only idempotency match with `--bundle` must succeed WITHOUT calling sudo.
        let status_match = json!({
            "installed": true,
            "hal_healthy": true,
            "poisoned": false,
            "sha256": sha,
            "producer_uid": 502,
            "signing": "developer_id",
            "signing_verified": true,
        })
        .to_string();
        let runner_a = MockRunner::new(move |call| {
            if call.program == "/usr/bin/plutil" {
                return Ok(ok_reply(
                    r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":502}"#,
                ));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh" {
                let cmd = call.args.last().map(String::as_str).unwrap_or("");
                if cmd == "id -u" {
                    return Ok(ok_reply("502\n"));
                }
                if cmd.contains("driver status --json") {
                    return Ok(ok_reply(&status_match));
                }
            }
            panic!("idempotent remote install must not probe sudo or upload: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops_a = Ops {
            runner: &runner_a,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        install(
            &ops_a,
            Some(&cfg),
            &fake_bin,
            InstallOpts {
                bundle: Some(bundle.clone()),
                remote: Some("ska".into()),
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
        )
        .unwrap();

        // Part B: First sudo probe succeeds, second sudo probe (after upload) expires ->
        // error must return the persistent `driver install --remote 'ska'` command, NEVER `/tmp/omnimic-driver.`.
        let sudo_probes = std::sync::atomic::AtomicUsize::new(0);
        let runner_b = MockRunner::new(move |call| {
            if call.program == "/usr/bin/plutil" {
                return Ok(ok_reply(
                    r#"{"CFBundleShortVersionString":"0.1.0","OmniMicProducerUID":502}"#,
                ));
            }
            if call.program == "/usr/bin/tar" {
                return Ok(ok_reply(""));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh" {
                let cmd = call.args.last().map(String::as_str).unwrap_or("");
                if cmd == "id -u" {
                    return Ok(ok_reply("502\n"));
                }
                if cmd.contains("driver status --json") {
                    return Ok(ok_reply(r#"{"installed":false,"hal_healthy":false}"#));
                }
                if cmd == REMOTE_SUDO_PROBE {
                    if sudo_probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        return Ok(ok_reply(REMOTE_SUDO_TOKEN));
                    }
                    return Ok(fail_reply(1, "sudo: a password is required"));
                }
                if cmd.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX") {
                    return Ok(ok_reply("/tmp/omnimic-driver.XyZ12345\n"));
                }
                if cmd.starts_with("rm -rf") {
                    return Ok(ok_reply(""));
                }
            }
            panic!("unexpected call in second-probe expiry test: {call:?}");
        });
        let ops_b = Ops {
            runner: &runner_b,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let err = install(
            &ops_b,
            Some(&cfg),
            &fake_bin,
            InstallOpts {
                bundle: Some(bundle),
                remote: Some("ska".into()),
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("driver install --remote 'ska'"), "{msg}");
        assert!(
            !msg.contains("/tmp/omnimic-driver."),
            "retry command must never reference cleaned-up temp dir: {msg}"
        );
    }

    #[test]
    fn verified_root_exec_rejects_replacement_after_upload_before_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let staged_bin = tmp.path().join("omnimic");
        let marker = tmp.path().join("executed.marker");

        let legit = format!(
            "#!/bin/sh\nprintf 'LEGIT %s umask=%s' \"$*\" \"$(umask)\" > {}\n",
            quote(utf8(&marker).unwrap())
        );
        fs::write(&staged_bin, legit.as_bytes()).unwrap();
        fs::set_permissions(&staged_bin, Permissions::from_mode(0o755)).unwrap();
        let expected_sha = sha256_hex(legit.as_bytes());
        let expected_size = legit.len() as u64;

        let cmd = build_verified_root_exec_cmd(
            utf8(&staged_bin).unwrap(),
            &expected_sha,
            expected_size,
            &["driver", "apply-root"],
        );

        // 1. Simulate unprivileged replacement with same-length tampered bytes AFTER upload.
        let mut tampered = legit.clone().into_bytes();
        let idx = legit.find("LEGIT").unwrap();
        tampered[idx..idx + 5].copy_from_slice(b"EVIL!");
        assert_eq!(tampered.len() as u64, expected_size);
        fs::write(&staged_bin, &tampered).unwrap();
        fs::set_permissions(&staged_bin, Permissions::from_mode(0o755)).unwrap();

        let status = Command::new("/bin/sh").args(["-c", &cmd]).status().unwrap();
        assert!(
            !status.success(),
            "root-side shasum check must reject tampered binary"
        );
        assert!(
            !marker.exists(),
            "tampered binary must NEVER execute when root-side digest check fails"
        );

        // 2. Oversized / wrong-size replacement must fail the bounded Perl size check.
        let mut oversized = legit.clone().into_bytes();
        oversized.extend_from_slice(b"#extra-bytes-exceeding-expected-size\n");
        fs::write(&staged_bin, &oversized).unwrap();
        fs::set_permissions(&staged_bin, Permissions::from_mode(0o755)).unwrap();
        let status = Command::new("/bin/sh").args(["-c", &cmd]).status().unwrap();
        assert!(
            !status.success(),
            "root wrapper must reject oversized/wrong-size replacement"
        );
        assert!(!marker.exists());

        // 3. Symlink replacement pointing to an identical legit copy must be rejected by O_NOFOLLOW.
        let target_copy = tmp.path().join("real-omnimic");
        fs::write(&target_copy, legit.as_bytes()).unwrap();
        fs::set_permissions(&target_copy, Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(&staged_bin).unwrap();
        std::os::unix::fs::symlink(&target_copy, &staged_bin).unwrap();
        let status = Command::new("/bin/sh").args(["-c", &cmd]).status().unwrap();
        assert!(
            !status.success(),
            "root wrapper must reject symlinked staged binary via O_NOFOLLOW"
        );
        assert!(!marker.exists());

        // 4. FIFO replacement must fail immediately without blocking (O_NONBLOCK + -f $in).
        fs::remove_file(&staged_bin).unwrap();
        let c_fifo = CString::new(staged_bin.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let started = Instant::now();
        let status = Command::new("/bin/sh").args(["-c", &cmd]).status().unwrap();
        assert!(
            !status.success(),
            "root wrapper must reject FIFO staged binary"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO rejection must not block"
        );
        assert!(!marker.exists());

        // 5. Restoring the original verified bytes allows execution with restored umask 022.
        fs::remove_file(&staged_bin).unwrap();
        fs::write(&staged_bin, legit.as_bytes()).unwrap();
        fs::set_permissions(&staged_bin, Permissions::from_mode(0o755)).unwrap();
        let ok_status = Command::new("/bin/sh").args(["-c", &cmd]).status().unwrap();
        assert!(ok_status.success());
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            "LEGIT driver apply-root umask=0022"
        );
    }

    #[test]
    fn install_then_uninstall_remote_on_clean_host_without_remote_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 502, b"driver");
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"clean-host-installer").unwrap();

        let live = installed_status(&bundle_sha256(&bundle).unwrap(), 502, "developer_id");
        let applied = AtomicBool::new(false);
        let runner = MockRunner::new(move |call| {
            if call.program == "/usr/bin/tar" {
                return Ok(ok_reply(""));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh" {
                let cmd = call.args.last().map(String::as_str).unwrap_or("");
                if cmd == "id -u" {
                    return Ok(ok_reply("502\n"));
                }
                if cmd.contains(".local/bin/omnimic") {
                    // Clean host has no persistent remote_bin installed.
                    return Ok(fail_reply(127, "omnimic: command not found"));
                }
                if cmd.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX") {
                    return Ok(ok_reply("/tmp/omnimic-driver.Clean001\n"));
                }
                if cmd.contains("driver status --json") {
                    return Ok(ok_reply(if applied.load(Ordering::SeqCst) {
                        &live
                    } else {
                        ABSENT_STATUS
                    }));
                }
                if cmd == REMOTE_SUDO_PROBE {
                    return Ok(ok_reply(REMOTE_SUDO_TOKEN));
                }
                if cmd.starts_with("sudo -n /bin/sh -c") {
                    applied.store(cmd.contains("'apply-root'"), Ordering::SeqCst);
                    return Ok(ok_reply(""));
                }
                if cmd.starts_with("rm -rf") {
                    return Ok(ok_reply(""));
                }
            }
            panic!("unexpected call on clean host install/uninstall: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();

        install(
            &ops,
            Some(&cfg),
            &fake_bin,
            InstallOpts {
                bundle: Some(bundle),
                remote: Some("ska".into()),
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
        )
        .unwrap();
        uninstall(&ops, Some(&cfg), &fake_bin, Some("ska"), false).unwrap();

        let calls = runner.calls.lock().unwrap();
        let ssh_cmds: Vec<String> = calls
            .iter()
            .filter(|c| c.program == "/usr/bin/ssh")
            .filter_map(|c| c.args.last().cloned())
            .collect();
        assert!(ssh_cmds.iter().any(|c| {
            c.starts_with("sudo -n /bin/sh -c")
                && c.contains("mktemp -d /tmp/omnimic-root.XXXXXX")
                && c.contains("shasum -a 256 -c -")
                && c.contains("'driver' 'apply-root'")
        }));
        let uninstall_sudo = ssh_cmds
            .iter()
            .find(|c| c.contains("'driver' 'uninstall-root'"))
            .expect("expected verified root-exec uninstall-root");
        assert!(
            uninstall_sudo.starts_with("sudo -n /bin/sh -c"),
            "{uninstall_sudo}"
        );
        assert!(
            uninstall_sudo.contains("mktemp -d /tmp/omnimic-root.XXXXXX"),
            "{uninstall_sudo}"
        );
        assert!(
            uninstall_sudo.contains("shasum -a 256 -c -"),
            "{uninstall_sudo}"
        );
        assert!(
            !uninstall_sudo.contains(".local/bin/omnimic"),
            "clean-host uninstall must not rely on persistent remote_bin: {uninstall_sudo}"
        );
    }

    #[test]
    fn install_entry_points_reject_fifo_and_oversized_files_without_plutil() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();

        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/plutil" {
                panic!("plutil must NEVER be invoked on raw untrusted candidate path: {call:?}");
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh"
                && call.args.last().map(String::as_str) == Some("id -u")
            {
                return Ok(ok_reply("502\n"));
            }
            panic!("unexpected call in FIFO/oversized install test: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };

        // 1. FIFO at Contents/Info.plist must fail fast without blocking in both local and remote install.
        let fifo_plist_bundle = make_bundle(&tmp.path().join("fifo_plist"), "0.1.0", 501, b"ok");
        let plist_path = fifo_plist_bundle.join("Contents/Info.plist");
        fs::remove_file(&plist_path).unwrap();
        let c_plist = CString::new(plist_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_plist` is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(c_plist.as_ptr(), 0o600) }, 0);

        let started = Instant::now();
        let err = install_local(
            &ops,
            &fake_bin,
            &InstallOpts {
                bundle: Some(fifo_plist_bundle.clone()),
                remote: None,
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
            &tmp.path().join("hal/OmniMic.driver"),
            Err("not live".into()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(started.elapsed() < Duration::from_secs(1));

        let started = Instant::now();
        let rerr = install(
            &ops,
            Some(&cfg),
            &fake_bin,
            InstallOpts {
                bundle: Some(fifo_plist_bundle),
                remote: Some("ska".into()),
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
        )
        .unwrap_err();
        assert!(rerr.to_string().contains("non-regular file"), "{rerr}");
        assert!(started.elapsed() < Duration::from_secs(1));

        // 2. Oversized sparse file (> MAX_BUNDLE_FILE_BYTES) rejected before reading into RAM.
        let big_bundle = make_bundle(&tmp.path().join("big"), "0.1.0", 501, b"ok");
        let big_bin = big_bundle.join("Contents/MacOS/OmniMic");
        File::create(&big_bin)
            .unwrap()
            .set_len(MAX_BUNDLE_FILE_BYTES + 1)
            .unwrap();

        let err = install_local(
            &ops,
            &fake_bin,
            &InstallOpts {
                bundle: Some(big_bundle.clone()),
                remote: None,
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
            &tmp.path().join("hal/OmniMic.driver"),
            Err("not live".into()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds"), "{err}");

        let rerr = install(
            &ops,
            Some(&cfg),
            &fake_bin,
            InstallOpts {
                bundle: Some(big_bundle),
                remote: Some("ska".into()),
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
        )
        .unwrap_err();
        assert!(rerr.to_string().contains("exceeds"), "{rerr}");
    }

    #[test]
    fn idempotent_match_rejects_mismatched_producer_uid() {
        let status = json!({
            "installed": true,
            "hal_healthy": true,
            "poisoned": false,
            "sha256": "deadbeef",
            "producer_uid": 501,
            "signing": "developer_id",
            "signing_verified": true,
        });
        assert!(is_idempotent_match(&status, "deadbeef", 501, false));
        assert!(!is_idempotent_match(&status, "deadbeef", 502, false));

        // Missing producer_uid must also be rejected.
        let missing_uid = json!({
            "installed": true,
            "hal_healthy": true,
            "poisoned": false,
            "sha256": "deadbeef",
            "signing": "developer_id",
            "signing_verified": true,
        });
        assert!(!is_idempotent_match(&missing_uid, "deadbeef", 501, false));
    }

    #[test]
    fn idempotent_match_rejects_legacy_json_missing_signing_verified() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 502, b"driver");
        let sha = bundle_sha256(&bundle).unwrap();
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();

        // Legacy remote CLI JSON omits `signing_verified`; `#[serde(default)]` must default
        // it to `false` so `is_idempotent_match` never skips install.
        let legacy_status = json!({
            "installed": true,
            "hal_healthy": true,
            "poisoned": false,
            "sha256": sha,
            "producer_uid": 502,
            "signing": "developer_id",
        });
        assert!(!is_idempotent_match(&legacy_status, &sha, 502, false));
        assert!(!is_idempotent_match(&legacy_status, &sha, 502, true));

        let legacy_json = legacy_status.to_string();
        let live = installed_status(&sha, 502, "developer_id");
        let applied = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let applied_bg = std::sync::Arc::clone(&applied);
        let runner = MockRunner::new(move |call| {
            if call.program == "/usr/bin/tar" {
                return Ok(ok_reply(""));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            if call.program == "/usr/bin/ssh" {
                let cmd = call.args.last().map(String::as_str).unwrap_or("");
                if cmd == "id -u" {
                    return Ok(ok_reply("502\n"));
                }
                if cmd.contains("driver status --json") {
                    return Ok(ok_reply(if applied_bg.load(Ordering::SeqCst) {
                        &live
                    } else {
                        &legacy_json
                    }));
                }
                if cmd == REMOTE_SUDO_PROBE {
                    return Ok(ok_reply(REMOTE_SUDO_TOKEN));
                }
                if cmd.starts_with("rm -rf") {
                    return Ok(ok_reply(""));
                }
                if cmd.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX") {
                    return Ok(ok_reply("/tmp/omnimic-driver.LegacY01\n"));
                }
                if cmd.contains("apply-root") {
                    applied_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(ok_reply(""));
                }
            }
            panic!("unexpected call in legacy-JSON idempotency test: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        install(
            &ops,
            Some(&cfg),
            &fake_bin,
            InstallOpts {
                bundle: Some(bundle),
                remote: Some("ska".into()),
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
        )
        .unwrap();
        assert!(
            applied.load(std::sync::atomic::Ordering::SeqCst),
            "legacy remote status without signing_verified must NOT skip install"
        );
    }

    #[test]
    fn parse_info_plist_supports_binary_plist_and_rejects_whitespace_padded_key() {
        let tmp = tempfile::tempdir().unwrap();

        // (a) Binary plist converted via `plutil -convert binary1` must parse identically.
        let bundle = make_bundle(&tmp.path().join("bin_plist"), "0.2.3", 507, b"driver");
        let plist_path = bundle.join("Contents/Info.plist");
        let status = Command::new("/usr/bin/plutil")
            .args(["-convert", "binary1", utf8(&plist_path).unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
        let raw = fs::read(&plist_path).unwrap();
        assert!(
            raw.starts_with(b"bplist00"),
            "expected binary plist header, got {:?}",
            &raw[..raw.len().min(8)]
        );
        let snap = read_bounded_bundle_snapshot(&bundle).unwrap();
        assert_eq!(snap.version.as_deref(), Some("0.2.3"));
        assert_eq!(snap.producer_uid, Some(507));

        // (b) Whitespace-padded key `" OmniMicProducerUID "` must NOT be conflated with
        //     exact `"OmniMicProducerUID"`.
        let padded_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleShortVersionString</key>
    <string>0.2.3</string>
    <key> OmniMicProducerUID </key>
    <integer>507</integer>
</dict>
</plist>"#;
        let (ver, uid) = parse_info_plist_fields(padded_xml.as_bytes()).unwrap();
        assert_eq!(ver.as_deref(), Some("0.2.3"));
        assert_eq!(
            uid, None,
            "whitespace-padded key must not match OmniMicProducerUID"
        );

        // (c) Integer outside 0..=u32::MAX must be rejected.
        let overflow_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>OmniMicProducerUID</key>
    <integer>4294967296</integer>
</dict>
</plist>"#;
        let (_, uid_overflow) = parse_info_plist_fields(overflow_xml.as_bytes()).unwrap();
        assert_eq!(uid_overflow, None);

        // (d) Corrupt plist must return an error rather than silently yielding (None, None).
        let err = parse_info_plist_fields(b"not a valid plist at all").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// Build a compact `bplist00` containing a DAG of shared nested arrays of depth `depth`
    /// (2^depth expanded leaves from ~250 bytes on disk), placed either under an unrelated
    /// key (`under_uid = false`) or directly under `OmniMicProducerUID` (`under_uid = true`).
    fn build_shared_object_bplist(depth: usize, under_uid: bool) -> Vec<u8> {
        fn encode_str(s: &str) -> Vec<u8> {
            let b = s.as_bytes();
            let mut out = Vec::new();
            if b.len() < 15 {
                out.push(0x50 | (b.len() as u8));
            } else {
                out.push(0x5F);
                out.push(0x10);
                out.push(b.len() as u8);
            }
            out.extend_from_slice(b);
            out
        }
        fn encode_u16_int(v: u16) -> Vec<u8> {
            let mut out = vec![0x11];
            out.extend_from_slice(&v.to_be_bytes());
            out
        }
        fn encode_array(refs: &[u8]) -> Vec<u8> {
            assert!(refs.len() < 15);
            let mut out = vec![0xA0 | (refs.len() as u8)];
            out.extend_from_slice(refs);
            out
        }
        fn encode_dict(pairs: &[(u8, u8)]) -> Vec<u8> {
            assert!(pairs.len() < 15);
            let mut out = vec![0xD0 | (pairs.len() as u8)];
            for &(k, _) in pairs {
                out.push(k);
            }
            for &(_, v) in pairs {
                out.push(v);
            }
            out
        }

        let mut objs: Vec<Vec<u8>> = Vec::new();
        let root = if under_uid {
            encode_dict(&[(1, 6), (2, 3)])
        } else {
            encode_dict(&[(1, 4), (2, 3), (5, 6)])
        };
        objs.push(root); // 0
        objs.push(encode_str("OmniMicProducerUID")); // 1
        objs.push(encode_str("CFBundleShortVersionString")); // 2
        objs.push(encode_str("0.2.3")); // 3
        objs.push(encode_u16_int(507)); // 4
        objs.push(encode_str("SharedBlob")); // 5
        for i in 0..depth {
            let nxt = (6 + i + 1) as u8;
            objs.push(encode_array(&[nxt, nxt])); // 6 + i
        }
        objs.push(encode_str(&"A".repeat(64))); // 6 + depth

        let mut out = b"bplist00".to_vec();
        let mut offsets: Vec<u16> = Vec::with_capacity(objs.len());
        for obj in &objs {
            offsets.push(u16::try_from(out.len()).expect("offset fits in u16"));
            out.extend_from_slice(obj);
        }
        let offset_table_offset = out.len() as u64;
        for off in offsets {
            out.extend_from_slice(&off.to_be_bytes());
        }
        // 32-byte trailer: 6 unused, offset_int_size=2, object_ref_size=1, num_objects, top=0, table_off.
        out.extend_from_slice(&[0u8; 6]);
        out.push(2);
        out.push(1);
        out.extend_from_slice(&(objs.len() as u64).to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&offset_table_offset.to_be_bytes());
        out
    }

    #[test]
    fn parse_info_plist_allows_unrelated_data_and_date_keys() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleShortVersionString</key>
    <string>0.4.1 &amp; rc1</string>
    <key>OmniMicProducerUID</key>
    <integer>503</integer>
    <key>BuildTimestamp</key>
    <date>2026-01-15T12:34:56Z</date>
    <key>OpaqueBlob</key>
    <data>AQIDBAUGBwg=</data>
</dict>
</plist>"#;
        let (ver, uid) = parse_info_plist_fields(xml.as_bytes()).unwrap();
        assert_eq!(ver.as_deref(), Some("0.4.1 & rc1"));
        assert_eq!(uid, Some(503));
    }

    #[test]
    fn parse_info_plist_handles_shared_object_bplist_with_bounded_output() {
        // (a) Shared nested objects in an unrelated key must succeed with bounded output.
        let benign = build_shared_object_bplist(10, false);
        assert!(benign.len() < 512, "bplist should be compact on disk");
        let (ver, uid) = parse_info_plist_fields(&benign).unwrap();
        assert_eq!(ver.as_deref(), Some("0.2.3"));
        assert_eq!(uid, Some(507));

        // (b) Deep shared nested collection (2^24 leaves => >1 GiB if serialized) directly
        //     under OmniMicProducerUID must be rejected immediately by `plutil -type` as a
        //     non-integer type WITHOUT ever invoking `-extract` / serializing the collection.
        let bomb = build_shared_object_bplist(24, true);
        assert!(bomb.len() < 512, "bplist should be compact on disk");
        let err = parse_info_plist_fields(&bomb).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let msg = err.to_string();
        assert!(
            msg.contains("has type 'array'") && msg.contains("expected 'integer'"),
            "expected -type rejection before extraction, got: {msg}"
        );
    }

    #[test]
    fn local_status_preserves_sha256_and_surfaces_bundle_error_on_bad_plist() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("bad_plist"), "0.1.0", 501, b"driver-bin");
        fs::write(bundle.join("Contents/Info.plist"), b"not a valid plist").unwrap();

        let runner = MockRunner::new(|call| {
            if call.program == "/usr/bin/codesign" {
                return Ok(ok_reply(VALID_CODESIGN_DVV));
            }
            panic!("unexpected call: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let hal = Ok(HalProbeResult {
            live: true,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        });

        let status = local_status(&ops, &bundle, hal);
        assert_eq!(status["installed"], true);
        let sha = status["sha256"]
            .as_str()
            .expect("sha256 must be preserved when plist decoding fails");
        assert_eq!(sha.len(), 64);
        assert!(status["version"].is_null());
        assert!(status["producer_uid"].is_null());
        let bundle_err = status["bundle_error"]
            .as_str()
            .expect("bundle_error must be present in JSON");
        assert!(bundle_err.contains("invalid Info.plist"), "{bundle_err}");

        let pretty = format_status(&status, false);
        assert!(
            pretty.contains(&sha[..12]),
            "pretty missing sha256: {pretty}"
        );
        assert!(
            pretty.contains("bundle_error="),
            "pretty missing bundle_error: {pretty}"
        );
        assert!(
            !is_idempotent_match(&status, sha, 501, false),
            "bundle_error must prevent idempotent skip"
        );
    }

    #[test]
    fn snapshot_caps_info_plist_at_1_mib_separately_from_executable() {
        let tmp = tempfile::tempdir().unwrap();

        // (a) Info.plist > 1 MiB must be rejected before reading into RAM.
        let big_plist_bundle = make_bundle(&tmp.path().join("big_plist"), "0.1.0", 501, b"ok");
        File::create(big_plist_bundle.join("Contents/Info.plist"))
            .unwrap()
            .set_len(MAX_INFO_PLIST_BYTES + 1)
            .unwrap();
        let err = read_bounded_bundle_snapshot(&big_plist_bundle).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds"), "{err}");

        // (b) Executable > 1 MiB (but <= 64 MiB) must still succeed.
        let big_exec_bundle = make_bundle(
            &tmp.path().join("big_exec"),
            "0.1.0",
            501,
            &vec![0u8; (MAX_INFO_PLIST_BYTES as usize) + 1024],
        );
        let snap = read_bounded_bundle_snapshot(&big_exec_bundle).unwrap();
        assert_eq!(snap.version.as_deref(), Some("0.1.0"));
        assert_eq!(snap.producer_uid, Some(501));
    }

    #[test]
    fn inspect_bundle_signing_rejects_failing_strict_verify_despite_matching_dvv() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"identical-code");
        let installed = make_bundle(&tmp.path().join("hal"), "0.1.0", 501, b"identical-code");

        let invoked_apply = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let invoked_bg = std::sync::Arc::clone(&invoked_apply);
        let runner = MockRunner::new(move |call| {
            if call.program == "/usr/bin/codesign" {
                if call.args.first().map(String::as_str) == Some("--verify") {
                    return Ok(fail_reply(1, "a sealed resource is missing or invalid"));
                }
                if call.args.first().map(String::as_str) == Some("-dvv") {
                    return Ok(ok_reply(VALID_CODESIGN_DVV));
                }
            }
            if call.program == "/usr/bin/sudo" {
                if call.args.iter().any(|a| a == "apply-root") {
                    invoked_bg.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                return Ok(ok_reply(""));
            }
            panic!("unexpected call: {call:?}");
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let healthy = HalProbeResult {
            live: true,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        };

        assert_eq!(
            inspect_bundle_signing(&ops, &installed),
            (Some("invalid"), false)
        );
        install_local(
            &ops,
            Path::new("/bin/omnimic"),
            &InstallOpts {
                bundle: Some(candidate),
                remote: None,
                force: false,
                allow_adhoc: false,
                is_tty: false,
            },
            &installed,
            Ok(healthy),
        )
        .unwrap();
        assert!(
            invoked_apply.load(std::sync::atomic::Ordering::SeqCst),
            "failing codesign --verify must prevent idempotent skip"
        );
    }

    #[test]
    fn probe_hal_and_uninstall_root_distinguish_hal_errors_from_absence() {
        use crate::audio::{
            backend::{
                BackendError, DeviceId, DeviceInfo, MicAuthorization, OpenError, RingDriverStatus,
            },
            capture::CaptureIo,
            playback::PlaybackIo,
        };

        struct StubHal {
            devices: Result<Vec<DeviceInfo>, BackendError>,
        }
        impl AudioBackend for StubHal {
            type Capture = ();
            type Playback = ();
            fn list_devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
                self.devices.clone()
            }
            fn default_input(&self) -> Result<Option<DeviceId>, BackendError> {
                Ok(None)
            }
            fn device_by_uid(&self, _uid: &str) -> Result<Option<DeviceId>, BackendError> {
                Ok(None)
            }
            fn mic_authorization(&self) -> MicAuthorization {
                MicAuthorization::Authorized
            }
            fn check_format(&self, _id: DeviceId, _dir: Direction) -> Result<(), BackendError> {
                Ok(())
            }
            fn set_nominal_rate(&self, _id: DeviceId, _hz: f64) -> Result<(), BackendError> {
                Ok(())
            }
            fn open_capture(
                &mut self,
                _id: DeviceId,
                io: Box<CaptureIo>,
            ) -> Result<(), OpenError<CaptureIo>> {
                Err((BackendError::Os(-1), io))
            }
            fn close_capture(&mut self, _stream: ()) -> Box<CaptureIo> {
                unreachable!()
            }
            fn open_playback(
                &mut self,
                _id: DeviceId,
                io: Box<PlaybackIo>,
            ) -> Result<(), OpenError<PlaybackIo>> {
                Err((BackendError::Os(-1), io))
            }
            fn close_playback(&mut self, _stream: ()) -> Box<PlaybackIo> {
                unreachable!()
            }
            fn take_events(&self) -> u32 {
                0
            }
            fn rebuild_listeners(&mut self) -> Result<(), BackendError> {
                Ok(())
            }
        }
        impl RingDriverBridge for StubHal {
            fn attach_ring(&self, _id: DeviceId, _shm_name: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn driver_status(&self, _id: DeviceId) -> Result<RingDriverStatus, BackendError> {
                Ok(RingDriverStatus {
                    session_id: 0,
                    closes: 0,
                    reopens: 0,
                    version: 1,
                    poisoned: false,
                    client_count: 0,
                    attached: false,
                })
            }
        }

        // 1. HAL enumeration error MUST return Err(...), never Ok(live: false).
        let err_hal = StubHal {
            devices: Err(BackendError::Os(-50)),
        };
        let err = probe_hal_with(&err_hal).unwrap_err();
        assert!(err.contains("CoreAudio status -50"), "{err}");

        // 2. Empty device list confirms absence (Ok(live: false)).
        let empty_hal = StubHal {
            devices: Ok(Vec::new()),
        };
        let absent = probe_hal_with(&empty_hal).unwrap();
        assert!(!absent.live);

        // 3. uninstall_root retries HAL errors until deadline and fails if errors persist.
        let tmp = tempfile::tempdir().unwrap();
        let daemon = FakeCoreaudiod::running();
        let runner = MockRunner::new(move |call| match call.program.as_str() {
            "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
            _ => panic!("unexpected call: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = ApplyPaths {
            hal_bundle: tmp.path().join("hal/OmniMic.driver"),
            backup_dir: tmp.path().join("backup"),
            stage_dir: tmp.path().join("stage"),
            lock_file: tmp.path().join("driver.lock"),
            require_root: false,
            verify_timeout: TEST_VERIFY_TIMEOUT,
            verify_poll: Duration::from_millis(10),
            term_grace: Duration::from_millis(20),
        };
        let err = uninstall_root(&ops, &paths, &|| Err("CoreAudio busy".into())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("HAL probe failed"), "{err}");

        // 4. Transient HAL errors followed by confirmed absence succeed.
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        uninstall_root(&ops, &paths, &|| {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                Err("CoreAudio restarting".into())
            } else {
                Ok(HalProbeResult {
                    live: false,
                    input_channels: 0,
                    output_channels: 0,
                    sample_rate: 0.0,
                    driver_clients: 0,
                    attached: false,
                    session_id: 0,
                    poisoned: false,
                })
            }
        })
        .unwrap();
    }

    fn hal(live: bool) -> Result<HalProbeResult, String> {
        Ok(HalProbeResult {
            live,
            input_channels: 1,
            output_channels: 0,
            sample_rate: 48_000.0,
            driver_clients: 0,
            attached: false,
            session_id: 0,
            poisoned: false,
        })
    }

    fn restart_paths(root: &Path) -> ApplyPaths {
        ApplyPaths {
            hal_bundle: root.join("hal/OmniMic.driver"),
            backup_dir: root.join("backup"),
            stage_dir: root.join("stage"),
            lock_file: root.join("driver.lock"),
            require_root: false,
            verify_timeout: TEST_VERIFY_TIMEOUT,
            verify_poll: Duration::from_millis(5),
            term_grace: Duration::from_millis(30),
        }
    }

    /// Run `verify_coreaudiod_and_hal` against `handler`. Returns its result, the `killall`
    /// arguments, and the number of HAL probes.
    fn restart_against(
        paths: &ApplyPaths,
        handler: impl Fn(&Call) -> io::Result<Reply> + Sync + Send + 'static,
    ) -> (io::Result<()>, Vec<Vec<String>>, u32) {
        let runner = MockRunner::new(handler);
        let layout = Layout {
            home: PathBuf::from("/nonexistent"),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let probes = AtomicU32::new(0);
        let result = verify_coreaudiod_and_hal(&ops, paths, &|| {
            probes.fetch_add(1, Ordering::SeqCst);
            hal(true)
        });
        let calls = runner.calls.lock().unwrap();
        let kills = calls
            .iter()
            .filter(|c| c.program == "/usr/bin/killall")
            .map(|c| c.args.clone())
            .collect();
        (result, kills, probes.into_inner())
    }

    #[test]
    fn restart_waits_for_a_new_stable_pid_before_probing_hal() {
        let mut paths = restart_paths(Path::new("/nonexistent"));
        paths.term_grace = Duration::from_secs(5);
        paths.verify_timeout = Duration::from_secs(5);
        // Recorded, lingering after SIGTERM, gone, a short-lived respawn, then the stable one.
        const SEEN: [&str; 8] = ["1234", "1234", "1234", "", "", "77", "78", "78"];
        let polls = std::sync::Arc::new(AtomicU32::new(0));
        let polls_bg = std::sync::Arc::clone(&polls);
        let (result, kills, probes) = restart_against(&paths, move |call| {
            if call.program == "/usr/bin/killall" {
                return Ok(ok_reply(""));
            }
            let n = polls_bg.fetch_add(1, Ordering::SeqCst) as usize;
            Ok(match SEEN.get(n) {
                Some(&"") => fail_reply(1, ""),
                Some(pid) => ok_reply(pid),
                None => panic!("polled again after pid 78 was stable"),
            })
        });
        result.unwrap();
        assert_eq!(kills, [["coreaudiod"]], "SIGTERM sufficed");
        assert_eq!(polls.load(Ordering::SeqCst) as usize, SEEN.len());
        assert_eq!(probes, 1, "HAL must be probed only once pid 78 is stable");
    }

    #[test]
    fn restart_escalates_to_sigkill_when_old_pid_survives_the_grace_period() {
        let paths = restart_paths(Path::new("/nonexistent"));
        let daemon = FakeCoreaudiod {
            ignores_term: true,
            ..FakeCoreaudiod::running()
        };
        let started = Instant::now();
        let (result, kills, probes) = restart_against(&paths, move |call| Ok(daemon.reply(call)));
        result.unwrap();
        assert!(started.elapsed() >= paths.term_grace);
        assert_eq!(kills, [vec!["coreaudiod"], vec!["-9", "coreaudiod"]]);
        assert_eq!(probes, 1);
    }

    #[test]
    fn restart_never_accepts_the_old_pid() {
        // Both signals are reported as sent, yet the old process stays.
        let paths = restart_paths(Path::new("/nonexistent"));
        let (result, kills, probes) = restart_against(&paths, |call| {
            Ok(ok_reply(if call.program == "/usr/bin/pgrep" {
                "1234\n"
            } else {
                ""
            }))
        });
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("pid 1234"), "{err}");
        assert_eq!(kills.len(), 2);
        assert_eq!(probes, 0, "HAL must not be probed through the old process");
    }

    #[test]
    fn restart_tolerates_already_stopped_coreaudiod_but_not_other_failures() {
        let paths = restart_paths(Path::new("/nonexistent"));
        let daemon = FakeCoreaudiod {
            pid: AtomicU32::new(0),
            ignores_term: false,
        };
        let (result, kills, probes) = restart_against(&paths, move |call| Ok(daemon.reply(call)));
        result.unwrap();
        assert_eq!(kills, [["coreaudiod"]]);
        assert_eq!(probes, 1);

        // It never comes back.
        let (result, _, probes) = restart_against(&paths, |call| {
            Ok(if call.program == "/usr/bin/pgrep" {
                fail_reply(1, "")
            } else {
                fail_reply(1, "No matching processes were found")
            })
        });
        let err = result.unwrap_err().to_string();
        assert!(err.contains("coreaudiod not running"), "{err}");
        assert_eq!(probes, 0);

        // A refused signal is fatal at once.
        let (result, kills, probes) = restart_against(&paths, |call| {
            Ok(if call.program == "/usr/bin/pgrep" {
                ok_reply("1234\n")
            } else {
                fail_reply(1, "Operation not permitted")
            })
        });
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Operation not permitted"), "{err}");
        assert_eq!((kills.len(), probes), (1, 0));

        // Without knowing the old PID, nothing is signalled.
        let (result, kills, _) =
            restart_against(&paths, |_| Ok(fail_reply(3, "pgrep: internal error")));
        let err = result.unwrap_err().to_string();
        assert!(err.contains("internal error"), "{err}");
        assert!(kills.is_empty());
    }

    #[test]
    fn apply_root_reports_restart_failure_when_rolling_back_a_first_install() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate = make_bundle(&tmp.path().join("cand"), "0.1.0", 501, b"new-driver");
        let daemon = FakeCoreaudiod::running();
        let kills = AtomicU32::new(0);
        let runner = MockRunner::new(move |call| match call.program.as_str() {
            "/usr/bin/codesign" if call.args.first().map(String::as_str) == Some("-dvv") => {
                Ok(ok_reply(VALID_CODESIGN_DVV))
            }
            "/usr/bin/xattr" | "/usr/bin/codesign" | "/usr/bin/plutil" => Ok(ok_reply("")),
            "/usr/bin/killall" if kills.fetch_add(1, Ordering::SeqCst) > 0 => {
                Ok(fail_reply(1, "rollback killall denied"))
            }
            "/usr/bin/pgrep" | "/usr/bin/killall" => Ok(daemon.reply(call)),
            _ => panic!("unexpected call: {call:?}"),
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let say = |_: &str| {};
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let paths = restart_paths(tmp.path());
        let err = apply_root(&ops, &candidate, 501, false, &paths, &|| hal(false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("rollback coreaudiod restart failed"), "{err}");
        assert!(err.contains("rollback killall denied"), "{err}");
        assert!(!paths.hal_bundle.exists());
    }

    /// Install (`Some(bundle)`) or uninstall on a remote host whose SSH reports exit 0 for every
    /// privileged command. `probe` is the stdout of the sudo probe, and `after` the reply to
    /// `driver status` once a privileged command was sent. Returns the result, what was said, and
    /// the SSH commands.
    fn remote_run(
        bundle: Option<&Path>,
        probe: &'static str,
        after: Reply,
    ) -> (io::Result<()>, Vec<String>, Vec<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let fake_bin = tmp.path().join("omnimic");
        fs::write(&fake_bin, b"fake-omnimic-bin").unwrap();
        let mutated = AtomicBool::new(false);
        let runner = MockRunner::new(move |call| {
            if call.program == "/usr/bin/tar" {
                return Ok(ok_reply(""));
            }
            if call.args == ["--version"] {
                return Ok(ok_reply("omnimic 0.1.0+test\n"));
            }
            assert_eq!(call.program, "/usr/bin/ssh", "unexpected call: {call:?}");
            let cmd = call.args.last().map(String::as_str).unwrap_or("");
            Ok(match cmd {
                "id -u" => ok_reply("502\n"),
                REMOTE_SUDO_PROBE => ok_reply(probe),
                _ if cmd.contains("mktemp -d /tmp/omnimic-driver.XXXXXXXX") => {
                    ok_reply("/tmp/omnimic-driver.Swallow1\n")
                }
                _ if cmd.contains("driver status --json") => {
                    if mutated.load(Ordering::SeqCst) {
                        after.clone()
                    } else {
                        ok_reply(ABSENT_STATUS)
                    }
                }
                _ if cmd.starts_with("sudo -n /bin/sh -c") => {
                    mutated.store(true, Ordering::SeqCst);
                    ok_reply("")
                }
                _ if cmd.starts_with("rm -rf") => ok_reply(""),
                _ => panic!("unexpected ssh command: {cmd}"),
            })
        });
        let layout = Layout {
            home: tmp.path().into(),
            uid: 501,
        };
        let said = Mutex::new(Vec::<String>::new());
        let say = |s: &str| said.lock().unwrap().push(s.to_owned());
        let ops = Ops {
            runner: &runner,
            layout: &layout,
            timing: Timing::default(),
            say: &say,
        };
        let cfg: Config = serde_json::from_str(
            r#"{"slots":{"0":{"name":"ska","ssh":"ska"},"1":{"name":"mac","ssh":null}}}"#,
        )
        .unwrap();
        let result = match bundle {
            Some(bundle) => install(
                &ops,
                Some(&cfg),
                &fake_bin,
                InstallOpts {
                    bundle: Some(bundle.into()),
                    remote: Some("ska".into()),
                    force: true,
                    allow_adhoc: false,
                    is_tty: false,
                },
            ),
            None => uninstall(&ops, Some(&cfg), &fake_bin, Some("ska"), false),
        };
        let calls = runner.calls.lock().unwrap();
        let ssh = calls
            .iter()
            .filter(|c| c.program == "/usr/bin/ssh")
            .filter_map(|c| c.args.last().cloned())
            .collect();
        (result, said.into_inner().unwrap(), ssh)
    }

    /// The staged binary reports the status after the privileged command and before cleanup.
    fn assert_status_between_mutation_and_cleanup(ssh: &[String]) {
        let [.., mutate, status, cleanup] = ssh else {
            panic!("too few ssh commands: {ssh:?}");
        };
        assert!(mutate.starts_with("sudo -n /bin/sh -c"), "{mutate}");
        assert_eq!(
            status,
            "'/tmp/omnimic-driver.Swallow1/omnimic' driver status --json"
        );
        assert_eq!(cleanup, "rm -rf '/tmp/omnimic-driver.Swallow1'");
    }

    #[test]
    fn remote_sudo_probe_requires_the_token_when_ssh_swallows_exit_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 502, b"driver");
        // Exit 0 every time: nothing printed, unrelated output, and an echo of the command.
        for stdout in ["", "Welcome\n", REMOTE_SUDO_PROBE] {
            for bundle in [Some(bundle.as_path()), None] {
                let (result, _, ssh) = remote_run(bundle, stdout, ok_reply(""));
                let err = result.unwrap_err().to_string();
                assert!(err.contains("requires a password"), "{err}");
                assert_eq!(
                    ssh.last().map(String::as_str),
                    Some(REMOTE_SUDO_PROBE),
                    "nothing may be uploaded or run after a failed probe: {ssh:?}"
                );
            }
            let runner = MockRunner::new(move |_| Ok(ok_reply(stdout)));
            let layout = Layout {
                home: tmp.path().into(),
                uid: 501,
            };
            let say = |_: &str| {};
            let ops = Ops {
                runner: &runner,
                layout: &layout,
                timing: Timing::default(),
                say: &say,
            };
            let err = run_remote_sudo(&ops, "ska", "/usr/bin/true", false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(runner.calls.lock().unwrap().len(), 1);
        }
        // The probe command prints exactly the token, and only if `sudo` succeeds.
        for (sudo, expected) in [("true", REMOTE_SUDO_TOKEN), ("false", "")] {
            let script = REMOTE_SUDO_PROBE.replace("sudo -n true", sudo);
            let out = Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
        }
    }

    #[test]
    fn install_remote_verifies_status_after_apply_root() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = make_bundle(&tmp.path().join("cand"), "0.1.0", 502, b"driver");
        let sha = bundle_sha256(&bundle).unwrap();
        let live = installed_status(&sha, 502, "developer_id");

        let (result, said, ssh) = remote_run(Some(&bundle), REMOTE_SUDO_TOKEN, ok_reply(&live));
        result.unwrap();
        assert_status_between_mutation_and_cleanup(&ssh);
        assert!(said.iter().any(|s| s.contains("installed and verified")));

        for after in [
            ok_reply(ABSENT_STATUS),
            ok_reply(&installed_status("0ld", 502, "developer_id")),
            ok_reply(&installed_status(&sha, 501, "developer_id")),
            ok_reply(&installed_status(&sha, 502, "adhoc")),
            ok_reply(&live.replace(r#""hal_healthy":true"#, r#""hal_healthy":false"#)),
            ok_reply(""),
            fail_reply(127, "omnimic: command not found"),
        ] {
            let shown = format!("{after:?}");
            let (result, said, ssh) = remote_run(Some(&bundle), REMOTE_SUDO_TOKEN, after);
            let err = result.expect_err(&shown).to_string();
            assert!(err.contains("post-install verification failed"), "{err}");
            assert_status_between_mutation_and_cleanup(&ssh);
            assert!(
                !said.iter().any(|s| s.contains("installed and verified")),
                "{said:?}"
            );
        }
    }

    #[test]
    fn uninstall_remote_verifies_status_after_uninstall_root() {
        let (result, said, ssh) = remote_run(None, REMOTE_SUDO_TOKEN, ok_reply(ABSENT_STATUS));
        result.unwrap();
        assert_status_between_mutation_and_cleanup(&ssh);
        assert!(said.iter().any(|s| s.contains("driver uninstalled")));

        for after in [
            ok_reply(r#"{"installed":true,"hal_live":false}"#),
            ok_reply(r#"{"installed":false,"hal_live":true}"#),
            // `hal_live` is false here only because the HAL could not be asked.
            ok_reply(r#"{"installed":false,"hal_live":false,"hal_error":"busy"}"#),
            // Absent fields are not proof of absence.
            ok_reply("{}"),
            ok_reply(""),
            fail_reply(255, "connection lost"),
        ] {
            let shown = format!("{after:?}");
            let (result, said, ssh) = remote_run(None, REMOTE_SUDO_TOKEN, after);
            let err = result.expect_err(&shown).to_string();
            assert!(err.contains("post-uninstall verification failed"), "{err}");
            assert_status_between_mutation_and_cleanup(&ssh);
            assert!(
                !said.iter().any(|s| s.contains("driver uninstalled")),
                "{said:?}"
            );
        }
    }
}
