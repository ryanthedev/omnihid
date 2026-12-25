//! Offline WAV processing and latency-compensated A/B rendering (`omnimic process`).
use crate::{
    config::{DenoiserKind, Dsp},
    denoise::{Denoiser, DenoiserConfig},
    dsp::{
        BLOCK, RATE,
        pipeline::{Pipeline, Settings},
    },
};
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsStr},
    fs,
    io::{self, BufWriter, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
    time::Instant,
};

/// Maximum mono float32 WAV frame count that fits within the 32-bit RIFF container limit.
/// RIFF chunk size = (header - 8) + frames * 4 <= u32::MAX (header <= 64 bytes for IEEE float WAV).
const MAX_WAV_FLOAT32_FRAMES: usize = ((u32::MAX as u64 - 64) / 4) as usize;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeReport {
    pub denoiser: DenoiserKind,
    pub output: String,
    pub attenuation_limit_db: Option<f64>,
    pub mix: f64,
    pub gain_db: f64,
    pub hpf_hz: f64,
    pub limiter_ceiling_dbfs: f64,
    pub latency_frames: usize,
    pub frames: usize,
    pub rtf: f64,
    pub frame_us_p50: u64,
    pub frame_us_p95: u64,
    pub frame_us_max: u64,
    pub input_rms_dbfs: f64,
    pub output_rms_dbfs: f64,
    pub peak_dbfs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbReport {
    pub input: String,
    pub frames: usize,
    pub modes: Vec<ModeReport>,
}

/// Overrides applied on top of `~/.config/omnimic/config.json` (or `Dsp::default()`).
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub denoiser: Option<DenoiserKind>,
    /// `Some(None)` explicitly requests unlimited attenuation; `None` keeps config default.
    pub attenuation_limit_db: Option<Option<f64>>,
    pub mix: Option<f64>,
    pub gain_db: Option<f64>,
    pub hpf_hz: Option<f64>,
    pub limiter_ceiling_dbfs: Option<f64>,
}

impl Overrides {
    pub fn apply(&self, mut dsp: Dsp) -> io::Result<Dsp> {
        if let Some(d) = self.denoiser {
            dsp.denoiser = d;
        }
        if let Some(atten) = self.attenuation_limit_db {
            dsp.attenuation_limit_db = atten;
        }
        if let Some(mix) = self.mix {
            dsp.mix = mix;
        }
        if let Some(gain) = self.gain_db {
            dsp.gain_db = gain;
        }
        if let Some(hpf) = self.hpf_hz {
            dsp.hpf_hz = hpf;
        }
        if let Some(ceiling) = self.limiter_ceiling_dbfs {
            dsp.limiter_ceiling_dbfs = ceiling;
        }
        dsp.validate().map_err(io::Error::other)?;
        Ok(dsp)
    }
}

/// Parsed `--attenuation-limit-db` value (`Some(db)` or `None` for `"unlimited"`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AttenuationLimit(pub Option<f64>);

/// Parse `--attenuation-limit-db <db|unlimited>`.
pub fn parse_attenuation_limit(raw: &str) -> Result<AttenuationLimit, String> {
    if raw.eq_ignore_ascii_case("unlimited") || raw.eq_ignore_ascii_case("none") {
        return Ok(AttenuationLimit(None));
    }
    let val: f64 = raw.parse().map_err(|_| {
        format!("invalid attenuation limit '{raw}': expected 0..=60 or 'unlimited'")
    })?;
    if !val.is_finite() || !(0.0..=60.0).contains(&val) {
        return Err("attenuation_limit_db outside [0,60]".into());
    }
    Ok(AttenuationLimit(Some(val)))
}

fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0. }
}

/// Normalize a path for collision detection, resolving symlinks on existing ancestors
/// and lexically collapsing `.`/`..` components even when output directories do not yet exist.
fn normalize_path(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return Ok(canon);
    }
    let mut resolved = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = fs::canonicalize(&resolved) {
                    resolved = canon;
                }
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(canon) = fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    Ok(resolved)
}

/// Device + inode identifier for an existing path (follows symlinks).
fn file_id(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Case-folded `(canonical_parent_dir, lowercase_filename)` key for detecting
/// case-insensitive filesystem aliases (such as macOS APFS) before files exist.
fn case_folded_key(norm: &Path) -> (PathBuf, String) {
    let parent = norm.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = norm
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    (parent, name)
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Reject paths that do not name a file (e.g. ending in `/`, `.`, or `..`) BEFORE calling
/// `Path::file_name()` or `Path::parent()`, because Rust's `Path` strips trailing `/` and `/.`
/// and would otherwise resolve `existing.wav/` or `existing.wav/.` to `existing.wav`.
fn validate_output_file_path(path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output destination path is empty",
        ));
    }
    if bytes.ends_with(b"/")
        || bytes == b"."
        || bytes == b".."
        || bytes.ends_with(b"/.")
        || bytes.ends_with(b"/..")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "output destination {} must name a file, not a directory path",
                path.display()
            ),
        ));
    }
    match path.components().next_back() {
        Some(Component::Normal(_)) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "output destination {} must end with a file name",
                path.display()
            ),
        )),
    }
}

