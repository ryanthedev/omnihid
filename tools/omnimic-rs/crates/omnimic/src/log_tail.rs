use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::fs::{FileExt, MetadataExt},
    path::PathBuf,
};

pub struct LogTail {
    path: PathBuf,
    current: Option<File>,
    pending: Vec<u8>,
    anchor: Vec<u8>,
    /// Whether the last poll read the file that is now at the path.
    following: bool,
}
pub struct Followed {
    pub lines: Vec<String>,
    /// Why the current file could not be read. Any lines are then from a file that has been
    /// removed, and what they say about the slot may be out of date. Without trouble after
    /// trouble, all lines are from the file that is now at the path.
    pub trouble: Option<String>,
}
impl LogTail {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            current: None,
            pending: vec![],
            anchor: vec![],
            following: false,
        }
    }
    /// Like [`LogTail::poll`], but also tells whether the log is really being followed.
    pub fn follow(&mut self) -> Followed {
        match self.poll() {
            Ok(lines) => Followed {
                lines,
                trouble: (!self.following).then(|| "the file is missing".into()),
            },
            Err(e) => Followed {
                lines: vec![],
                trouble: Some(e.to_string()),
            },
        }
    }
    pub fn poll(&mut self) -> io::Result<Vec<String>> {
        let was_following = std::mem::replace(&mut self.following, false);
        let identity = |m: fs::Metadata| (m.dev(), m.ino());
        let latest = match fs::metadata(&self.path) {
            Ok(m) => Some(identity(m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut lines = vec![];
        if let Some(file) = &self.current {
            let same = Some(identity(file.metadata()?)) == latest;
            let replaced = !same && latest.is_some();
            // Finish a file that was just rotated out. If it was already lost, what it still
            // says is out of date, and must not pass for something the new file says.
            if !replaced || was_following {
                self.drain(&mut lines)?;
            }
            if !replaced {
                self.following = same;
                return Ok(lines);
            }
        }
        if latest.is_some() {
            let next = match File::open(&self.path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(lines),
                Err(e) => return Err(e),
            };
            self.current = Some(next);
            self.pending.clear();
            self.anchor.clear();
            self.drain(&mut lines)?;
            self.following = true;
        }
        Ok(lines)
    }
    fn drain(&mut self, lines: &mut Vec<String>) -> io::Result<()> {
        let file = self.current.as_mut().unwrap();
        let offset = file.stream_position()?;
        // Compare trailing bytes too, in case a truncated file grew past our offset between polls.
        let mut check = vec![0; self.anchor.len()];
        let start = offset - u64::try_from(check.len()).unwrap();
        if file.metadata()?.len() < offset
            || file.read_at(&mut check, start)? != self.anchor.len()
            || check != self.anchor
        {
            file.rewind()?;
            self.pending.clear();
            self.anchor.clear();
        }
        let mut buf = [0; 8192];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.anchor.extend_from_slice(&buf[..n]);
            self.anchor.drain(..self.anchor.len().saturating_sub(64));
            for &b in &buf[..n] {
                if b == b'\n' {
                    lines.push(
                        String::from_utf8_lossy(&self.pending)
                            .trim_end_matches('\r')
                            .to_owned(),
                    );
                    self.pending.clear();
                } else {
                    self.pending.push(b);
                }
            }
        }
        Ok(())
    }
}
