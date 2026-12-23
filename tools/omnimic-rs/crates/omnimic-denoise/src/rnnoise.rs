use super::*;
use nnnoiseless::DenoiseState;
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    cell::Cell,
    thread,
    time::{Duration, Instant},
};

type State = Box<DenoiseState<'static>>;
thread_local!(static READY:Cell<bool>=const{Cell::new(false)});

/// Call on the processing thread before switching to real-time scheduling.
/// easyfft caches both plans and scratch buffers in thread-local storage.
pub fn warm_rnnoise_thread() {
    if !READY.get() {
        DenoiseState::new().process_frame(&mut [0.; BLOCK], &[1000.; BLOCK]);
        READY.set(true);
    }
}

pub struct RnnoiseProcessor {
    state: State,
    fresh: Consumer<State>,
    retired: Producer<State>,
    dry: Box<Hop>,
    pending: bool,
    dirty: bool,
    mix: f32,
    timings: Box<metrics::Timings>,
    metrics: DenoiserMetrics,
}
impl RnnoiseProcessor {
    pub fn new(config: DenoiserConfig) -> Result<Self, PrepareError> {
        config.validate()?;
        warm_rnnoise_thread();
        const CAP: usize = 16;
        let (mut supply, fresh) = RingBuffer::new(CAP);
        let (retired, mut recycle) = RingBuffer::new(CAP);
        for _ in 0..CAP {
            supply.push(DenoiseState::new()).unwrap();
        }
        thread::Builder::new()
            .name("rnnoise-reset".into())
            .spawn(move || {
                while !supply.is_abandoned() {
                    if let Ok(old) = recycle.pop() {
                        drop(old);
                        // Every retired state corresponds to one free supply slot.
                        supply.push(DenoiseState::new()).unwrap();
                    } else {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            })
            .map_err(error)?;
        Ok(Self {
            state: DenoiseState::new(),
            fresh,
            retired,
            dry: Box::new([0.; BLOCK]),
            pending: false,
            dirty: false,
            mix: config.mix,
            timings: Box::default(),
            metrics: Default::default(),
        })
    }
    pub fn metrics(&self) -> DenoiserMetrics {
        self.timings.snapshot(self.metrics.clone())
    }
    pub fn health(&self) -> DenoiserHealth {
        DenoiserHealth {
            missed_deadlines: self.metrics.missed_deadlines,
            overloads: self.metrics.overloads,
            worker_restarts: self.metrics.worker_restarts,
            faulted: self.metrics.faulted,
        }
    }
}
impl AudioProcessor for RnnoiseProcessor {
    fn prepare(&mut self, spec: StreamSpec) -> Result<(), PrepareError> {
        check(spec)?;
        warm_rnnoise_thread();
        Ok(())
    }
    fn reset(&mut self) {
        self.dry.fill(0.);
        if self.dirty {
            // Derived Clone copies Vec buffers and allocates. Move only box handles here.
            if let Ok(next) = self.fresh.pop() {
                self.retired
                    .push(std::mem::replace(&mut self.state, next))
                    .unwrap();
                self.dirty = false;
            }
            self.pending = self.dirty;
        }
    }
    fn latency_frames(&self) -> usize {
        BLOCK
    }
    fn process(&mut self, pcm: &mut [f32]) {
        if self.pending {
            self.reset();
        }
        if self.pending || !READY.get() || pcm.len() != BLOCK {
            self.metrics.faulted = true;
            self.metrics.overloads += 1;
            self.metrics.missed_deadlines += 1;
            pcm.fill(0.);
            self.reset();
            return;
        }
        let input = normalized(pcm);
        let scaled = input.map(|x| (x * 32768.).min(32767.));
        let start = Instant::now();
        self.state.process_frame(pcm, &scaled);
        self.timings.record(start.elapsed().as_micros() as u64);
        self.dirty = true;
        self.metrics.faulted = false;
        for (sample, dry) in pcm.iter_mut().zip(self.dry.iter()) {
            *sample = blend(*dry, finite(*sample / 32768.), self.mix);
        }
        *self.dry = input;
    }
}
