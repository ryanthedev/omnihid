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
    fs, io,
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

/// Reject any output path that collides with `input` or with another planned destination.
fn validate_destinations(input: &Path, outputs: &[&Path]) -> io::Result<()> {
    let input_norm = normalize_path(input)?;
    let mut seen = HashSet::with_capacity(outputs.len());
    for out in outputs {
        let out_norm = normalize_path(out)?;
        if out_norm == input_norm {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "output path {} collides with input {}",
                    out.display(),
                    input.display()
                ),
            ));
        }
        if !seen.insert(out_norm) {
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

fn render_samples(source: &[f32], output: &Path, dsp: &Dsp) -> io::Result<ModeReport> {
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
    let audio = &rendered[latency..latency + frames];
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut writer = WavWriter::create(
        output,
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
    let (frame_us_p50, frame_us_p95, frame_us_max) = percentiles(&times);
    Ok(ModeReport {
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
    })
}

/// Process a single WAV file with the resolved DSP settings.
pub fn process_single(input: &Path, output: &Path, dsp: &Dsp) -> io::Result<ModeReport> {
    validate_destinations(input, &[output])?;
    let source = read_wav(input)?;
    validate_wav_frame_count(source.len())?;
    render_samples(&source, output, dsp)
}

/// Render latency-compensated, sample-aligned `off.wav`, `rnnoise.wav`, `dfn3.wav`,
/// and `report.json` in one pass into `ab_dir`. If `extra_output` is also provided,
/// copies the rendered file matching `dsp.denoiser` to `extra_output`.
pub fn process_ab(
    input: &Path,
    ab_dir: &Path,
    extra_output: Option<&Path>,
    dsp: &Dsp,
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
    let source = read_wav(input)?;
    validate_wav_frame_count(source.len())?;
    fs::create_dir_all(ab_dir)?;
    let mut modes = Vec::with_capacity(3);
    for (out_path, kind) in [
        (&off_path, DenoiserKind::Off),
        (&rnnoise_path, DenoiserKind::Rnnoise),
        (&dfn3_path, DenoiserKind::Dfn3),
    ] {
        let mut mode_dsp = dsp.clone();
        mode_dsp.denoiser = kind;
        let report = render_samples(&source, out_path, &mode_dsp)?;
        if let Some(extra) = extra_output
            && kind == dsp.denoiser
        {
            if let Some(parent) = extra.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::copy(out_path, extra)?;
        }
        modes.push(report);
    }
    let ab = AbReport {
        input: input.display().to_string(),
        frames: source.len(),
        modes,
    };
    let json = serde_json::to_string_pretty(&ab).map_err(io::Error::other)?;
    fs::write(&report_path, format!("{json}\n"))?;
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
}
