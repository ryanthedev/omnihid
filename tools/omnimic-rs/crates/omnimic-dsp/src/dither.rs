//! TPDF dither and conversion to signed 16-bit PCM.
#[derive(Debug, Clone)]
pub struct Dither(u32);
impl Dither {
    /// Equal seeds give equal output. Zero, the generator's fixed point, is remapped.
    pub fn new(seed: u32) -> Self {
        Self(if seed == 0 { 0x9e37_79b9 } else { seed })
    }
    fn uniform(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        f64::from(self.0) / 4_294_967_296.
    }
    /// Triangular noise in (-1, 1) LSB.
    pub fn next_lsb(&mut self) -> f64 {
        self.uniform() - self.uniform()
    }
    /// NaN becomes silence. Out-of-range and infinite samples saturate.
    pub fn convert(&mut self, sample: f32) -> i16 {
        let noise = self.next_lsb();
        if sample.is_nan() {
            return 0;
        }
        // A float-to-integer `as` cast saturates.
        (f64::from(sample) * 32_768. + noise).round() as i16
    }
    /// Converts the shorter of the two lengths and returns the count.
    pub fn process(&mut self, input: &[f32], output: &mut [i16]) -> usize {
        for (y, x) in output.iter_mut().zip(input) {
            *y = self.convert(*x);
        }
        input.len().min(output.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deterministic_triangular_and_unbiased() {
        let (mut a, mut b) = (Dither::new(7), Dither::new(7));
        let (mut mean, mut power) = (0., 0.);
        for _ in 0..200_000 {
            let x = a.next_lsb();
            assert_eq!(x, b.next_lsb());
            assert!(x.abs() < 1.);
            mean += x / 200_000.;
            power += x * x / 200_000.;
        }
        assert!(mean.abs() < 0.005);
        assert!((power - 1. / 6.).abs() < 0.005);
        assert_ne!(Dither::new(0).next_lsb(), 0.);
    }
    #[test]
    fn extremes() {
        let mut dither = Dither::new(1);
        assert_eq!(dither.convert(f32::NAN), 0);
        assert_eq!(dither.convert(f32::INFINITY), i16::MAX);
        assert_eq!(dither.convert(f32::NEG_INFINITY), i16::MIN);
        assert_eq!(dither.convert(2.), i16::MAX);
        assert_eq!(dither.convert(-2.), i16::MIN);
    }
}
