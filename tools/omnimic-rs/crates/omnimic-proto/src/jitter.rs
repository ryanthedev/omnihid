//! 48 kHz mono PCM. All timestamps in a generation share a frame grid.
use crate::packet::{LAN, OVERLAY};
pub const FRAME: usize = 480;
const F: u64 = FRAME as u64;
const FADE: usize = 96;
// One extra slot for partial consumption at the head.
const SLOTS: usize = 13;
const CEILING: u64 = 12 * F;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Silent,
    Prefill,
    Playing,
    Conceal,
}
struct Slot {
    start: Option<u64>,
    data: [i16; FRAME],
}
pub struct JitterBuffer {
    slots: Box<[Slot]>,
    state: State,
    generation: Option<u32>,
    active: bool,
    grid: u64,
    /// Playout position. While rebuffering it is provisional: reordered audio may lower it.
    head: u64,
    /// Everything before this has been played or discarded and must never be heard again.
    /// At most `head`; skipping missing frames moves `head` alone.
    committed: u64,
    end: u64,
    phase: f64,
    filtered: f64,
    last_arrival: Option<(u64, u64)>,
    stable: usize,
    /// Concealing a hole that has audio queued beyond it: the timeline keeps moving instead
    /// of holding position to prefill.
    gliding: bool,
    /// Callbacks spent silent while holding audio, bounded by the ceiling.
    waited: u64,
    /// The caller resamples by `ppm`, so render exactly one input sample per output.
    external_drift: bool,
    initial: usize,
    target: usize,
    last: i16,
    fade: [f64; FADE],
    tail: [i16; FADE],
    blend: usize,
    pub jitter_us: f64,
    pub ppm: f64,
    pub underruns: u64,
    pub overflows: u64,
    pub concealed_samples: u64,
    pub late: u64,
    pub reordered: u64,
    pub received: u64,
    /// Times that everything buffered was thrown away, by a fence or by expiry.
    pub discards: u64,
}
impl JitterBuffer {
    pub fn new(path: u8) -> Self {
        let initial = match path {
            LAN => 3,
            OVERLAY => 5,
            _ => panic!("unknown path"),
        };
        Self {
            slots: (0..SLOTS)
                .map(|_| Slot {
                    start: None,
                    data: [0; FRAME],
                })
                .collect(),
            state: State::Silent,
            generation: None,
            active: false,
            grid: 0,
            head: 0,
            committed: 0,
            end: 0,
            phase: 0.,
            filtered: 0.,
            last_arrival: None,
            stable: 0,
            gliding: false,
            waited: 0,
            external_drift: false,
            initial,
            target: initial,
            last: 0,
            fade: std::array::from_fn(|i| {
                0.5 - 0.5 * (std::f64::consts::PI * i as f64 / (FADE - 1) as f64).cos()
            }),
            tail: [0; FADE],
            blend: FADE,
            jitter_us: 0.,
            ppm: 0.,
            underruns: 0,
            overflows: 0,
            concealed_samples: 0,
            late: 0,
            reordered: 0,
            received: 0,
            discards: 0,
        }
    }
    /// Leave applying `ppm` to a resampler after this buffer.
    pub fn with_external_drift(path: u8) -> Self {
        Self {
            external_drift: true,
            ..Self::new(path)
        }
    }
    /// The newest generation fenced or played.
    pub fn generation(&self) -> Option<u32> {
        self.generation
    }
    pub fn state(&self) -> State {
        self.state
    }
    /// Audio actually held at or after the playout position; missing frames do not count.
    pub fn depth_samples(&self) -> u64 {
        self.buffered().map(|t| t + F - t.max(self.head)).sum()
    }
    /// Playout latency: the timeline distance to the newest frame, including missing frames.
    fn span(&self) -> u64 {
        self.end.saturating_sub(self.head)
    }
    /// Start times of frames holding unplayed audio, in no particular order.
    fn buffered(&self) -> impl Iterator<Item = u64> + '_ {
        self.slots
            .iter()
            .filter_map(|s| s.start)
            .filter(|t| t + F > self.head)
    }
    pub fn target_frames(&self) -> usize {
        self.target
    }
    pub fn fence(&mut self, g: u32, active: bool) -> bool {
        if self.generation.is_some_and(|old| g < old) {
            return false;
        }
        if self.generation == Some(g) && (!self.active || active) {
            return self.active == active;
        }
        self.generation = Some(g);
        self.active = active;
        self.discard(if active {
            State::Prefill
        } else {
            State::Silent
        });
        true
    }
    /// Discard everything buffered after media stopped arriving. The generation stays
    /// valid, so newly arriving audio prefills and plays again.
    pub fn expire(&mut self) {
        // While silent, a frame may still be waiting for others to join it.
        if self.active && (self.state != State::Silent || self.last_arrival.is_some()) {
            self.discard(State::Silent);
        }
    }
    /// Continue from silence. For a caller that dropped the last rendered block unheard,
    /// where fading from its end would play audio that was meant to be gone.
    pub fn forget_output(&mut self) {
        self.last = 0;
        self.blend = FADE;
    }
    fn discard(&mut self, state: State) {
        self.discards += 1;
        for s in &mut self.slots {
            s.start = None
        }
        self.last_arrival = None;
        self.head = 0;
        self.committed = 0;
        self.end = 0;
        self.phase = 0.;
        self.filtered = 0.;
        self.ppm = 0.;
        self.stable = 0;
        self.gliding = false;
        self.waited = 0;
        self.target = self.initial;
        self.jitter_us = 0.;
        self.state = state;
        self.tail.fill(self.last);
        self.blend = 0;
    }
    fn desired(&self) -> usize {
        ((2. + self.jitter_us / 2500.).ceil() as usize).clamp(2, 8)
    }
    fn observe(&mut self, t: u64, us: u64) {
        if let Some((prev, at)) = self.last_arrival {
            let d = (i128::from(us) - i128::from(at)) as f64
                - (i128::from(t) - i128::from(prev)) as f64 / 0.048;
            self.jitter_us += (d.abs() - self.jitter_us) / 16.;
        }
        self.last_arrival = Some((t, us));
        let want = self.desired();
        if want >= self.target {
            self.target = want;
            self.stable = 0;
        }
    }
    fn index(t: u64) -> usize {
        ((t / F) % SLOTS as u64) as usize
    }
    fn sample(&self, t: u64) -> Option<i16> {
        let offset = ((t - self.grid) % F) as usize;
        let slot = &self.slots[Self::index(t - offset as u64)];
        (slot.start == Some(t - offset as u64)).then(|| slot.data[offset])
    }
    /// Sample at `t` plus the fractional playout phase.
    fn interpolated(&self, t: u64) -> Option<i16> {
        let a = self.sample(t)?;
        let b = self.sample(t + 1).unwrap_or(a);
        Some((a as f64 + (b as f64 - a as f64) * self.phase).round() as i16)
    }
    /// Fade from the last output. `blend == 0` means a source is already armed and nothing
    /// has been rendered since, so that source still continues the output.
    fn arm_fade(&mut self) {
        if self.blend != 0 {
            self.tail.fill(self.last);
            self.blend = 0;
        }
    }
    /// Fade from the audio that was due next, continuing any fade already in progress.
    fn arm_crossfade(&mut self) {
        if self.blend == 0 {
            return;
        }
        let mut due = self.last;
        for i in 0..FADE {
            due = self.interpolated(self.head + i as u64).unwrap_or(due);
            // Reads stay ahead of writes because `blend` is at least one.
            self.tail[i] = self.faded(self.blend + i, due);
        }
        self.blend = 0;
    }
    fn conceal(&mut self) {
        self.state = State::Conceal;
        self.stable = 0;
        self.waited = 0;
        self.underruns += 1;
        self.target = (self.target + 1).min(8);
    }
    /// Move the playout position past missing frames to the oldest buffered audio.
    fn skip_gap(&mut self) {
        if let Some(t) = self.buffered().min()
            && t > self.head
        {
            self.head = t;
            self.phase = 0.;
        }
    }
    /// Commit past audio that `trim` discarded, but not past missing frames it skipped: those
    /// may only be reordered.
    fn commit_discarded(&mut self) {
        let discarded = self
            .slots
            .iter()
            .filter_map(|s| s.start)
            .map(|t| t + F)
            .filter(|end| *end <= self.head)
            .max();
        self.committed = self.committed.max(discarded.unwrap_or(0));
    }
    /// Restore the latency ceiling, always leaving `head` on buffered audio.
    fn trim(&mut self) {
        if self.state != State::Playing {
            self.skip_gap();
            if self.span() <= CEILING {
                return;
            }
        }
        let landing = self.end - self.target as u64 * F;
        let oldest = self.end - CEILING;
        let kept = self
            .buffered()
            .filter(|t| (oldest..=landing).contains(t))
            .max();
        if let Some(t) = kept {
            self.head = t;
            return;
        }
        // Nothing is old enough to preserve the target latency, so prefill again.
        self.head = landing;
        self.skip_gap();
        if self.state == State::Playing {
            self.conceal();
        }
        self.gliding = false;
    }
    /// Playback may start once the target is really buffered. Under sustained loss that can
    /// never happen, so the wait is also bounded by the latency ceiling.
    fn ready(&self) -> bool {
        let depth = self.depth_samples();
        depth >= self.target as u64 * F || (depth > 0 && self.waited * F >= CEILING)
    }
    /// Accept authenticated audio from either path. Arrival time is monotonic microseconds.
    pub fn push(&mut self, g: u32, t: u64, data: &[i16; FRAME], us: u64) -> bool {
        let Some(end) = t.checked_add(F) else {
            return false;
        };
        if self.generation != Some(g) && !self.fence(g, true) {
            return false;
        }
        if !self.active {
            return false;
        }
        if self.last_arrival.is_none() {
            self.grid = t % F;
            self.head = t;
        }
        if t % F != self.grid {
            return false;
        }
        let idx = Self::index(t);
        if self.slots[idx].start == Some(t) {
            return false;
        }
        if t < self.head {
            if t < self.committed || self.end.saturating_sub(t) > CEILING {
                self.late += 1;
                return false;
            }
            self.head = t;
        }
        if end < self.end {
            self.reordered += 1
        }
        self.observe(t, us);
        let before = self.depth_samples();
        self.end = self.end.max(end);
        let over = self.span() > CEILING;
        // Capture before the new frame can reuse the slot at the old head. Outside Playing
        // the buffered audio was never due, so the output continues from what was rendered.
        if over && self.state == State::Playing {
            self.arm_crossfade();
        }
        self.slots[idx].start = Some(t);
        self.slots[idx].data.copy_from_slice(data);
        if over {
            self.trim();
            self.commit_discarded();
            // Skipping a gap discards nothing; only lost audio is an overflow.
            if self.depth_samples() < before + F {
                self.overflows += 1;
            }
        }
        self.received += 1;
        true
    }
    /// `x` crossfaded with the fade source at position `i`.
    fn faded(&self, i: usize, x: i16) -> i16 {
        if i < FADE {
            let a = self.tail[i] as f64;
            (a + (x as f64 - a) * self.fade[i]).round() as i16
        } else {
            x
        }
    }
    fn mix(&mut self, x: i16) -> i16 {
        self.last = self.faded(self.blend, x);
        self.blend = (self.blend + 1).min(FADE);
        self.last
    }
    /// Render one 10 ms callback. No heap operations or synchronization.
    pub fn render(&mut self, out: &mut [i16; FRAME]) {
        if self.active && self.state != State::Playing && !self.gliding && self.ready() {
            self.skip_gap();
            self.state = State::Playing;
            self.waited = 0;
            self.arm_fade();
        }
        if self.state == State::Playing {
            self.control();
        } else if !self.gliding {
            for x in out {
                *x = self.mix(0)
            }
            if self.state == State::Conceal {
                self.concealed_samples += F;
            }
            if self.depth_samples() > 0 {
                self.waited += 1;
            }
            return;
        }
        let step = if self.external_drift {
            1.
        } else {
            1. + self.ppm / 1e6
        };
        for x in out {
            let due = self.interpolated(self.head);
            if due.is_some() && self.state == State::Conceal {
                self.state = State::Playing;
                self.gliding = false;
                self.arm_fade();
            } else if due.is_none() {
                if self.state == State::Playing {
                    self.conceal();
                    self.gliding = self.depth_samples() > 0;
                    self.arm_fade();
                }
                self.concealed_samples += 1;
            }
            *x = self.mix(due.unwrap_or(0));
            // With nothing queued, hold position so that late audio is still playable.
            if due.is_some() || self.gliding {
                self.phase += step;
                let consumed = self.phase as u64;
                self.phase -= consumed as f64;
                self.head = self.head.saturating_add(consumed);
            }
        }
        self.committed = self.head;
    }
    /// Per-callback target decay and drift correction, frozen outside Playing.
    fn control(&mut self) {
        if self.desired() < self.target {
            self.stable += 1;
            if self.stable >= 1000 {
                self.target -= 1;
                self.stable = 0;
            }
        }
        let err = self.span() as f64 / 48. - self.target as f64 * 10.;
        self.filtered += (err - self.filtered) / 100.;
        self.ppm = (40. * self.filtered).clamp(-300., 300.);
    }
}
