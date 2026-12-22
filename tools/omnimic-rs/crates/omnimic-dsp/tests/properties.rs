use omnimic_dsp::{
    biquad::Highpass,
    dither::Dither,
    fade::crossfade,
    frozen::FrozenDetector,
    gain::Gain,
    limiter::{LOOKAHEAD, Limiter},
    pipeline::{Pipeline, Settings},
    resample::Resampler,
};
use proptest::{collection::vec, prelude::*};

/// Runs `process` once over everything, then over random pieces, and compares bits.
fn same_in_pieces<S>(
    input: &[f32],
    cuts: &[usize],
    make: impl Fn() -> S,
    process: impl Fn(&mut S, &mut [f32]),
) {
    let mut whole = input.to_vec();
    process(&mut make(), &mut whole);
    let mut pieces = input.to_vec();
    let mut stage = make();
    let mut rest = pieces.as_mut_slice();
    for cut in cuts.iter().cycle() {
        if rest.is_empty() {
            break;
        }
        let (head, tail) = rest.split_at_mut((*cut).min(rest.len()));
        process(&mut stage, head);
        rest = tail;
    }
    let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    assert_eq!(bits(&whole), bits(&pieces));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn stages_do_not_depend_on_block_size(
        input in vec(-4f32..4., 1..3_000),
        cuts in vec(1usize..700, 1..8),
    ) {
        same_in_pieces(&input, &cuts, || Highpass::new(80.), |s, x| s.process(x));
        same_in_pieces(&input, &cuts, || Limiter::new(-1.), |s, x| s.process(x));
        same_in_pieces(&input, &cuts, || {
            let mut gain = Gain::new(0.);
            gain.set_db(12.);
            gain
        }, |s, x| s.process(x));
        same_in_pieces(&input, &cuts, || Pipeline::new(Settings {
            gain_db: 9.,
            hpf_hz: 100.,
            limiter_ceiling_dbfs: -3.,
        }), |s, x| s.process(x));
    }

    #[test]
    fn limiter_bounds_without_its_clamp(
        input in vec(prop_oneof![8 => -1f32..1., 1 => -20f32..20., 1 => any::<f32>()], 1..4_000),
        ceiling in -6f64..-0.1,
    ) {
        let mut limiter = Limiter::new(ceiling);
        let mut output = input;
        output.resize(output.len() + LOOKAHEAD, 0.);
        limiter.process(&mut output);
        prop_assert_eq!(limiter.clamp_hits(), 0);
        prop_assert!(output.iter().all(|y| y.abs() <= limiter.ceiling()));
    }

    #[test]
    fn default_pipeline_is_bit_transparent(input in vec(-0.89f32..0.89, 241..3_000)) {
        let mut output = input.clone();
        let mut pipeline = Pipeline::new(Settings::default());
        pipeline.process(&mut output);
        prop_assert!(output[..LOOKAHEAD].iter().all(|y| *y == 0.));
        for (x, y) in input.iter().zip(&output[LOOKAHEAD..]) {
            prop_assert_eq!(x.to_bits(), y.to_bits());
        }
    }

    #[test]
    fn pipeline_survives_any_bits(
        input in vec(any::<u32>().prop_map(f32::from_bits), 1..2_000),
        gain_db in any::<f64>(),
        hpf_hz in prop_oneof![Just(0.), 20f64..300.],
    ) {
        let settings = Settings { gain_db, hpf_hz, ..Settings::default() };
        let mut pipeline = Pipeline::new(settings);
        let mut output = input;
        pipeline.process(&mut output);
        let ceiling = pipeline.limiter().ceiling();
        prop_assert!(output.iter().all(|y| y.abs() <= ceiling));
        prop_assert_eq!(pipeline.limiter().clamp_hits(), 0);
    }

    #[test]
    fn reset_equals_a_new_pipeline(old in vec(-4f32..4., 1..1_000), new in vec(-4f32..4., 1..1_000)) {
        let settings = Settings { gain_db: 6., hpf_hz: 80., limiter_ceiling_dbfs: -1. };
        let mut used = Pipeline::new(settings);
        used.process(&mut old.clone());
        used.reset();
        let (mut a, mut b) = (new.clone(), new);
        used.process(&mut a);
        Pipeline::new(settings).process(&mut b);
        prop_assert_eq!(a, b);
    }

    #[test]
    fn resampler_does_not_depend_on_block_size(
        input in vec(-1f32..1., 1..3_000),
        ppm in -1_000f64..1_000.,
        cuts in vec((1usize..300, 1usize..300), 1..8),
    ) {
        let mut whole = vec![0.; input.len() + 8];
        let mut resampler = Resampler::new();
        resampler.drift().set_ppm(ppm);
        let done = resampler.process(&input, &mut whole);
        prop_assert_eq!(done.read, input.len());

        let mut pieces = vec![0.; whole.len()];
        let mut resampler = Resampler::new();
        resampler.drift().set_ppm(ppm);
        let (mut read, mut written) = (0, 0);
        for (i, o) in cuts.iter().cycle() {
            let progress = resampler.process(
                &input[read..(read + i).min(input.len())],
                &mut pieces[written..(written + o).min(done.written)],
            );
            read += progress.read;
            written += progress.written;
            if written == done.written {
                break;
            }
        }
        prop_assert_eq!(&whole[..done.written], &pieces[..done.written]);
    }

    #[test]
    fn dither_error_is_bounded(x in -0.99f32..0.99, seed in any::<u32>()) {
        let y = f64::from(Dither::new(seed).convert(x));
        prop_assert!((y - f64::from(x) * 32_768.).abs() <= 1.5);
    }

    #[test]
    fn crossfade_stays_between_its_inputs(old in vec(-1f32..1., 1..200), new in vec(-1f32..1., 1..200)) {
        let mut out = new.clone();
        crossfade(&old, &mut out);
        for ((y, a), b) in out.iter().zip(&old).zip(&new) {
            prop_assert!(*y >= a.min(*b) - 1e-6 && *y <= a.max(*b) + 1e-6);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    #[test]
    fn any_loop_is_detected_and_live_audio_is_not(
        period in 16usize..=245_760,
        seed in any::<u32>(),
    ) {
        let mut dither = Dither::new(seed);
        let block: Vec<f32> = (0..period).map(|_| dither.next_lsb() as f32).collect();
        let mut detector = FrozenDetector::new();
        for x in &block {
            prop_assert!(detector.push(*x).is_none());
        }
        let found = block.iter().cycle().take(12_000).filter_map(|x| detector.push(*x)).last();
        prop_assert_eq!(found.map(|f| f.period), Some(period as u32));
    }

    #[test]
    fn loops_of_recurring_tiles_are_detected(
        order in vec(0usize..5, 20..600),
        tile_len in 40usize..400,
        seed in any::<u32>(),
    ) {
        let mut dither = Dither::new(seed);
        let tiles: Vec<f32> = (0..5 * tile_len).map(|_| dither.next_lsb() as f32).collect();
        let block: Vec<f32> = order
            .iter()
            .flat_map(|t| &tiles[t * tile_len..(t + 1) * tile_len])
            .copied()
            .collect();
        let input: Vec<f32> =
            block.iter().copied().cycle().take(block.len() + 10_600).collect();
        let mut detector = FrozenDetector::new();
        let found = input.iter().filter_map(|x| detector.push(*x)).last();
        let period = found.map_or(0, |f| f.period as usize);
        prop_assert!((16..=block.len()).contains(&period), "period {}", period);
        let start = input.len() - 9_600;
        prop_assert_eq!(&input[start..], &input[start - period..input.len() - period]);
    }
}
