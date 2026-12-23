//! A producer and a device on a scripted clock.
use omnimic_ring::*;

pub const NS_PER_SAMPLE: f64 = 1e9 / 48_000.;

pub struct Rig {
    pub writer: RingWriter,
    pub reader: RingReader,
    pub gate: GateEngine,
    /// Awake time, and time slept.
    pub awake_ns: u64,
    pub slept_ns: u64,
    /// The device's current sample time.
    pub device: i64,
}
#[allow(dead_code)] // Each test crate uses a part.
impl Rig {
    pub fn new() -> Self {
        let (mut writer, reader) = heap_ring_for_test(7);
        writer.set_fence(1, true);
        Self {
            writer,
            reader,
            gate: GateEngine::new(),
            awake_ns: 1_000_000_000,
            slept_ns: 0,
            // Not related to ring positions.
            device: 1_000_003,
        }
    }
    pub fn now(&self) -> Moment {
        let continuous = self.awake_ns + self.slept_ns;
        Moment::from_readings(self.awake_ns, continuous, self.awake_ns)
    }
    pub fn write(&mut self, samples: &[f32]) {
        let now = self.now().continuous_ns();
        self.writer.write_samples(samples, now);
    }
    /// Let the device run for `frames` while the producer writes `sample(position)`.
    pub fn run(&mut self, frames: usize, sample: impl Fn(u64) -> f32) {
        let start = self.writer.write_pos();
        let block: Vec<f32> = (start..start + frames as u64).map(sample).collect();
        self.pass(frames);
        self.write(&block);
    }
    /// Let the device run without the producer.
    pub fn pass(&mut self, frames: usize) {
        self.device += frames as i64;
        self.awake_ns += (frames as f64 * NS_PER_SAMPLE) as u64;
    }
    /// Read the `frames` that end `back` samples ago.
    pub fn read_at(&self, client: &Client, frames: usize, back: usize) -> Vec<f32> {
        let cycle = Cycle {
            input_sample_time: self.device - back as i64 - frames as i64,
            current_sample_time: self.device,
        };
        let mut out = vec![f32::NAN; frames];
        self.gate
            .read_cycle(client, Some(&self.reader), cycle, &self.now(), &mut out);
        out
    }
    pub fn read(&self, client: &Client, frames: usize) -> Vec<f32> {
        self.read_at(client, frames, 0)
    }
    /// Run in steps of `frames` until the gate is open and `client` hears the full level.
    pub fn settle(&mut self, client: &Client, frames: usize, sample: impl Fn(u64) -> f32 + Copy) {
        for _ in 0..(2 * 960 + 2 * 96) / frames + 3 {
            self.run(frames, sample);
            self.read(client, frames);
        }
        assert!(self.gate.is_open());
    }
}

#[allow(dead_code)]
pub fn is_silent(out: &[f32]) -> bool {
    // Rejects minus zero, too.
    out.iter().all(|x| x.to_bits() == 0)
}
/// Check a fall from `level` that reaches exactly zero after 96 samples.
#[allow(dead_code)]
pub fn assert_release(out: &[f32], level: f32) {
    assert!(out[0].abs() < level.abs() && out[0].abs() > level.abs() * 0.98);
    for (n, x) in out[..96].iter().enumerate() {
        let expected = level * (95 - n) as f32 / 96.;
        assert!((x - expected).abs() < 1e-6, "{n}: {x} != {expected}");
    }
    assert!(out[..96].windows(2).all(|w| w[1].abs() <= w[0].abs()));
    assert!(is_silent(&out[95..]));
}