/// Reject any output path that collides with `input` or with another planned destination,
/// checking `(dev, ino)` for existing paths (catching hard links and symlinks), normalized
/// paths, and case-folded `(parent, filename)` pairs (catching case-variant aliases on APFS).
pub(crate) fn validate_destinations(input: &Path, outputs: &[&Path]) -> io::Result<()> {
    let input_norm = normalize_path(input)?;
    let input_key = case_folded_key(&input_norm);
    let input_id = file_id(input);
    let mut seen_norms = HashSet::with_capacity(outputs.len());
    let mut seen_keys = HashSet::with_capacity(outputs.len());
    let mut seen_ids = HashSet::with_capacity(outputs.len());
    for out in outputs {
        validate_output_file_path(out)?;
        let out_norm = normalize_path(out)?;
        let out_key = case_folded_key(&out_norm);
        let out_id = file_id(out);
        if out_norm == input_norm
            || out_key == input_key
            || (input_id.is_some() && out_id == input_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "output path {} collides with input {}",
                    out.display(),
                    input.display()
                ),
            ));
        }
        if !seen_norms.insert(out_norm)
            || !seen_keys.insert(out_key)
            || out_id.is_some_and(|id| !seen_ids.insert(id))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "duplicate output destination {} would clobber another output",
                    out.display()
                ),
            ));
        }
    }
    Ok(())
}

fn os_str_to_cstring(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component contains interior NUL byte",
        )
    })
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    os_str_to_cstring(path.as_os_str())
}

fn file_name_cstring(path: &Path) -> io::Result<CString> {
    validate_output_file_path(path)?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("destination path {} has no file name", path.display()),
        )
    })?;
    os_str_to_cstring(name)
}

fn fstat_id(fd: RawFd) -> io::Result<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.st_dev as u64, st.st_ino))
}

fn fstatat_id(dir_fd: RawFd, name: &CStr) -> io::Result<Option<(u64, u64)>> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some((st.st_dev as u64, st.st_ino)))
}

/// Pinned directory file descriptors for a destination parent directory and its private
/// `0700` staging subdirectory. All staged file creates (`openat`), destination checks
/// (`fstatat`), stale removals (`unlinkat`), and atomic publishes (`renameat`) operate
/// strictly through these descriptors so parent-directory renames or symlink plants
/// cannot redirect writes or clobber targets.
struct PinnedStage {
    parent_fd: OwnedFd,
    parent_path: PathBuf,
    stage_fd: OwnedFd,
    stage_name: CString,
    stage_path: PathBuf,
    staged_files: Vec<CString>,
}

impl PinnedStage {
    fn new(parent: &Path) -> io::Result<Self> {
        fs::create_dir_all(parent)?;
        let parent_abs = if parent.is_absolute() {
            parent.to_path_buf()
        } else {
            std::env::current_dir()?.join(parent)
        };
        let parent_c = path_to_cstring(parent)?;
        let raw_parent = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw_parent < 0 {
            return Err(io::Error::last_os_error());
        }
        let parent_fd = unsafe { OwnedFd::from_raw_fd(raw_parent) };

        for _ in 0..64 {
            let mut rand = [0u8; 8];
            getrandom::getrandom(&mut rand).map_err(|e| io::Error::other(e.to_string()))?;
            let stage_str = format!(".omnimic-stage-{:016x}", u64::from_ne_bytes(rand));
            let stage_name = CString::new(stage_str.as_str())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), stage_name.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(err);
            }
            let raw_stage = unsafe {
                libc::openat(
                    parent_fd.as_raw_fd(),
                    stage_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw_stage < 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::unlinkat(
                        parent_fd.as_raw_fd(),
                        stage_name.as_ptr(),
                        libc::AT_REMOVEDIR,
                    );
                }
                return Err(err);
            }
            let stage_fd = unsafe { OwnedFd::from_raw_fd(raw_stage) };
            if unsafe { libc::fchmod(stage_fd.as_raw_fd(), 0o700) } != 0 {
                let err = io::Error::last_os_error();
                drop(stage_fd);
                unsafe {
                    libc::unlinkat(
                        parent_fd.as_raw_fd(),
                        stage_name.as_ptr(),
                        libc::AT_REMOVEDIR,
                    );
                }
                return Err(err);
            }
            return Ok(Self {
                parent_fd,
                parent_path: parent_abs,
                stage_fd,
                stage_name,
                stage_path: parent.join(stage_str),
                staged_files: Vec::new(),
            });
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique private staging directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.stage_path
    }

    /// Create a fresh staged file via `openat(..., O_WRONLY|O_CREAT|O_EXCL|O_NOFOLLOW|O_CLOEXEC, 0o600)`
    /// and enforce `0o600` via `fchmod` so umask cannot widen permissions.
    fn create_file(&mut self, name: &str) -> io::Result<fs::File> {
        let cname =
            CString::new(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let fd = unsafe {
            libc::openat(
                self.stage_fd.as_raw_fd(),
                cname.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fchmod(fd, 0o600) } != 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(fd);
                libc::unlinkat(self.stage_fd.as_raw_fd(), cname.as_ptr(), 0);
            }
            return Err(err);
        }
        self.staged_files.push(cname);
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }

    /// Verify via `fstatat(parent_fd, final_name, AT_SYMLINK_NOFOLLOW)` that the destination
    /// does not share `(dev, ino)` with `input_id` or any other planned destination.
    fn check_dest_safe(
        &self,
        final_name: &CStr,
        dest_display: &Path,
        input_id: Option<(u64, u64)>,
        other_destinations: &[&Path],
    ) -> io::Result<()> {
        if let Some(dest_id) = fstatat_id(self.parent_fd.as_raw_fd(), final_name)? {
            if input_id == Some(dest_id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "output destination {} now shares inode with input; refusing to overwrite",
                        dest_display.display()
                    ),
                ));
            }
            for other in other_destinations {
                if file_id(other) == Some(dest_id) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "output destination {} now shares inode with {}; refusing to overwrite",
                            dest_display.display(),
                            other.display()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Verify that the destination parent directory pathname still resolves to the same
    /// `(dev, ino)` as the pinned `parent_fd`, rejecting publication if the parent directory
    /// was renamed or replaced during rendering.
    fn verify_parent_unchanged(&self) -> io::Result<()> {
        let pinned_id = fstat_id(self.parent_fd.as_raw_fd())?;
        let current_id = fs::metadata(&self.parent_path)
            .map(|m| (m.dev(), m.ino()))
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "destination parent directory {} disappeared or was moved during rendering: {e}",
                        self.parent_path.display()
                    ),
                )
            })?;
        if current_id != pinned_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "destination parent directory {} was replaced during rendering; refusing to publish",
                    self.parent_path.display()
                ),
            ));
        }
        Ok(())
    }

    fn unlink_dest(&self, final_name: &CStr) -> io::Result<()> {
        self.verify_parent_unchanged()?;
        let rc = unsafe { libc::unlinkat(self.parent_fd.as_raw_fd(), final_name.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }
        Ok(())
    }

    fn publish(
        &self,
        staged_name: &str,
        final_name: &CStr,
        dest_display: &Path,
        input_id: Option<(u64, u64)>,
        other_destinations: &[&Path],
    ) -> io::Result<()> {
        self.verify_parent_unchanged()?;
        let staged_c = CString::new(staged_name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.check_dest_safe(final_name, dest_display, input_id, other_destinations)?;
        let rc = unsafe {
            libc::renameat(
                self.stage_fd.as_raw_fd(),
                staged_c.as_ptr(),
                self.parent_fd.as_raw_fd(),
                final_name.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for PinnedStage {
    fn drop(&mut self) {
        for name in &self.staged_files {
            unsafe {
                libc::unlinkat(self.stage_fd.as_raw_fd(), name.as_ptr(), 0);
            }
        }
        unsafe {
            libc::unlinkat(
                self.parent_fd.as_raw_fd(),
                self.stage_name.as_ptr(),
                libc::AT_REMOVEDIR,
            );
        }
    }
}

fn write_wav_to_file(file: fs::File, audio: &[f32]) -> io::Result<()> {
    let mut writer = WavWriter::new(
        BufWriter::new(file),
        WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        },
    )
    .map_err(io::Error::other)?;
    for &x in audio {
        writer.write_sample(x).map_err(io::Error::other)?;
    }
    writer.finalize().map_err(io::Error::other)?;
    Ok(())
}

fn write_bytes_to_file(mut file: fs::File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

/// Validate that a mono float32 WAV of `frames` samples fits within the 32-bit RIFF limit.
fn validate_wav_frame_count(frames: usize) -> io::Result<()> {
    if frames > MAX_WAV_FLOAT32_FRAMES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "WAV output exceeds 32-bit RIFF byte limit ({frames} frames > max {MAX_WAV_FLOAT32_FRAMES})"
            ),
        ));
    }
    Ok(())
}

fn read_wav(path: &Path) -> io::Result<Vec<f32>> {
    let mut reader = WavReader::open(path).map_err(io::Error::other)?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels);
    if spec.sample_rate != RATE || !matches!(channels, 1 | 2) {
        return Err(io::Error::other("expected 48 kHz mono or stereo WAV"));
    }
    let mut pcm = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Float, 32) => reader
            .samples::<f32>()
            .map(|x| x.map(finite))
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?,
        (SampleFormat::Int, bits @ (16 | 24)) => {
            let scale = (1u32 << (bits - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|x| x.map(|s| s as f32 / scale))
                .collect::<Result<Vec<_>, _>>()
                .map_err(io::Error::other)?
        }
        _ => return Err(io::Error::other("expected PCM16, PCM24 or float32 WAV")),
    };
    if channels == 2 {
        for i in 0..pcm.len() / 2 {
            pcm[i] = pcm[2 * i] * 0.5 + pcm[2 * i + 1] * 0.5;
        }
        pcm.truncate(pcm.len() / 2);
    }
    Ok(pcm)
}

