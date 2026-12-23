use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use omnimic_denoise::{wav::*, *};

#[test]
fn aligned_even_at_the_last_sample() {
    let dir = tempfile::tempdir().unwrap();
    for (bits, channels, format) in [
        (16, 1, SampleFormat::Int),
        (24, 2, SampleFormat::Int),
        (32, 1, SampleFormat::Float),
    ] {
        let path = dir.path().join("input.wav");
        let mut w = WavWriter::create(
            &path,
            WavSpec {
                bits_per_sample: bits,
                channels,
                sample_format: format,
                sample_rate: 48000,
            },
        )
        .unwrap();
        for i in 0..1097 {
            let value = if i == 1096 { 0.5 } else { 0. };
            for _ in 0..channels {
                if bits == 32 {
                    w.write_sample(value).unwrap()
                } else {
                    w.write_sample((value * (1u32 << (bits - 1)) as f32) as i32)
                        .unwrap()
                }
            }
        }
        w.finalize().unwrap();
        let reports = if bits == 24 {
            let reports = run_ab_suite(&path, dir.path()).unwrap();
            assert_eq!(reports.len(), 3);
            reports
        } else {
            vec![process_wav(&path, dir.path().join("off.wav"), DenoiserConfig::default()).unwrap()]
        };
        for report in reports {
            let kind = report.denoiser;
            let out = dir.path().join(match kind {
                DenoiserKind::Off => "off.wav",
                DenoiserKind::Rnnoise => "rnnoise.wav",
                DenoiserKind::Dfn3 => "dfn3.wav",
            });
            assert!(
                report.frame_us_p50 <= report.frame_us_p95
                    && report.frame_us_p95 <= report.frame_us_max
            );
            assert!(
                report.rtf.is_finite()
                    && report.input_rms_dbfs.is_finite()
                    && report.output_rms_dbfs.is_finite()
            );
            assert_eq!(report.frames, 1097);
            let samples = WavReader::open(&out)
                .unwrap()
                .into_samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(samples.len(), 1097);
            assert!(samples[1096].abs() > 0.001);
            assert!(
                samples[..1096]
                    .iter()
                    .all(|x| x.abs() < samples[1096].abs())
            );
            if kind == DenoiserKind::Off {
                assert_eq!(samples[1096], 0.5);
            }
        }
    }
}
