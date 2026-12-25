//! Tract's TValue owns Rc tensors. Each model stays on its construction
//! thread. Only the exclusive SPSC endpoints move to the pristine standby.
use super::*;
use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};
use omnimic_dsp::fade::{FADE, crossfade};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::*},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

struct Packet {
    epoch: u64,
    seq: u64,
    pcm: Hop,
}
struct Ports {
    pending: Option<Packet>,
    input: Consumer<Packet>,
    output: Producer<Packet>,
}
#[derive(Default)]
struct Shared {
    epoch: AtomicU64,
    ack: AtomicU64,
    stop: AtomicBool,
    failed: AtomicBool,
    #[cfg(test)]
    hold_rebuild: AtomicBool,
    #[cfg(test)]
    builds: tests::Scheduled,
    #[cfg(test)]
    serving: tests::Scheduled,
    dropped: AtomicU64,
    timings: metrics::Timings,
}
fn build(limit: Option<f32>) -> Result<DfTract, PrepareError> {
    #[cfg(target_vendor = "apple")]
    {
        // SAFETY: the call sets only this thread's QoS, with no pointer arguments.
        let status = unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
        };
        if status != 0 {
            return Err(error(std::io::Error::from_raw_os_error(status)));
        }
    }
    let params = RuntimeParams::default().with_atten_lim(limit.unwrap_or(100.));
    let mut model =
        DfTract::new(DfParams::default(), &params).map_err(|e| error(format!("{e:#}")))?;
    if model.sr != RATE as usize
        || model.hop_size != BLOCK
        || model.fft_size + model.lookahead * BLOCK != 4 * BLOCK
    {
        return Err(error("unexpected DFN3 geometry"));
    }
    // Upstream treats limits below .01 as immediate passthrough. Keep
    // synthesis and lookahead active for the entire configured range.
    if let Some(db) = limit.filter(|db| *db < 0.01) {
        model.atten_lim = Some(10f32.powf(-db / 20.));
    }
    Ok(model)
}

fn serve(
    model: &mut DfTract,
    ports: &mut Ports,
    shared: &Shared,
    mut epoch: u64,
) -> Result<(), PrepareError> {
    let mut dirty = false;
    shared.ack.store(epoch, Release);
    while !shared.stop.load(Acquire) {
        let requested = shared.epoch.load(Acquire);
        if requested != epoch {
            if dirty {
                break;
            }
            epoch = requested;
            shared.ack.store(epoch, Release);
        }
        let Some(mut packet) = ports.pending.take().or_else(|| ports.input.pop().ok()) else {
            thread::sleep(Duration::from_micros(100));
            continue;
        };
        // A reset can race the pop. Preserve a new epoch's first packet.
        if packet.epoch != epoch {
            if packet.epoch == shared.epoch.load(Acquire) {
                ports.pending = Some(packet);
            }
            continue;
        }
        // Even silence can advance recurrent state. Keep a fresh model untouched
        // until the first signal, then process every hop to preserve its tail.
        if dirty || packet.pcm.iter().any(|&x| x != 0.) {
            dirty = true;
            let mut output = [0.; BLOCK];
            let start = Instant::now();
            model
                .process(
                    ArrayView2::from_shape((1, BLOCK), &packet.pcm).map_err(error)?,
                    ArrayViewMut2::from_shape((1, BLOCK), &mut output).map_err(error)?,
                )
                .map_err(error)?;
            shared.timings.record(start.elapsed().as_micros() as u64);
            if !output.iter().all(|x| x.is_finite()) {
                return Err(error("non-finite DFN3 output"));
            }
            packet.pcm = output;
        } else {
            packet.pcm.fill(0.);
        }
        if shared.epoch.load(Acquire) == epoch && ports.output.push(packet).is_err() {
            // The RT side detects missing sequence numbers at the next deadline.
            shared.dropped.fetch_add(1, Relaxed);
        }
    }
    Ok(())
}

