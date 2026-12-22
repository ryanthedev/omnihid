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
}
impl LogTail {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            current: None,
            pending: vec![],
            anchor: vec![],
        }
    }
    pub fn poll(&mut self) -> io::Result<Vec<String>> {
        let identity = |m: fs::Metadata| (m.dev(), m.ino());
        let latest = match fs::metadata(&self.path) {
            Ok(m) => Some(identity(m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut lines = vec![];
        if let Some(file) = &self.current {
            let same = Some(identity(file.metadata()?)) == latest;
            self.drain(&mut lines)?;
            if same || latest.is_none() {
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