fn db(x: f64) -> f64 {
    20. * x.max(1e-12).log10()
}

fn rms_dbfs(pcm: &[f32]) -> f64 {
    let mean_sq = pcm.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / pcm.len().max(1) as f64;
    db(mean_sq.sqrt())
}

fn peak_dbfs(pcm: &[f32]) -> f64 {
    db(pcm.iter().map(|x| f64::from(x.abs())).fold(0., f64::max))
}

fn percentiles(values: &[u64]) -> (u64, u64, u64) {
    if values.is_empty() {
        return (0, 0, 0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let at = |p: usize| sorted[(sorted.len() * p).div_ceil(100) - 1];
    (at(50), at(95), at(100))
}

struct RenderedAudio {
    buffer: Vec<f32>,
    delay: usize,
    frames: usize,
}

impl RenderedAudio {
    fn samples(&self) -> &[f32] {
        &self.buffer[self.delay..self.delay + self.frames]
    }
}

impl AsRef<[f32]> for RenderedAudio {
    fn as_ref(&self) -> &[f32] {
        self.samples()
    }
}

fn render_mode(
    source: &[f32],
    output: &Path,
    dsp: &Dsp,
) -> io::Result<(RenderedAudio, ModeReport)> {
    dsp.validate().map_err(io::Error::other)?;
    let frames = source.len();
    validate_wav_frame_count(frames)?;
    let processor = Denoiser::new(DenoiserConfig::from(dsp)).map_err(io::Error::other)?;
    let mut pipeline =
        Pipeline::with_processor(Settings::from(dsp), processor).map_err(io::Error::other)?;
    let latency = pipeline.latency_frames();
    let hops = (frames + latency).div_ceil(BLOCK);
    let mut rendered = vec![0.0_f32; hops * BLOCK];
    rendered[..frames].copy_from_slice(source);
    let mut times = Vec::with_capacity(hops);
    let clock = Instant::now();
    for hop in rendered.as_chunks_mut::<BLOCK>().0 {
        let start = Instant::now();
        pipeline.process(hop);
        if let Denoiser::Dfn3(worker) = pipeline.processor() {
            worker.wait_offline().map_err(io::Error::other)?;
        }
        times.push(start.elapsed().as_micros() as u64);
    }
    let elapsed = clock.elapsed();
    let health = pipeline.processor().health();
    if health.faulted || health.missed_deadlines != 0 {
        return Err(io::Error::other("denoiser failed during offline render"));
    }
    let rendered = RenderedAudio {
        buffer: rendered,
        delay: latency,
        frames,
    };
    let audio = rendered.samples();
    let (frame_us_p50, frame_us_p95, frame_us_max) = percentiles(&times);
    let report = ModeReport {
        denoiser: dsp.denoiser,
        output: output.display().to_string(),
        attenuation_limit_db: dsp.attenuation_limit_db,
        mix: dsp.mix,
        gain_db: dsp.gain_db,
        hpf_hz: dsp.hpf_hz,
        limiter_ceiling_dbfs: dsp.limiter_ceiling_dbfs,
        latency_frames: latency,
        frames,
        rtf: if frames == 0 {
            0.
        } else {
            elapsed.as_secs_f64() * f64::from(RATE) / frames as f64
        },
        frame_us_p50,
        frame_us_p95,
        frame_us_max,
        input_rms_dbfs: rms_dbfs(source),
        output_rms_dbfs: rms_dbfs(audio),
        peak_dbfs: peak_dbfs(audio),
    };
    Ok((rendered, report))
}

/// Process a single WAV file with the resolved DSP settings.
pub fn process_single(input: &Path, output: &Path, dsp: &Dsp) -> io::Result<ModeReport> {
    process_single_with_hook(input, output, dsp, |_| {})
}

fn process_single_with_hook(
    input: &Path,
    output: &Path,
    dsp: &Dsp,
    before_publish: impl FnMut(&Path),
) -> io::Result<ModeReport> {
    let render = |source: &[f32]| render_mode(source, output, dsp);
    convert(input, output, render, before_publish)
}

/// Write what `render` makes of `input` to `output`, and return its report. `output` stays as
/// it was if anything fails.
pub(crate) fn convert<A: AsRef<[f32]>, R>(
    input: &Path,
    output: &Path,
    render: impl FnOnce(&[f32]) -> io::Result<(A, R)>,
    mut before_publish: impl FnMut(&Path),
) -> io::Result<R> {
    validate_destinations(input, &[output])?;
    let final_name = file_name_cstring(output)?;
    let input_id = file_id(input);
    let source = read_wav(input)?;
    validate_wav_frame_count(source.len())?;
    let mut stage = PinnedStage::new(parent_dir(output))?;
    let (rendered, report) = render(&source)?;
    validate_wav_frame_count(rendered.as_ref().len())?;
    let file = stage.create_file("output.wav")?;
    write_wav_to_file(file, rendered.as_ref())?;
    before_publish(stage.path());
    stage.publish("output.wav", &final_name, output, input_id, &[])?;
    Ok(report)
}

/// Render latency-compensated, sample-aligned `off.wav`, `rnnoise.wav`, `dfn3.wav`,
/// and `report.json` in one pass into `ab_dir`. If `extra_output` is also provided,
/// writes the rendered samples matching `dsp.denoiser` to `extra_output` directly from
/// staging without reopening any published destination path.
pub fn process_ab(
    input: &Path,
    ab_dir: &Path,
    extra_output: Option<&Path>,
    dsp: &Dsp,
) -> io::Result<AbReport> {
    process_ab_with_hooks(input, ab_dir, extra_output, dsp, |_| {}, |_| {}, |_| {})
}

fn process_ab_with_hooks(
    input: &Path,
    ab_dir: &Path,
    extra_output: Option<&Path>,
    dsp: &Dsp,
    mut before_mode: impl FnMut(DenoiserKind),
    mut before_publish: impl FnMut(&Path),
    mut before_publish_mode: impl FnMut(DenoiserKind),
) -> io::Result<AbReport> {
    let off_path = ab_dir.join("off.wav");
    let rnnoise_path = ab_dir.join("rnnoise.wav");
    let dfn3_path = ab_dir.join("dfn3.wav");
    let report_path = ab_dir.join("report.json");
    let mut planned: Vec<&Path> = vec![&off_path, &rnnoise_path, &dfn3_path, &report_path];
    if let Some(extra) = extra_output {
        planned.push(extra);
    }
    validate_destinations(input, &planned)?;
    let extra_final_name = extra_output.map(file_name_cstring).transpose()?;
    let input_id = file_id(input);
    let source = read_wav(input)?;
    validate_wav_frame_count(source.len())?;

    // Stage all rendered outputs inside pinned private 0700 directories before touching any destination.
    let mut ab_stage = PinnedStage::new(ab_dir)?;
    let mut extra_stage = match extra_output {
        Some(extra) => Some(PinnedStage::new(parent_dir(extra))?),
        None => None,
    };

    let off_c = CString::new("off.wav").unwrap();
    let rnnoise_c = CString::new("rnnoise.wav").unwrap();
    let dfn3_c = CString::new("dfn3.wav").unwrap();
    let report_c = CString::new("report.json").unwrap();

    let mut modes = Vec::with_capacity(3);
    for (name, out_path, kind) in [
        ("off.wav", &off_path, DenoiserKind::Off),
        ("rnnoise.wav", &rnnoise_path, DenoiserKind::Rnnoise),
        ("dfn3.wav", &dfn3_path, DenoiserKind::Dfn3),
    ] {
        before_mode(kind);
        let mut mode_dsp = dsp.clone();
        mode_dsp.denoiser = kind;
        let (rendered, report) = render_mode(&source, out_path, &mode_dsp)?;
        let file = ab_stage.create_file(name)?;
        write_wav_to_file(file, rendered.samples())?;
        if let Some(ref mut extra_st) = extra_stage
            && kind == dsp.denoiser
        {
            let extra_file = extra_st.create_file("extra.wav")?;
            write_wav_to_file(extra_file, rendered.samples())?;
        }
        modes.push(report);
    }
    let ab = AbReport {
        input: input.display().to_string(),
        frames: source.len(),
        modes,
    };
    let json = serde_json::to_string_pretty(&ab).map_err(io::Error::other)?;
    let report_file = ab_stage.create_file("report.json")?;
    write_bytes_to_file(report_file, format!("{json}\n").as_bytes())?;

    // Hook for verifying complete staging before any destination is touched.
    before_publish(ab_stage.path());

    // Validate all final destination (dev, ino) identities via fstatat(parent_fd, ..., AT_SYMLINK_NOFOLLOW)
    // before modifying any published file.
    for (final_c, out_path) in [
        (&off_c, &off_path),
        (&rnnoise_c, &rnnoise_path),
        (&dfn3_c, &dfn3_path),
        (&report_c, &report_path),
    ] {
        let others: Vec<&Path> = planned
            .iter()
            .copied()
            .filter(|p| *p != out_path.as_path())
            .collect();
        ab_stage.check_dest_safe(final_c, out_path, input_id, &others)?;
    }
    if let (Some(extra), Some(extra_st), Some(extra_c)) = (
        extra_output,
        extra_stage.as_ref(),
        extra_final_name.as_deref(),
    ) {
        let extra_others: Vec<&Path> = planned.iter().copied().filter(|p| *p != extra).collect();
        extra_st.check_dest_safe(extra_c, extra, input_id, &extra_others)?;
    }

    // Preflight both pinned destination parent directories before unlinking any existing
    // report.json or overwriting any mode WAVs.
    ab_stage.verify_parent_unchanged()?;
    if let Some(extra_st) = extra_stage.as_ref() {
        extra_st.verify_parent_unchanged()?;
    }

    // Remove any stale pre-existing report.json via unlinkat(parent_fd, ...) before overwriting
    // mode WAVs so a failed rerender mid-publish can never leave a stale report describing old files.
    ab_stage.unlink_dest(&report_c)?;

    for (name, final_c, out_path, kind) in [
        ("off.wav", &off_c, &off_path, DenoiserKind::Off),
        (
            "rnnoise.wav",
            &rnnoise_c,
            &rnnoise_path,
            DenoiserKind::Rnnoise,
        ),
        ("dfn3.wav", &dfn3_c, &dfn3_path, DenoiserKind::Dfn3),
    ] {
        before_publish_mode(kind);
        let others: Vec<&Path> = planned
            .iter()
            .copied()
            .filter(|p| *p != out_path.as_path())
            .collect();
        ab_stage.publish(name, final_c, out_path, input_id, &others)?;
    }
    if let (Some(extra), Some(extra_st), Some(extra_c)) = (
        extra_output,
        extra_stage.as_ref(),
        extra_final_name.as_deref(),
    ) {
        let extra_others: Vec<&Path> = planned.iter().copied().filter(|p| *p != extra).collect();
        extra_st.publish("extra.wav", extra_c, extra, input_id, &extra_others)?;
    }

    // Publish report.json last once all WAVs are in place.
    let report_others: Vec<&Path> = planned
        .iter()
        .copied()
        .filter(|p| *p != report_path.as_path())
        .collect();
    ab_stage.publish(
        "report.json",
        &report_c,
        &report_path,
        input_id,
        &report_others,
    )?;
    Ok(ab)
}

pub fn format_table(reports: &[ModeReport]) -> String {
    let mut out = format!(
        "{:<8} {:>8} {:>7} {:>7} {:>7} {:>7} {:>9} {:>9} {:>9}",
        "denoiser",
        "frames",
        "rtf",
        "p50_us",
        "p95_us",
        "max_us",
        "in_dbfs",
        "out_dbfs",
        "peak_dbfs"
    );
    for r in reports {
        out += &format!(
            "\n{:<8} {:>8} {:>7.3} {:>7} {:>7} {:>7} {:>9.1} {:>9.1} {:>9.1}",
            r.denoiser.as_str(),
            r.frames,
            r.rtf,
            r.frame_us_p50,
            r.frame_us_p95,
            r.frame_us_max,
            r.input_rms_dbfs,
            r.output_rms_dbfs,
            r.peak_dbfs,
        );
    }
    out
}

/// Helper for resolving the effective output path when invoked from the CLI.
pub fn run_cli(
    input: &Path,
    output: Option<&PathBuf>,
    ab_dir: Option<&PathBuf>,
    dsp: &Dsp,
    as_json: bool,
) -> io::Result<String> {
    if let Some(dir) = ab_dir {
        let report = process_ab(input, dir, output.map(PathBuf::as_path), dsp)?;
        if as_json {
            serde_json::to_string_pretty(&report).map_err(io::Error::other)
        } else {
            Ok(format_table(&report.modes))
        }
    } else {
        let out = output.ok_or_else(|| io::Error::other("output path or --ab-dir is required"))?;
        let report = process_single(input, out, dsp)?;
        if as_json {
            serde_json::to_string_pretty(&report).map_err(io::Error::other)
        } else {
            Ok(format_table(&[report]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn write_impulse_wav(path: &Path, frames: usize, impulse_at: usize) {
        let mut w = WavWriter::create(
            path,
            WavSpec {
                channels: 1,
                sample_rate: RATE,
                bits_per_sample: 32,
                sample_format: SampleFormat::Float,
            },
        )
        .unwrap();
        for i in 0..frames {
            w.write_sample(if i == impulse_at { 0.5_f32 } else { 0.0_f32 })
                .unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn ab_render_produces_sample_aligned_outputs_and_report_json() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        let ab_dir = dir.path().join("ab");
        write_impulse_wav(&input, 1097, 600);

        let report = process_ab(&input, &ab_dir, None, &Dsp::default()).unwrap();
        assert_eq!(report.frames, 1097);
        assert_eq!(report.modes.len(), 3);
        assert!(ab_dir.join("report.json").exists());

        let parsed: AbReport =
            serde_json::from_str(&fs::read_to_string(ab_dir.join("report.json")).unwrap()).unwrap();
        assert_eq!(parsed.modes.len(), 3);

        for (file, expected_kind) in [
            ("off.wav", DenoiserKind::Off),
            ("rnnoise.wav", DenoiserKind::Rnnoise),
            ("dfn3.wav", DenoiserKind::Dfn3),
        ] {
            let samples: Vec<f32> = WavReader::open(ab_dir.join(file))
                .unwrap()
                .into_samples::<f32>()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(samples.len(), 1097, "{file}");
            let (peak_idx, peak_val) = samples
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .unwrap();
            assert_eq!(peak_idx, 600, "{expected_kind:?} impulse shifted");
            assert!(peak_val.abs() > 0.001, "{expected_kind:?} impulse vanished");
        }

        let table = format_table(&report.modes);
        assert!(table.contains("off") && table.contains("rnnoise") && table.contains("dfn3"));
    }

    #[test]
    fn parse_attenuation_limit_bounds() {
        assert_eq!(parse_attenuation_limit("unlimited").unwrap().0, None);
        assert_eq!(parse_attenuation_limit("none").unwrap().0, None);
        assert_eq!(parse_attenuation_limit("0").unwrap().0, Some(0.0));
        assert_eq!(parse_attenuation_limit("15.5").unwrap().0, Some(15.5));
        assert_eq!(parse_attenuation_limit("60").unwrap().0, Some(60.0));
        assert!(parse_attenuation_limit("-1").is_err());
        assert!(parse_attenuation_limit("61").is_err());
        assert!(parse_attenuation_limit("NaN").is_err());
        assert!(parse_attenuation_limit("inf").is_err());
    }

    #[test]
    fn rejects_input_output_and_ab_destination_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);
        let original_bytes = fs::read(&input).unwrap();

        // Direct input == output collision (including via parent `..` traversal).
        let aliased = dir.path().join("sub").join("..").join("in.wav");
        let err = process_single(&input, &aliased, &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&input).unwrap(), original_bytes);

        // Input inside ab_dir named off.wav must not be clobbered.
        let ab_dir = dir.path().join("ab");
        fs::create_dir_all(&ab_dir).unwrap();
        let ab_input = ab_dir.join("off.wav");
        write_impulse_wav(&ab_input, 480, 50);
        let ab_orig = fs::read(&ab_input).unwrap();
        let err = process_ab(&ab_input, &ab_dir, None, &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&ab_input).unwrap(), ab_orig);
        assert!(!ab_dir.join("report.json").exists());

        // `output` colliding with another mode file in `--ab-dir` (e.g. denoiser=off, output=ab/rnnoise.wav).
        let fresh_ab = dir.path().join("ab_collide");
        let colliding_extra = fresh_ab.join("rnnoise.wav");
        let err =
            process_ab(&input, &fresh_ab, Some(&colliding_extra), &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !fresh_ab.exists(),
            "ab_dir must not be created on collision"
        );

        // `output` colliding with `report.json` in `--ab-dir`.
        let colliding_report = fresh_ab.join("report.json");
        let err =
            process_ab(&input, &fresh_ab, Some(&colliding_report), &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn wav_frame_count_guards_32bit_riff_limit() {
        assert!(validate_wav_frame_count(0).is_ok());
        assert!(validate_wav_frame_count(MAX_WAV_FLOAT32_FRAMES).is_ok());
        let err = validate_wav_frame_count(MAX_WAV_FLOAT32_FRAMES + 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(validate_wav_frame_count(usize::MAX).is_err());
    }

    #[test]
    fn rejects_hardlink_and_case_variant_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);
        let original_bytes = fs::read(&input).unwrap();

        // Hard-link to input must be rejected immediately via (dev, ino).
        let hardlink_out = dir.path().join("hardlink.wav");
        fs::hard_link(&input, &hardlink_out).unwrap();
        let err = process_single(&input, &hardlink_out, &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&input).unwrap(), original_bytes);

        // Hard-link inside --ab-dir colliding with input must be rejected.
        let ab_hl = dir.path().join("ab_hl");
        fs::create_dir_all(&ab_hl).unwrap();
        fs::hard_link(&input, ab_hl.join("dfn3.wav")).unwrap();
        let err = process_ab(&input, &ab_hl, None, &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&input).unwrap(), original_bytes);
        assert!(!ab_hl.join("report.json").exists());

        // Case-variant filename collision (`OFF.WAV` in `--ab-dir`) for non-existent destination.
        let fresh_ab = dir.path().join("ab_case");
        let case_extra = fresh_ab.join("OFF.WAV");
        let err = process_ab(&input, &fresh_ab, Some(&case_extra), &Dsp::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !fresh_ab.exists(),
            "ab_dir must not be created on case-variant collision"
        );
    }

    #[test]
    fn destination_replacement_during_render_preserves_source_and_report_consistency() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);
        let original_bytes = fs::read(&input).unwrap();

        // Case 1: Destination is swapped to a hard-link of `input` mid-render.
        // Pre-publish (dev, ino) check rejects it before publishing anything, input stays intact,
        // and no mode WAVs or report.json are published.
        let ab_swapped_input = dir.path().join("ab_swap_input");
        let dfn3_dest = ab_swapped_input.join("dfn3.wav");
        let err = process_ab_with_hooks(
            &input,
            &ab_swapped_input,
            None,
            &Dsp::default(),
            |kind| {
                if kind == DenoiserKind::Dfn3 {
                    fs::hard_link(&input, &dfn3_dest).unwrap();
                }
            },
            |_| {},
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&input).unwrap(), original_bytes);
        assert!(
            !ab_swapped_input.join("off.wav").exists(),
            "off.wav must not be published when pre-publish validation fails"
        );
        assert!(
            !ab_swapped_input.join("report.json").exists(),
            "report.json must not be written when pre-publish validation fails"
        );

        // Case 2: Destination is replaced by an unrelated file mid-render.
        // Atomic rename replaces it cleanly, source stays intact, and report.json matches rendered files.
        let ab_swapped_other = dir.path().join("ab_swap_other");
        let rnnoise_dest = ab_swapped_other.join("rnnoise.wav");
        let report = process_ab_with_hooks(
            &input,
            &ab_swapped_other,
            None,
            &Dsp::default(),
            |kind| {
                if kind == DenoiserKind::Rnnoise {
                    fs::write(&rnnoise_dest, b"stale unrelated bytes").unwrap();
                }
            },
            |_| {},
            |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(&input).unwrap(), original_bytes);
        let parsed: AbReport = serde_json::from_str(
            &fs::read_to_string(ab_swapped_other.join("report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.frames, 480);
        assert_eq!(parsed.modes.len(), 3);
        assert_eq!(report.modes.len(), 3);
        let rnnoise_samples: Vec<f32> = WavReader::open(&rnnoise_dest)
            .unwrap()
            .into_samples::<f32>()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rnnoise_samples.len(), 480);
    }

    #[test]
    fn ab_stages_complete_suite_in_0700_dir_before_publish() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);
        let ab_dir = dir.path().join("ab_staged");
        let extra = dir.path().join("extra.wav");
        let mut verified = false;

        process_ab_with_hooks(
            &input,
            &ab_dir,
            Some(&extra),
            &Dsp::default(),
            |_| {},
            |stage_dir| {
                let mode = fs::metadata(stage_dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "staging dir must be private 0700");
                for name in ["off.wav", "rnnoise.wav", "dfn3.wav", "report.json"] {
                    assert!(
                        stage_dir.join(name).is_file(),
                        "{name} must be staged before publish"
                    );
                    assert!(
                        !ab_dir.join(name).exists(),
                        "{name} must not be published before pre-publish validation"
                    );
                }
                assert!(
                    !extra.exists(),
                    "extra output must not be published before pre-publish validation"
                );
                verified = true;
            },
            |_| {},
        )
        .unwrap();

        assert!(verified);
        assert!(extra.is_file());
        assert!(ab_dir.join("report.json").is_file());
    }

    #[test]
    fn failed_rerender_over_existing_ab_dir_removes_stale_report() {
        let dir = tempfile::tempdir().unwrap();
        let input1 = dir.path().join("in1.wav");
        let input2 = dir.path().join("in2.wav");
        write_impulse_wav(&input1, 480, 100);
        write_impulse_wav(&input2, 960, 200);
        let ab_dir = dir.path().join("ab_rerender");

        // Initial successful A/B render.
        let first = process_ab(&input1, &ab_dir, None, &Dsp::default()).unwrap();
        assert_eq!(first.frames, 480);
        assert!(ab_dir.join("report.json").is_file());

        // Rerender with input2 fails mid-publish when dfn3.wav is swapped to a hard-link of input2
        // after off.wav has already been overwritten. Stale report.json must be gone.
        let dfn3_dest = ab_dir.join("dfn3.wav");
        let input2_bytes = fs::read(&input2).unwrap();
        let err = process_ab_with_hooks(
            &input2,
            &ab_dir,
            None,
            &Dsp::default(),
            |_| {},
            |_| {},
            |kind| {
                if kind == DenoiserKind::Dfn3 {
                    fs::remove_file(&dfn3_dest).unwrap();
                    fs::hard_link(&input2, &dfn3_dest).unwrap();
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&input2).unwrap(), input2_bytes);
        assert!(
            !ab_dir.join("report.json").exists(),
            "stale report.json must be removed before overwriting mode WAVs on rerender"
        );
    }

    #[test]
    fn staging_dir_replacement_with_planted_symlink_cannot_redirect_writes_or_clobber_targets() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);
        let ab_dir = dir.path().join("ab_pinned");
        let victim = dir.path().join("victim.txt");
        let victim_sentinel = b"do not clobber victim";
        fs::write(&victim, victim_sentinel).unwrap();
        let moved_aside = dir.path().join("moved_stage");

        let report = process_ab_with_hooks(
            &input,
            &ab_dir,
            None,
            &Dsp::default(),
            |kind| {
                if kind == DenoiserKind::Rnnoise {
                    // Rename the live `.omnimic-stage-*` directory away and replace its path
                    // with a decoy directory containing symlinks pointing at `victim`.
                    let stage_entry = fs::read_dir(&ab_dir)
                        .unwrap()
                        .filter_map(Result::ok)
                        .find(|e| {
                            e.file_name()
                                .to_string_lossy()
                                .starts_with(".omnimic-stage-")
                        })
                        .expect("staging dir must exist");
                    let stage_path = stage_entry.path();
                    fs::rename(&stage_path, &moved_aside).unwrap();
                    fs::create_dir(&stage_path).unwrap();
                    for name in ["rnnoise.wav", "dfn3.wav", "report.json"] {
                        symlink(&victim, stage_path.join(name)).unwrap();
                    }
                }
            },
            |_| {},
            |_| {},
        )
        .unwrap();

        assert_eq!(report.modes.len(), 3);
        assert_eq!(
            fs::read(&victim).unwrap(),
            victim_sentinel,
            "pinned stage_fd must never follow a planted symlink in a replaced staging path"
        );
        for name in ["off.wav", "rnnoise.wav", "dfn3.wav"] {
            let samples: Vec<f32> = WavReader::open(ab_dir.join(name))
                .unwrap()
                .into_samples::<f32>()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(samples.len(), 480, "{name}");
        }
        assert!(ab_dir.join("report.json").is_file());
    }

    #[test]
    fn rendered_outputs_have_0600_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);

        let single_out = dir.path().join("single.wav");
        process_single(&input, &single_out, &Dsp::default()).unwrap();
        assert_eq!(
            fs::metadata(&single_out).unwrap().permissions().mode() & 0o777,
            0o600,
            "single output must have 0600 permissions"
        );

        let ab_dir = dir.path().join("ab_perms");
        let extra_out = dir.path().join("extra.wav");
        process_ab(&input, &ab_dir, Some(&extra_out), &Dsp::default()).unwrap();
        for path in [
            ab_dir.join("off.wav"),
            ab_dir.join("rnnoise.wav"),
            ab_dir.join("dfn3.wav"),
            ab_dir.join("report.json"),
            extra_out,
        ] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} must have 0600 permissions", path.display());
        }
    }

    #[test]
    fn trailing_slash_and_dot_output_paths_are_rejected_preserving_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);
        let existing = dir.path().join("existing.wav");
        let sentinel = b"precious existing wav bytes";
        fs::write(&existing, sentinel).unwrap();

        let slash_path = PathBuf::from(format!("{}/", existing.display()));
        let dot_path = PathBuf::from(format!("{}/.", existing.display()));
        let dotdot_path = PathBuf::from(format!("{}/..", existing.display()));

        for bad in [&slash_path, &dot_path, &dotdot_path] {
            let err = process_single(&input, bad, &Dsp::default()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "single mode must reject {}",
                bad.display()
            );
            assert_eq!(
                fs::read(&existing).unwrap(),
                sentinel,
                "single mode must preserve existing.wav for {}",
                bad.display()
            );

            let ab_dir = dir.path().join("ab_bad_extra");
            let err = process_ab(&input, &ab_dir, Some(bad), &Dsp::default()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "A/B mode must reject extra output {}",
                bad.display()
            );
            assert_eq!(
                fs::read(&existing).unwrap(),
                sentinel,
                "A/B mode must preserve existing.wav for {}",
                bad.display()
            );
        }
    }

    #[test]
    fn replacing_destination_parent_dir_during_render_fails_without_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.wav");
        write_impulse_wav(&input, 480, 100);

        // Single mode: rename/replace parent directory before publish.
        let single_parent = dir.path().join("single_dir");
        fs::create_dir(&single_parent).unwrap();
        let single_moved = dir.path().join("single_dir_moved");
        let single_out = single_parent.join("out.wav");
        let err = process_single_with_hook(&input, &single_out, &Dsp::default(), |_| {
            fs::rename(&single_parent, &single_moved).unwrap();
            fs::create_dir(&single_parent).unwrap();
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !single_moved.join("out.wav").exists(),
            "must not publish into the moved directory"
        );
        assert!(
            !single_parent.join("out.wav").exists(),
            "must not publish into the replacement directory"
        );

        // A/B mode: rename/replace ab_dir before publish.
        let ab_dir = dir.path().join("ab_dir_swap");
        fs::create_dir(&ab_dir).unwrap();
        let ab_moved = dir.path().join("ab_dir_moved");
        let err = process_ab_with_hooks(
            &input,
            &ab_dir,
            None,
            &Dsp::default(),
            |_| {},
            |_| {
                fs::rename(&ab_dir, &ab_moved).unwrap();
                fs::create_dir(&ab_dir).unwrap();
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        for name in ["off.wav", "rnnoise.wav", "dfn3.wav", "report.json"] {
            assert!(
                !ab_moved.join(name).exists(),
                "must not publish {name} into moved ab_dir"
            );
            assert!(
                !ab_dir.join(name).exists(),
                "must not publish {name} into replacement ab_dir"
            );
        }
    }

    #[test]
    fn replacing_only_extra_output_parent_preserves_existing_ab_dir_and_report() {
        let dir = tempfile::tempdir().unwrap();
        let input1 = dir.path().join("in1.wav");
        let input2 = dir.path().join("in2.wav");
        write_impulse_wav(&input1, 480, 100);
        write_impulse_wav(&input2, 960, 200);

        let ab_dir = dir.path().join("ab_existing");
        process_ab(&input1, &ab_dir, None, &Dsp::default()).unwrap();

        let original_files: Vec<(&str, Vec<u8>)> =
            ["off.wav", "rnnoise.wav", "dfn3.wav", "report.json"]
                .into_iter()
                .map(|name| (name, fs::read(ab_dir.join(name)).unwrap()))
                .collect();

        let extra_parent = dir.path().join("extra_parent");
        fs::create_dir(&extra_parent).unwrap();
        let extra_moved = dir.path().join("extra_parent_moved");
        let extra_out = extra_parent.join("extra.wav");

        let err = process_ab_with_hooks(
            &input2,
            &ab_dir,
            Some(&extra_out),
            &Dsp::default(),
            |_| {},
            |_| {
                fs::rename(&extra_parent, &extra_moved).unwrap();
                fs::create_dir(&extra_parent).unwrap();
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !extra_parent.join("extra.wav").exists(),
            "must not publish extra output into replacement directory"
        );
        assert!(
            !extra_moved.join("extra.wav").exists(),
            "must not publish extra output into moved directory"
        );
        for (name, expected_bytes) in original_files {
            assert_eq!(
                fs::read(ab_dir.join(name)).unwrap(),
                expected_bytes,
                "existing {name} in ab_dir must remain completely untouched when extra output parent preflight fails"
            );
        }
    }
}