/// Build a model, wait for the ports, and serve until a new epoch needs a pristine model.
fn life(
    shared: &Shared,
    limit: Option<f32>,
    rx: &mpsc::Receiver<Ports>,
    tx: &mpsc::Sender<Ports>,
    ready: &mpsc::Sender<Result<(), PrepareError>>,
    realtime: Option<&dyn Realtime>,
) -> Result<(), PrepareError> {
    let mut model = build(limit)?;
    #[cfg(test)]
    shared.builds.count();
    // Nobody listens after the first life.
    let _ = ready.send(Ok(()));
    // Already real-time while on standby, so that a busy Mac cannot delay the takeover.
    if let Some(realtime) = realtime {
        realtime.enter();
    }
    let served = (|| {
        while !shared.stop.load(Acquire) {
            let mut ports = match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(p) => p,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(e) => return Err(error(e)),
            };
            #[cfg(test)]
            shared.serving.count();
            let epoch = shared.epoch.load(Acquire);
            serve(&mut model, &mut ports, shared, epoch)?;
            if !shared.stop.load(Acquire) {
                tx.send(ports).map_err(error)?;
            }
            break;
        }
        Ok(())
    })();
    // Freeing a model takes long, too.
    if let Some(realtime) = realtime {
        realtime.leave();
    }
    served
}

