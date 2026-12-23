//! Deterministic offline rendering. Waiting is outside AudioProcessor.
use super::*;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use omnimic_dsp::pipeline::{Pipeline, Settings};
use std::{path::Path, time::Instant};

pub type WavResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
#[derive(Debug, Clone)]
pub struct ProcessReport {
    pub denoiser: DenoiserKind,
    pub attenuation_limit_db: Option<f32>,
    pub frames: usize,
    pub rtf: f64,
    pub frame_us_p50: u64,
    pub frame_us_p95: u64,
    pub frame_us_max: u64,
    pub input_rms_dbfs: f64,
    pub output_rms_dbfs: f64,
    pub peak_dbfs: f64,
}

fn read(path: &Path) -> WavResult<Vec<f32>> {
    let mut reader = WavReader::open(path)?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels);
    if spec.sample_rate != RATE || !matches!(channels, 1 | 2) {
        return Err("expected 48 kHz mono or stereo WAV".into());
    }
    let mut pcm = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Float, 32) => reader
            .samples::<f32>()
            .map(|x| x.map(finite))
            .collect::<Result<Vec<_>, _>>()?,
        (SampleFormat::Int, bits @ (16 | 24)) => {
            let scale = (1u32 << (bits - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|x| x.map(|x| x as f32 / scale))
                .collect::<Result<Vec<_>, _>>()?
        }
        _ => return Err("expected PCM16, PCM24 or float32 WAV".into()),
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
fn rms(pcm: &[f32]) -> f64 {
    db((pcm.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / pcm.len().max(1) as f64).sqrt())
}

/// Downmix stereo by averaging channels. Write mono float32, preserving
/// source duration and compensating both model and limiter lookahead.
pub fn process_wav(
    input: impl AsRef<Path>,
    output: impl AsRef<Path>,
    config: DenoiserConfig,
) -> WavResult<ProcessReport> {
    let source = read(input.as_ref())?;
    let frames = source.len();
    let mut pipeline = Pipeline::with_processor(Settings::default(), Denoiser::new(config)?)?;
    let latency = pipeline.latency_frames();
    let hops = (frames + latency).div_ceil(BLOCK);
    let mut rendered = vec![0.; hops * BLOCK];
    rendered[..frames].copy_from_slice(&source);
    let mut times = Vec::with_capacity(hops);
    let clock = Instant::now();
    for hop in rendered.as_chunks_mut::<BLOCK>().0 {
        let start = Instant::now();
        pipeline.process(hop);
        if let Denoiser::Dfn3(worker) = pipeline.processor() {
            worker.wait_offline()?;
        }
        times.push(start.elapsed().as_micros() as u64);
    }
    let elapsed = clock.elapsed();
    let metrics = pipeline.processor().metrics();
    if metrics.faulted || metrics.missed_deadlines != 0 {
        return Err("denoiser failed during render".into());
    }
    let audio = &rendered[latency..latency + frames];
    let mut writer = WavWriter::create(
        output,
        WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        },
    )?;
    for &x in audio {
        writer.write_sample(x)?;
    }
    writer.finalize()?;
    let (frame_us_p50, frame_us_p95, frame_us_max) = metrics::stats(&times);
    Ok(ProcessReport {
        denoiser: config.kind,
        attenuation_limit_db: config.attenuation_limit_db,
        frames,
        rtf: if frames == 0 {
            0.
        } else {
            elapsed.as_secs_f64() * f64::from(RATE) / frames as f64
        },
        frame_us_p50,
        frame_us_p95,
        frame_us_max,
        input_rms_dbfs: rms(&source),
        output_rms_dbfs: rms(audio),
        peak_dbfs: db(audio.iter().map(|x| f64::from(x.abs())).fold(0., f64::max)),
    })
}

pub fn run_ab_suite(
    input: impl AsRef<Path>,
    directory: impl AsRef<Path>,
) -> WavResult<Vec<ProcessReport>> {
    let dir = directory.as_ref();
    std::fs::create_dir_all(dir)?;
    [
        ("off.wav", DenoiserKind::Off),
        ("rnnoise.wav", DenoiserKind::Rnnoise),
        ("dfn3.wav", DenoiserKind::Dfn3),
    ]
    .into_iter()
    .map(|(name, kind)| {
        process_wav(
            input.as_ref(),
            dir.join(name),
            DenoiserConfig {
                kind,
                ..Default::default()
            },
        )
    })
    .collect()
}
