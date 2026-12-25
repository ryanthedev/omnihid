use crate::config::Logging;
use std::{
    collections::HashMap,
    fs::{self, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) fn timestamp(at: SystemTime) -> io::Result<String> {
    let now = at.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
    let seconds = libc::time_t::try_from(now.as_secs()).map_err(io::Error::other)?;
    let mut tm = std::mem::MaybeUninit::uninit();
    // SAFETY: gmtime_r initializes the caller-owned tm on success. Both pointers live through the call.
    let t = unsafe {
        if libc::gmtime_r(&seconds, tm.as_mut_ptr()).is_null() {
            return Err(io::Error::last_os_error());
        }
        tm.assume_init()
    };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        now.subsec_millis()
    ))
}
pub struct Logger {
    path: PathBuf,
    settings: Logging,
    seen: HashMap<String, (Instant, u64)>,
}
impl Logger {
    pub fn new(path: PathBuf, settings: Logging) -> Self {
        Self {
            path,
            settings,
            seen: HashMap::new(),
        }
    }
    pub fn write(&mut self, message: &str) -> io::Result<()> {
        self.write_at(message, Instant::now())
    }
    pub fn flush_due(&mut self, now: Instant) -> io::Result<()> {
        let secs = self.settings.dedup_window_secs;
        let expired: Vec<_> = self
            .seen
            .iter()
            .filter(|(_, (start, _))| {
                now.saturating_duration_since(*start) >= Duration::from_secs(secs)
            })
            .map(|(key, (_, n))| (key.clone(), *n))
            .collect();
        for (key, n) in expired {
            if n > 0 {
                self.append(&format!("{key} [suppressed {n} repeats in {secs}s]"))?;
            }
            self.seen.remove(&key);
        }
        Ok(())
    }
    pub fn write_at(&mut self, message: &str, now: Instant) -> io::Result<()> {
        self.flush_due(now)?;
        if let Some((_, n)) = self.seen.get_mut(message) {
            *n += 1;
            return Ok(());
        }
        self.append(message)?;
        self.seen.insert(message.into(), (now, 0));
        Ok(())
    }
    fn numbered(&self, n: u64) -> PathBuf {
        if n == 0 {
            return self.path.clone();
        }
        let mut path = self.path.clone().into_os_string();
        path.push(format!(".{n}"));
        path.into()
    }
    fn append(&self, message: &str) -> io::Result<()> {
        let line = format!(
            "{} {}\n",
            timestamp(SystemTime::now())?,
            message.escape_debug()
        );
        let size = u64::try_from(line.len()).unwrap();
        if size > self.settings.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log entry exceeds max_bytes",
            ));
        }
        let open = || {
            OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&self.path)
        };
        let mut file = open()?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        if file.metadata()?.len().saturating_add(size) > self.settings.max_bytes {
            if self.settings.max_files == 1 {
                file.set_len(0)?;
            } else {
                for n in (1..self.settings.max_files).rev() {
                    match fs::rename(self.numbered(n - 1), self.numbered(n)) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        r => r?,
                    }
                }
                file = open()?;
            }
        }
        file.write_all(line.as_bytes())
    }
}
