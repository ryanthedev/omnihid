//! Finds where audio repeats itself, so that it can be shortened, prolonged or continued by
//! whole periods of the voice. No heap, and a bounded number of steps for every input.

/// Samples that are compared.
pub const WINDOW: usize = 480;
/// The largest number of positions that one search compares.
pub const RANGE: usize = 720;
/// The first pass looks at the mean of this many samples.
const COARSE: usize = 4;
/// Less than this variance is no sound that could be continued.
const FLAT: f32 = 100.;
/// Scores that differ by less are equally good.
const TIE: f32 = 0.02;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    pub offset: usize,
    /// 1 for equal shapes, 0 for unrelated ones.
    pub score: f32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefer {
    First,
    Last,
}

/// A sum of products in lanes, which the compiler can compute at once.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0_f32; 8];
    let ((a, rest_a), (b, rest_b)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    for (a, b) in a.iter().zip(b) {
        for (lane, (x, y)) in lanes.iter_mut().zip(a.iter().zip(b)) {
            *lane += x * y;
        }
    }
    let rest: f32 = rest_a.iter().zip(rest_b).map(|(x, y)| x * y).sum();
    lanes.iter().sum::<f32>() + rest
}
fn score(reference: &[f32], power: f32, candidate: &[f32]) -> f32 {
    let candidate = &candidate[..reference.len()];
    let scale = (power * dot(candidate, candidate)).sqrt();
    if scale > 0. {
        dot(reference, candidate) / scale
    } else {
        0.
    }
}
pub fn is_flat(x: &[f32]) -> bool {
    let n = x.len().max(1) as f32;
    let mean = x.iter().sum::<f32>() / n;
    x.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / n < FLAT
}

/// The offset in `candidates` from which on they resemble `reference` most, or `None` if it is
/// flat. Of equally good ones it takes the one that is preferred.
pub fn align(reference: &[f32], candidates: &[f32], prefer: Prefer) -> Option<Match> {
    let last = candidates.len().checked_sub(reference.len())?;
    assert!(reference.len() <= WINDOW && last <= RANGE);
    if is_flat(reference) {
        return None;
    }
    let mut buffers = ([0.; WINDOW / COARSE], [0.; (WINDOW + RANGE) / COARSE]);
    let coarse_reference = shrink(reference, &mut buffers.0);
    let coarse = shrink(candidates, &mut buffers.1);
    let mut scores = [0.; RANGE / COARSE + 1];
    let power = dot(coarse_reference, coarse_reference);
    let count = (coarse.len() + 1).saturating_sub(coarse_reference.len());
    let scores = &mut scores[..count];
    for (offset, s) in scores.iter_mut().enumerate() {
        *s = score(coarse_reference, power, &coarse[offset..]);
    }
    let best = scores.iter().copied().fold(f32::MIN, f32::max);
    let good = |s: &f32| *s >= best - TIE;
    let mut at = match prefer {
        Prefer::First => scores.iter().position(good)?,
        Prefer::Last => scores.iter().rposition(good)?,
    };
    // That may be the slope of a peak, so climb it.
    loop {
        let here = scores[at];
        if scores.get(at + 1).is_some_and(|s| *s > here) {
            at += 1;
        } else if at > 0 && scores[at - 1] > here {
            at -= 1;
        } else {
            break;
        }
    }
    let power = dot(reference, reference);
    let from = (at * COARSE).saturating_sub(COARSE);
    (from..=(at * COARSE + COARSE).min(last))
        .map(|offset| Match {
            offset,
            score: score(reference, power, &candidates[offset..]),
        })
        .max_by(|a, b| a.score.total_cmp(&b.score))
}
fn shrink<'a>(x: &[f32], out: &'a mut [f32]) -> &'a [f32] {
    let (chunks, _) = x.as_chunks::<COARSE>();
    for (out, chunk) in out.iter_mut().zip(chunks) {
        *out = chunk.iter().sum::<f32>() / COARSE as f32;
    }
    &out[..chunks.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(period: usize) -> Vec<f32> {
        let phase = |n: usize| std::f32::consts::TAU * (n % period) as f32 / period as f32;
        let sample = |n| 4000. * phase(n).sin() + 2000. * (3. * phase(n)).cos();
        (0..WINDOW + RANGE).map(sample).collect()
    }
    #[test]
    fn finds_every_period_of_a_voice() {
        for period in [121, 217, 333, 480, 700] {
            let voice = voice(period);
            let reference = &voice[40..40 + WINDOW];
            let first = align(reference, &voice, Prefer::First).unwrap();
            assert_eq!(first.offset, 40, "{period}");
            assert!(first.score > 0.999);
            let last = align(reference, &voice, Prefer::Last).unwrap();
            assert_eq!((last.offset - 40) % period, 0, "{period}");
            assert!(last.offset + period > RANGE);
        }
    }
    #[test]
    fn silence_resembles_nothing() {
        assert_eq!(
            align(&[1000.; 480], &[1000.; 960], Prefer::First),
            None,
            "a constant has no period"
        );
        let found = align(&voice(200)[..480], &[0.; 960], Prefer::First).unwrap();
        assert_eq!(found.score, 0.);
        assert_eq!(align(&[1.; 480], &[1.; 479], Prefer::First), None);
    }
}
