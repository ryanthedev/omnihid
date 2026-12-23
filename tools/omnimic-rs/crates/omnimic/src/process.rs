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
    fs,
    io::{self, BufWriter, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::Instant,
};
use tempfile::TempDir;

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

/// Reject any output path that collides with `input` or with another planned destination,
/// checking `(dev, ino)` for existing paths (catching hard links and symlinks), normalized
/// paths, and case-folded `(parent, filename)` pairs (catching case-variant aliases on APFS).
fn validate_destinations(input: &Path, outputs: &[&Path]) -> io::Result<()> {
    let input_norm = normalize_path(input)?;
    let input_key = case_folded_key(&input_norm);
    let input_id = file_id(input);
    let mut seen_norms = HashSet::with_capacity(outputs.len());
    let mut seen_keys = HashSet::with_capacity(outputs.len());
    let mut seen_ids = HashSet::with_capacity(outputs.len());
    for out in outputs {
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

/// Create a private `0700` staging directory inside `parent` so sibling processes cannot
/// tamper with staged files before atomic rename.
fn create_staging_dir(parent: &Path) -> io::Result<TempDir> {
    fs::create_dir_all(parent)?;
    let dir = tempfile::Builder::new()
        .prefix(".omnimic-stage-")
        .tempdir_in(parent)?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Verify that `dest` does not currently share `(dev, ino)` with the input or any other
/// planned destination.
fn check_destination_safe(
    dest: &Path,
    input_id: Option<(u64, u64)>,
    other_destinations: &[&Path],
) -> io::Result<()> {
    if let Some(dest_id) = file_id(dest) {
        if input_id == Some(dest_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "output destination {} now shares inode with input; refusing to overwrite",
                    dest.display()
                ),
            ));
        }
        for other in other_destinations {
            if file_id(other) == Some(dest_id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "output destination {} now shares inode with {}; refusing to overwrite",
                        dest.display(),
                        other.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Re-check all planned destination `(dev, ino)` identities against `input_id` and against
/// each other before publishing any staged file.
fn check_all_destinations_safe(input_id: Option<(u64, u64)>, planned: &[&Path]) -> io::Result<()> {
    for (idx, dest) in planned.iter().enumerate() {
        let others: Vec<&Path> = planned
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (i != idx).then_some(*p))
            .collect();
        check_destination_safe(dest, input_id, &others)?;
    }
    Ok(())
}

/// Re-check that `dest` does not share `(dev, ino)` with `input_id` or `other_destinations`,
/// then atomically rename the staged file into `dest`.
fn publish_staged(
    staged: &Path,
    dest: &Path,
    input_id: Option<(u64, u64)>,
    other_destinations: &[&Path],
) -> io::Result<()> {
    check_destination_safe(dest, input_id, other_destinations)?;
    fs::rename(staged, dest)?;
    Ok(())
}

fn write_wav_file(path: &Path, audio: &[f32]) -> io::Result<()> {
    let file = fs::File::create(path)?;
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

fn write_bytes_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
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

fn render_mode(source: &[f32], output: &Path, dsp: &Dsp) -> io::Result<(Vec<f32>, ModeReport)> {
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
    let audio = rendered[latency..latency + frames].to_vec();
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
        output_rms_dbfs: rms_dbfs(&audio),
        peak_dbfs: peak_dbfs(&audio),
    };
    Ok((audio, report))
}

/// Process a single WAV file with the resolved DSP settings.
pub fn process_single(input: &Path, output: &Path, dsp: &Dsp) -> io::Result<ModeReport> {
    validate_destinations(input, &[output])?;
    let input_id = file_id(input);
    let source = read_wav(input)?;
    validate_wav_frame_count(source.len())?;
    let (audio, report) = render_mode(&source, output, dsp)?;
    let stage = create_staging_dir(parent_dir(output))?;
    let staged_wav = stage.path().join("output.wav");
    write_wav_file(&staged_wav, &audio)?;
    publish_staged(&staged_wav, output, input_id, &[])?;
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
    let input_id = file_id(input);
    let source = read_wav(input)?;
    validate_wav_frame_count(source.len())?;

    // Stage all rendered outputs inside private 0700 directories before touching any destination.
    let ab_stage = create_staging_dir(ab_dir)?;
    let extra_stage = match extra_output {
        Some(extra) => Some(create_staging_dir(parent_dir(extra))?),
        None => None,
    };
    let staged_off = ab_stage.path().join("off.wav");
    let staged_rnnoise = ab_stage.path().join("rnnoise.wav");
    let staged_dfn3 = ab_stage.path().join("dfn3.wav");
    let staged_report = ab_stage.path().join("report.json");
    let staged_extra = extra_stage.as_ref().map(|d| d.path().join("extra.wav"));

    let mut modes = Vec::with_capacity(3);
    for (staged_path, out_path, kind) in [
        (&staged_off, &off_path, DenoiserKind::Off),
        (&staged_rnnoise, &rnnoise_path, DenoiserKind::Rnnoise),
        (&staged_dfn3, &dfn3_path, DenoiserKind::Dfn3),
    ] {
        before_mode(kind);
        let mut mode_dsp = dsp.clone();
        mode_dsp.denoiser = kind;
        let (audio, report) = render_mode(&source, out_path, &mode_dsp)?;
        write_wav_file(staged_path, &audio)?;
        if let Some(ref extra_staged_path) = staged_extra
            && kind == dsp.denoiser
        {
            write_wav_file(extra_staged_path, &audio)?;
        }
        modes.push(report);
    }
    let ab = AbReport {
        input: input.display().to_string(),
        frames: source.len(),
        modes,
    };
    let json = serde_json::to_string_pretty(&ab).map_err(io::Error::other)?;
    write_bytes_file(&staged_report, format!("{json}\n").as_bytes())?;

    // Hook for verifying complete staging before any destination is touched.
    before_publish(ab_stage.path());

    // Validate all final destination (dev, ino) identities against input and each other
    // before modifying any published file.
    check_all_destinations_safe(input_id, &planned)?;

    // Remove any stale pre-existing report.json before overwriting mode WAVs so a failed
    // rerender mid-publish can never leave a stale report describing old files.
    match fs::remove_file(&report_path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    for (staged_path, out_path, kind) in [
        (&staged_off, &off_path, DenoiserKind::Off),
        (&staged_rnnoise, &rnnoise_path, DenoiserKind::Rnnoise),
        (&staged_dfn3, &dfn3_path, DenoiserKind::Dfn3),
    ] {
        before_publish_mode(kind);
        let others: Vec<&Path> = planned
            .iter()
            .copied()
            .filter(|p| *p != out_path.as_path())
            .collect();
        publish_staged(staged_path, out_path, input_id, &others)?;
    }
    if let (Some(extra), Some(extra_staged_path)) = (extra_output, staged_extra.as_deref()) {
        let extra_others: Vec<&Path> = planned.iter().copied().filter(|p| *p != extra).collect();
        publish_staged(extra_staged_path, extra, input_id, &extra_others)?;
    }

    // Publish report.json last once all WAVs are in place.
    let report_others: Vec<&Path> = planned
        .iter()
        .copied()
        .filter(|p| *p != report_path.as_path())
        .collect();
    publish_staged(&staged_report, &report_path, input_id, &report_others)?;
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
}
