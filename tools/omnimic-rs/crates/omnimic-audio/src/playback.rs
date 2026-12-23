//! Speaker/BlackHole render callback body and its sample source.
use crate::{
    backend::{AudioBackend, BackendError, Direction, PullSource},
    supervisor::{DeviceSelector, ResolveError, resolve_output},
};
use omnimic_dsp::{BLOCK, meter::Meter};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// One `AudioBuffer` viewed as interleaved samples.
pub struct BufferMut<'a> {
    pub data: &'a mut [f32],
    pub channels: usize,
}

#[derive(Default)]
pub struct PlaybackShared {
    callbacks: AtomicU64,
    samples: AtomicU64,
    /// Sum of squares of `samples`, as `f64` bits. Only the callback writes it.
    power: AtomicU64,
    meter: Meter,
}
impl PlaybackShared {
    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Acquire)
    }
    /// Mono samples rendered into the device.
    pub fn samples(&self) -> u64 {
        self.samples.load(Ordering::Relaxed)
    }
    /// Tier 1 selftest tap: sum of squares and count of all samples written to the device.
    /// The difference of two readings gives the exact level in between, however the device
    /// sizes its callbacks. A callback in progress may be missing from the count.
    pub fn energy(&self) -> (f64, u64) {
        let samples = self.samples.load(Ordering::Acquire);
        (f64::from_bits(self.power.load(Ordering::Relaxed)), samples)
    }
    /// The level of the last block written to the device.
    pub fn meter(&self) -> &Meter {
        &self.meter
    }
}

/// Callback-owned render state. It never allocates, locks or blocks.
pub struct PlaybackIo {
    source: Box<dyn PullSource>,
    shared: Arc<PlaybackShared>,
    mono: [f32; BLOCK],
}
impl PlaybackIo {
    pub fn new(source: Box<dyn PullSource>) -> (Box<Self>, Arc<PlaybackShared>) {
        let shared = Arc::new(PlaybackShared::default());
        let io = Self {
            source,
            shared: Arc::clone(&shared),
            mono: [0.; BLOCK],
        };
        (Box::new(io), shared)
    }
    /// Copy mono to every channel of every buffer.
    pub fn render(&mut self, buffers: &mut [BufferMut<'_>]) {
        let frames = |b: &BufferMut<'_>| b.data.len().checked_div(b.channels).unwrap_or(0);
        let total = buffers.iter().map(frames).max().unwrap_or(0);
        for buffer in &mut *buffers {
            buffer.data.fill(0.);
        }
        let mut done = 0;
        while done < total {
            let mono = &mut self.mono[..(total - done).min(BLOCK)];
            self.source.pull(mono);
            for sample in &mut *mono {
                if !sample.is_finite() {
                    *sample = 0.;
                }
            }
            self.shared.meter.update(mono, false);
            let power: f64 = mono.iter().map(|x| f64::from(*x).powi(2)).sum();
            let total = f64::from_bits(self.shared.power.load(Ordering::Relaxed)) + power;
            self.shared.power.store(total.to_bits(), Ordering::Relaxed);
            for buffer in buffers.iter_mut().filter(|b| b.channels > 0) {
                let output = buffer.data.chunks_exact_mut(buffer.channels).skip(done);
                for (output, &sample) in output.zip(&*mono) {
                    output.fill(sample);
                }
            }
            done += mono.len();
            self.shared
                .samples
                .fetch_add(mono.len() as u64, Ordering::Release);
        }
        self.shared.callbacks.fetch_add(1, Ordering::Release);
    }
}

/// A sample ring that renders silence, and counts it, when empty.
pub struct RingSource {
    consumer: Consumer<f32>,
    underrun_samples: Arc<AtomicU64>,
}
pub fn ring_source(capacity: usize) -> (Producer<f32>, RingSource, Arc<AtomicU64>) {
    let (producer, consumer) = RingBuffer::new(capacity);
    let underrun_samples = Arc::new(AtomicU64::new(0));
    let source = RingSource {
        consumer,
        underrun_samples: Arc::clone(&underrun_samples),
    };
    (producer, source, underrun_samples)
}
impl PullSource for RingSource {
    fn pull(&mut self, out: &mut [f32]) {
        let mut missing = 0;
        for sample in out {
            *sample = self.consumer.pop().unwrap_or_else(|_| {
                missing += 1;
                0.
            });
        }
        if missing > 0 {
            self.underrun_samples.fetch_add(missing, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SinkError {
    Resolve(ResolveError),
    Backend(BackendError),
}
impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolve(e) => e.fmt(f),
            Self::Backend(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for SinkError {}

/// Open the output with this UID. A missing device is an error: neither the default
/// output nor a device that happens to be named like the UID replaces it. Nor does a
/// device that took over the ID while this waited for a rate change.
/// Failures return the callback state for a retry.
pub fn open_sink<B: AudioBackend>(
    backend: &mut B,
    uid: &str,
    io: Box<PlaybackIo>,
) -> Result<B::Playback, (SinkError, Box<PlaybackIo>)> {
    let wanted = DeviceSelector::Uid(uid.into());
    let target = match resolve_output(backend, &wanted) {
        Ok(target) => target,
        Err(e) => return Err((SinkError::Resolve(e), io)),
    };
    let mut format = backend.check_format(target.id, Direction::Output);
    if matches!(format, Err(BackendError::Rate(_))) {
        format = backend
            .set_nominal_rate(target.id, 48_000.)
            .and_then(|()| backend.check_format(target.id, Direction::Output));
    }
    if let Err(e) = format {
        return Err((SinkError::Backend(e), io));
    }
    // The checks above only used the ID, which can change hands while they block.
    match resolve_output(backend, &wanted) {
        Ok(found) if found.id == target.id && found.transport == target.transport => {}
        Ok(_) => return Err((SinkError::Backend(BackendError::Lost), io)),
        Err(e) => return Err((SinkError::Resolve(e), io)),
    }
    backend
        .open_playback(target.id, io)
        .map_err(|(e, io)| (SinkError::Backend(e), io))
}