/// Every model gets a new thread. Once a thread was real-time it can never have a QoS class
/// again, and building takes far longer than a real-time thread may run.
fn worker(
    name: &str,
    shared: &Shared,
    limit: Option<f32>,
    rx: mpsc::Receiver<Ports>,
    tx: mpsc::Sender<Ports>,
    ready: mpsc::Sender<Result<(), PrepareError>>,
    realtime: Option<Arc<dyn Realtime>>,
) {
    let mut rx = rx;
    let mut run = || -> Result<(), PrepareError> {
        while !shared.stop.load(Acquire) {
            let (rx, tx, ready, realtime) = (&mut rx, &tx, &ready, realtime.as_deref());
            thread::scope(|scope| {
                thread::Builder::new()
                    .name(name.into())
                    .stack_size(8 << 20)
                    .spawn_scoped(scope, move || life(shared, limit, rx, tx, ready, realtime))
                    .map_err(error)?
                    .join()
                    .unwrap_or_else(|_| Err(error("DFN3 worker panicked")))
            })?;
            #[cfg(test)]
            while shared.hold_rebuild.load(Acquire) && !shared.stop.load(Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    };
    if let Err(e) = run() {
        shared.failed.store(true, Release);
        let _ = ready.send(Err(e));
    }
}

pub struct AsyncDfn3Processor {
    config: DenoiserConfig,
    shared: Arc<Shared>,
    input: Producer<Packet>,
    output: Consumer<Packet>,
    dry: Box<[Hop; 4]>,
    dry_index: usize,
    seq: u64,
    awaiting_seq: Option<u64>,
    streak: u8,
    /// Whether the last hop was filtered. Otherwise its stand-in was heard.
    filtered: bool,
    /// How the last filtered hop differed from its stand-in at the end, newest sample first.
    difference: Box<[f32; FADE]>,
    metrics: DenoiserMetrics,
}
impl Drop for AsyncDfn3Processor {
    fn drop(&mut self) {
        self.shared.stop.store(true, Release);
    }
}
impl AsyncDfn3Processor {
    /// `realtime` schedules the thread of a finished model. Offline rendering has none.
    pub fn new(
        config: DenoiserConfig,
        realtime: Option<Arc<dyn Realtime>>,
    ) -> Result<Self, PrepareError> {
        config.validate()?;
        let (input, rx) = RingBuffer::new(4);
        let (tx, output) = RingBuffer::new(4);
        let shared = Arc::new(Shared {
            ack: AtomicU64::new(u64::MAX),
            ..Shared::default()
        });
        // If the gain rounds to unity, upstream passes through without
        // lookahead. Select our four-hop delayed input in that case.
        let mut config = config;
        if config
            .attenuation_limit_db
            .is_some_and(|db| 10f32.powf(-db / 20.) == 1.)
        {
            config.mix = 0.;
        }
        let processor = Self {
            config,
            shared: shared.clone(),
            input,
            output,
            dry: Box::new([[0.; BLOCK]; 4]),
            dry_index: 0,
            seq: 0,
            awaiting_seq: None,
            streak: 0,
            filtered: false,
            difference: Box::new([0.; FADE]),
            metrics: Default::default(),
        };
        let (a, ar) = mpsc::channel();
        let (b, br) = mpsc::channel();
        a.send(Ports {
            input: rx,
            output: tx,
            pending: None,
        })
        .map_err(error)?;
        for (i, (rx, tx)) in [(ar, b), (br, a)].into_iter().enumerate() {
            let state = shared.clone();
            let realtime = realtime.clone();
            let (ready, wait) = mpsc::channel();
            let name = format!("dfn3-{i}");
            let limit = config.attenuation_limit_db;
            thread::Builder::new()
                .name(format!("{name}-lives"))
                .spawn(move || worker(&name, &state, limit, rx, tx, ready, realtime))
                .map_err(error)?;
            wait.recv().map_err(error)??;
        }
        Ok(processor)
    }
    // A worker restart preserves the independent delayed-dry timeline.
    // A route reset also erases that timeline before accepting new audio.
    fn fence(&mut self) {
        self.shared.epoch.fetch_add(1, AcqRel);
        self.seq = 0;
        self.awaiting_seq = None;
        self.streak = 0;
        let n = self.output.slots();
        if let Ok(chunk) = self.output.read_chunk(n) {
            chunk.commit_all()
        }
    }
    /// What is heard at the moment of `dry` when there is no filtered audio.
    fn stand_in(&self, dry: &Hop) -> Hop {
        match self.config.overload_policy {
            OverloadPolicy::Silence => [0.; BLOCK],
            OverloadPolicy::DelayedDry => *dry,
        }
    }
    /// Filtered audio for this hop does not exist, so mirror how it last differed from the
    /// stand-in and fade that out. The voice in the stand-in itself stays untouched.
    fn unavailable(&mut self, pcm: &mut [f32], dry: &Hop) {
        let stand_in = self.stand_in(dry);
        pcm.copy_from_slice(&stand_in);
        if std::mem::take(&mut self.filtered) {
            let old: [f32; FADE] = std::array::from_fn(|i| stand_in[i] + self.difference[i]);
            crossfade(&old, pcm);
        }
    }
    fn available(&mut self, pcm: &mut [f32], dry: &Hop, wet: &Hop) {
        let stand_in = self.stand_in(dry);
        for ((x, w), d) in pcm.iter_mut().zip(wet).zip(dry) {
            *x = blend(*d, *w, self.config.mix)
        }
        if !std::mem::replace(&mut self.filtered, true) {
            crossfade(&stand_in, pcm);
        }
        *self.difference = std::array::from_fn(|i| {
            let i = BLOCK - 1 - i;
            pcm[i] - stand_in[i]
        });
    }
    pub fn metrics(&self) -> DenoiserMetrics {
        let mut metrics = self.metrics.clone();
        metrics.faulted |= self.shared.failed.load(Acquire);
        metrics.overloads += self.shared.dropped.load(Relaxed);
        self.shared.timings.snapshot(metrics)
    }
    pub fn health(&self) -> DenoiserHealth {
        DenoiserHealth {
            missed_deadlines: self.metrics.missed_deadlines,
            overloads: self.metrics.overloads + self.shared.dropped.load(Relaxed),
            worker_restarts: self.metrics.worker_restarts,
            faulted: self.metrics.faulted || self.shared.failed.load(Acquire),
        }
    }
    /// Whether an asynchronous hop is in flight and its matching result is not yet in the output ring.
    /// Zero-alloc and non-blocking; safe to call on the real-time DSP thread.
    pub fn awaiting_async_output(&self) -> bool {
        let Some(expected_seq) = self.awaiting_seq else {
            return false;
        };
        if self.shared.failed.load(Acquire) || self.output.is_abandoned() {
            return false;
        }
        let epoch = self.shared.epoch.load(Acquire);
        !self
            .output
            .peek()
            .is_ok_and(|p| p.epoch == epoch && p.seq == expected_seq)
    }
    // Snapshot once. A single cursor update discards the obsolete prefix,
    // never chasing a producer or consuming this hop's early result.
    fn previous(&mut self, epoch: u64) -> Option<Hop> {
        let n = self.output.slots();
        if n == 0 {
            return None;
        }
        let chunk = self.output.read_chunk(n).ok()?;
        let (a, b) = chunk.as_slices();
        let mut consumed = 0;
        let mut result = None;
        for p in a.iter().chain(b) {
            if p.epoch == epoch && p.seq >= self.seq {
                break;
            }
            consumed += 1;
            if p.epoch == epoch && Some(p.seq) == self.seq.checked_sub(1) {
                result = Some(p.pcm)
            }
        }
        chunk.commit(consumed);
        result
    }
    /// Wait for the last submitted hop during deterministic offline rendering.
    /// Never call this from the real-time thread.
    pub fn wait_offline(&self) -> Result<(), PrepareError> {
        if self.metrics.faulted || self.seq == 0 {
            return Err(error("no healthy DFN3 hop outstanding"));
        }
        let start = Instant::now();
        loop {
            if self.shared.failed.load(Acquire)
                || self.output.is_abandoned()
                || start.elapsed() > Duration::from_secs(30)
            {
                return Err(error("DFN3 worker failed or timed out"));
            }
            if self.output.peek().is_ok_and(|p| {
                p.epoch == self.shared.epoch.load(Acquire) && Some(p.seq) == self.seq.checked_sub(1)
            }) {
                return Ok(());
            }
            thread::sleep(Duration::from_micros(50));
        }
    }
}
impl AudioProcessor for AsyncDfn3Processor {
    fn prepare(&mut self, spec: StreamSpec) -> Result<(), PrepareError> {
        check(spec)
    }
    fn latency_frames(&self) -> usize {
        4 * BLOCK
    }
    fn reset(&mut self) {
        self.fence();
        self.filtered = false;
        self.difference.fill(0.);
        self.dry.fill([0.; BLOCK]);
        self.dry_index = 0;
    }
    fn process(&mut self, pcm: &mut [f32]) {
        if pcm.len() != BLOCK {
            pcm.fill(0.);
            self.reset();
            self.metrics.faulted = true;
            self.metrics.overloads += 1;
            return;
        }
        let epoch = self.shared.epoch.load(Acquire);
        let input = normalized(pcm);
        let dry = std::mem::replace(&mut self.dry[self.dry_index], input);
        self.dry_index = (self.dry_index + 1) % 4;
        let sent = self
            .input
            .push(Packet {
                epoch,
                seq: self.seq,
                pcm: input,
            })
            .is_ok();
        let result = self.previous(epoch);
        let ack = self.shared.ack.load(Acquire) == epoch;
        let first = self.seq == 0;
        self.awaiting_seq = sent.then_some(self.seq);
        self.seq = self.seq.wrapping_add(1);
        if first && sent {
            self.unavailable(pcm, &dry);
            return;
        }
        if let Some(wet) = result.filter(|_| sent && ack && !self.shared.failed.load(Acquire)) {
            self.streak = 0;
            self.metrics.faulted = false;
            self.available(pcm, &dry, &wet);
        } else {
            self.metrics.missed_deadlines += 1;
            self.metrics.overloads += 1;
            self.metrics.faulted = true;
            self.unavailable(pcm, &dry);
            self.streak += 1;
            if self.streak == 3 {
                self.metrics.worker_restarts += 1;
                self.fence();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnimic_audio::rt;

    /// How often something ran, and how often of these under a real-time policy, according
    /// to the kernel.
    #[derive(Default)]
    pub struct Scheduled {
        total: AtomicU64,
        realtime: AtomicU64,
    }
    impl Scheduled {
        pub fn count(&self) {
            let realtime = rt::has_time_constraint().unwrap();
            self.realtime.fetch_add(u64::from(realtime), Relaxed);
            self.total.fetch_add(1, Release);
        }
        fn get(&self) -> (u64, u64) {
            (self.total.load(Acquire), self.realtime.load(Relaxed))
        }
    }
    struct Kernel;
    impl Realtime for Kernel {
        fn enter(&self) {
            let ms = Duration::from_millis;
            rt::set_time_constraint(ms(10), ms(3), ms(8)).unwrap();
        }
        fn leave(&self) {
            rt::clear_time_constraint().unwrap();
            assert!(!rt::has_time_constraint().unwrap());
        }
    }
    #[test]
    fn hops_are_real_time_but_builds_never_are() {
        for live in [true, false] {
            let realtime = live.then(|| Arc::new(Kernel) as Arc<dyn Realtime>);
            let config = DenoiserConfig {
                kind: DenoiserKind::Dfn3,
                ..Default::default()
            };
            let mut p = AsyncDfn3Processor::new(config, realtime).unwrap();
            for epoch in 1..=4 {
                p.process(&mut [0.5; BLOCK]);
                p.wait_offline().unwrap();
                p.reset();
                let start = Instant::now();
                while p.shared.ack.load(Acquire) != epoch || p.shared.builds.get().0 < epoch + 2 {
                    assert!(start.elapsed() < Duration::from_secs(30));
                    assert!(!p.shared.failed.load(Acquire));
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert_eq!(p.shared.builds.get(), (6, 0));
            assert_eq!(p.shared.serving.get(), (5, if live { 5 } else { 0 }));
        }
    }
    fn controlled(policy: OverloadPolicy) -> (AsyncDfn3Processor, Ports) {
        let (input, rx) = RingBuffer::new(4);
        let (tx, output) = RingBuffer::new(4);
        (
            AsyncDfn3Processor {
                config: DenoiserConfig {
                    kind: DenoiserKind::Dfn3,
                    overload_policy: policy,
                    ..Default::default()
                },
                shared: Arc::default(),
                input,
                output,
                dry: Box::new([[0.; BLOCK]; 4]),
                dry_index: 0,
                seq: 0,
                awaiting_seq: None,
                streak: 0,
                filtered: false,
                difference: Box::new([0.; FADE]),
                metrics: Default::default(),
            },
            Ports {
                pending: None,
                input: rx,
                output: tx,
            },
        )
    }
    #[test]
    fn reset_during_standby_rebuild() {
        let config = DenoiserConfig {
            kind: DenoiserKind::Dfn3,
            ..Default::default()
        };
        let mut p = AsyncDfn3Processor::new(config, None).unwrap();
        p.shared.hold_rebuild.store(true, Release);
        p.process(&mut [0.9; BLOCK]);
        p.wait_offline().unwrap();
        // The first fence hands off to the only available pristine model.
        // Subsequent fences must acknowledge even without a replacement.
        for epoch in 1..=3 {
            p.reset();
            let start = Instant::now();
            while p.shared.ack.load(Acquire) != epoch {
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "epoch {epoch} stalled"
                );
                thread::sleep(Duration::from_millis(1));
            }
            if epoch == 1 {
                continue;
            }
            for _ in 0..5 {
                let mut hop = [0.; BLOCK];
                p.process(&mut hop);
                p.wait_offline().unwrap();
                assert!(hop.iter().all(|x| x.to_bits() == 0));
            }
        }
        assert_eq!(p.metrics().missed_deadlines, 0);
        p.shared.hold_rebuild.store(false, Release);
    }

    #[test]
    fn stale_or_unacknowledged_audio_never_passes() {
        let (mut p, mut ports) = controlled(OverloadPolicy::Silence);
        p.reset();
        p.process(&mut [1.; BLOCK]);
        for (epoch, seq) in [(0, 0), (1, 1), (1, 2)] {
            ports
                .output
                .push(Packet {
                    epoch,
                    seq,
                    pcm: [0.7; BLOCK],
                })
                .unwrap();
            if seq == 2 {
                p.shared.ack.store(1, Release);
            }
            let mut pcm = [1.; BLOCK];
            p.process(&mut pcm);
            if seq == 2 {
                assert!(pcm[0] < 0.001 && pcm.is_sorted());
                assert_eq!(pcm[FADE - 1..], [0.7; BLOCK - FADE + 1]);
            } else {
                assert_eq!(pcm, [0.; BLOCK]);
            }
        }
        assert_eq!(p.metrics().missed_deadlines, 2);
    }
    #[test]
    fn deadline_policy_and_restart() {
        for policy in [OverloadPolicy::DelayedDry, OverloadPolicy::Silence] {
            let (mut p, mut ports) = controlled(policy);
            for n in 0..8 {
                let mut pcm = [(n + 1) as f32 / 10.; BLOCK];
                p.process(&mut pcm);
                let mut packet = ports.input.pop().unwrap();
                if n < 3 {
                    packet.pcm.fill(0.3);
                    ports.output.push(packet).unwrap();
                }
                if n >= 4 {
                    let expected = if policy == OverloadPolicy::Silence {
                        0.
                    } else {
                        (n - 3) as f32 / 10.
                    };
                    // The first miss fades from the filtered 0.3 over unfiltered silence.
                    let faded = if n == 4 { FADE - 1 } else { 0 };
                    let start = if n == 4 { expected + 0.3 } else { expected };
                    assert!((pcm[0] - start).abs() < 0.001);
                    assert!(pcm[..faded].is_sorted_by(|a, b| a >= b));
                    assert_eq!(pcm[faded..], [expected; BLOCK][faded..]);
                }
            }
            let m = p.metrics();
            assert!(m.faulted);
            assert_eq!(
                (m.missed_deadlines, m.overloads, m.worker_restarts),
                (3, 3, 1)
            );
            assert_eq!(p.shared.epoch.load(Acquire), 1);
            p.reset();
            assert_eq!(*p.dry, [[0.; BLOCK]; 4]);
        }
    }

    /// Voice at `n` samples into the input, without the hum that the filter removes.
    fn voice(n: usize) -> f32 {
        0.5 * (n as f32 * 230. * std::f32::consts::TAU / RATE as f32).sin()
    }
    const HUM: f32 = 0.2;
    /// Process hops of voice with hum. The worker answers in time except in the hops `missed`.
    fn hear(
        p: &mut AsyncDfn3Processor,
        ports: &mut Ports,
        hops: std::ops::Range<usize>,
        missed: &[usize],
    ) -> Vec<f32> {
        let mut heard = Vec::new();
        for hop in hops {
            let mut pcm: Hop = std::array::from_fn(|i| voice(hop * BLOCK + i) + HUM);
            p.process(&mut pcm);
            heard.extend(pcm);
            while let Ok(mut packet) = ports.input.pop() {
                p.shared.ack.store(packet.epoch, Release);
                // The model looks ahead: with its result comes the dry signal of 4 hops ago.
                packet.pcm = std::array::from_fn(|i| {
                    (hop * BLOCK + i).checked_sub(3 * BLOCK).map_or(0., voice)
                });
                if !missed.contains(&(hop + 1)) {
                    ports.output.push(packet).unwrap();
                }
            }
        }
        heard
    }
    /// The largest step at a block edge, and the largest within the blocks.
    fn steps(heard: &[f32]) -> (f32, f32) {
        let mut largest = (0f32, 0f32);
        for (n, pair) in heard.windows(2).enumerate() {
            let step = (pair[1] - pair[0]).abs();
            if (n + 1) % BLOCK == 0 {
                largest.0 = largest.0.max(step);
            } else {
                largest.1 = largest.1.max(step);
            }
        }
        largest
    }
    #[test]
    fn missed_hops_make_no_step_at_block_edges() {
        for policy in [OverloadPolicy::DelayedDry, OverloadPolicy::Silence] {
            for mix in [1., 0.5, 0.] {
                for (missed, restarts) in [
                    (&[10][..], 0),
                    (&[10, 11], 0),
                    (&[10, 12, 13, 15], 0),
                    // The worker restarts, and its first hop has no result either.
                    (&[10, 11, 12], 1),
                    (&[10, 11, 12, 14, 15, 16], 2),
                ] {
                    let (mut p, mut ports) = controlled(policy);
                    p.config.mix = mix;
                    // Skip the start of the voice, which is a step in itself.
                    let heard = hear(&mut p, &mut ports, 0..24, missed).split_off(5 * BLOCK);
                    let what = format!("{policy:?} {mix} {missed:?}");
                    let metrics = p.metrics();
                    assert_eq!(metrics.missed_deadlines, missed.len() as u64, "{what}");
                    assert_eq!(metrics.worker_restarts, restarts, "{what}");
                    let (edge, within) = steps(&heard);
                    assert!(edge <= within, "{what}: {edge} > {within}");
                    // The fades themselves are gentle, too.
                    assert!(within < 0.03, "{what}: {within}");
                    for (n, x) in heard.iter().enumerate() {
                        let (hop, i) = (n / BLOCK + 5, n % BLOCK);
                        if i < FADE - 1 {
                            continue;
                        }
                        let voice = voice((hop - 4) * BLOCK + i);
                        let restarted = restarts > 0 && hop == 13 || restarts > 1 && hop == 17;
                        let expected = if !missed.contains(&hop) && !restarted {
                            blend(voice + HUM, voice, mix)
                        } else if policy == OverloadPolicy::Silence {
                            0.
                        } else {
                            voice + HUM
                        };
                        assert_eq!(*x, expected, "{what}: hop {hop}, sample {i}");
                    }
                }
            }
        }
    }
    #[test]
    fn the_first_result_fades_in_over_unfiltered_voice() {
        for policy in [OverloadPolicy::DelayedDry, OverloadPolicy::Silence] {
            // No result at all until a worker restart, or none when the voice arrives in hop 4.
            for missed in [&[1, 2, 3][..], &[3, 4]] {
                let (mut p, mut ports) = controlled(policy);
                // After a start, and after a reset.
                for start in [0, 20] {
                    if start > 0 {
                        p.reset();
                    }
                    let missed: Vec<_> = missed.iter().map(|hop| start + hop).collect();
                    let hops = start..start + 12;
                    let heard = hear(&mut p, &mut ports, hops, &missed).split_off(4 * BLOCK);
                    let what = format!("{policy:?} {missed:?}");
                    for (i, x) in heard[..BLOCK].iter().enumerate().skip(FADE) {
                        let unfiltered = voice(start * BLOCK + i) + HUM;
                        let silent = policy == OverloadPolicy::Silence;
                        assert_eq!(*x, if silent { 0. } else { unfiltered }, "{what}");
                    }
                    assert_eq!(
                        heard[2 * BLOCK - 1],
                        voice((start + 2) * BLOCK - 1),
                        "{what}"
                    );
                    let (edge, within) = steps(&heard);
                    assert!(edge <= within, "{what}: {edge} > {within}");
                }
            }
        }
    }
    #[test]
    fn nothing_from_before_a_reset_is_faded() {
        for policy in [OverloadPolicy::DelayedDry, OverloadPolicy::Silence] {
            // The hop before the reset was filtered, or missed.
            for before in [&[][..], &[9]] {
                let (mut p, mut ports) = controlled(policy);
                hear(&mut p, &mut ports, 0..10, before);
                p.reset();
                let (mut fresh, mut fresh_ports) = controlled(policy);
                for missed in [&[21, 22][..], &[]] {
                    let hops = if missed.is_empty() { 26..32 } else { 20..26 };
                    let after = hear(&mut p, &mut ports, hops.clone(), missed);
                    let expected = hear(&mut fresh, &mut fresh_ports, hops, missed);
                    let bits = |pcm: &[f32]| pcm.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
                    assert_eq!(bits(&after), bits(&expected), "{policy:?} {before:?}");
                }
            }
        }
    }

    #[test]
    fn awaiting_async_output_tracks_inflight_hop() {
        let (mut p, mut ports) = controlled(OverloadPolicy::Silence);
        assert!(!p.awaiting_async_output());
        let mut pcm = [0.5; BLOCK];
        p.process(&mut pcm);
        assert!(p.awaiting_async_output());
        let packet = ports.input.pop().unwrap();
        ports.output.push(packet).unwrap();
        assert!(!p.awaiting_async_output());
        p.process(&mut [0.5; BLOCK]);
        assert!(p.awaiting_async_output());
        p.reset();
        assert!(!p.awaiting_async_output());
    }
}
