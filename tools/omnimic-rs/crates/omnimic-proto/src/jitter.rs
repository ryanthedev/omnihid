//! 48 kHz mono PCM. All timestamps in a generation share a frame grid.
//!
//! Late audio is kept and played a little faster until the latency is back at the target. The
//! timeline is only ever left by a crossfade, for which the waveforms are aligned.
use crate::{
    needs::{MARGIN, Needs},
    packet::{LAN, OVERLAY},
    stretch::{Match, Prefer, RANGE, WINDOW, align, is_flat},
};
pub const FRAME: usize = 480;
const F: u64 = FRAME as u64;
const FADE: usize = 96;
/// The most audio that is kept, in frames. Beyond it the oldest is dropped, pauses first.
pub const CEILING_FRAMES: usize = 200;
const CEILING: u64 = CEILING_FRAMES as u64 * F;
/// Frames on the timeline between the playout position and the newest one, which are more than
/// those kept if some are missing. The rest is what was played last.
const SLOTS: usize = 256;
/// The largest target, for a link whose packets are late all the time.
pub const MAX_TARGET: usize = 40;
/// The largest target that mere jitter or losses justify.
const MAX_JITTER_TARGET: usize = 8;
/// The deviation of one packet that counts as jitter, in microseconds. More is a stall.
const MAX_JITTER_US: f64 = 40_000.;
/// The longest that playback may have run dry before a fence and still count as the end of the
/// route: the Studio sends nothing more, and the link may delay the fence as much as audio.
const END: u64 = 5 * F;
/// Callbacks after which playback starts with less than the target.
const PATIENCE: usize = 12;
/// The longest that newer audio waits for a frame that others overtook.
const MAX_PATIENCE: usize = 60;
/// Callbacks between two losses from which on they do not belong together.
const RELATED: usize = 1000;
/// Latency above the target from which on playback catches up. Drift moves it by less.
const BEHIND: u64 = 3 * F;
/// For how many callbacks, because a burst alone may soon be played.
const LASTING: usize = 20;
/// Speech is played at most 1.25 times as fast: one sample is left out for every four played.
const HURRY: usize = FRAME / 4;
/// The same when little is left to catch up.
const EASE: usize = FRAME / 7;
/// Above this latency beyond the target, `HURRY` applies, and at once.
const FAR_BEHIND: u64 = 10 * F;
/// The shortest and the longest period that is left out or repeated: 400 to 67 Hz.
const MIN_LAG: usize = 120;
const MAX_LAG: usize = RANGE;
/// The most that is left out of a pause at once.
const PAUSE_LAG: usize = 3 * FRAME;
/// Alignment that is good enough to leave something out without waiting for a better place,
/// and to repeat something.
const ALIKE: f32 = 0.5;
const VERY_ALIKE: f32 = 0.7;
/// How long a voice that stops in the middle goes on, and other sounds.
const VOICE_FADE: usize = 10 * FRAME;
const NOISE_FADE: usize = 2 * FRAME;
/// Over how much real audio replaces it again.
const RETURN: usize = 240;
/// A frame that is this much quieter than the voice, or than full scale, is a pause.
const PAUSE_LEVEL: f32 = 0.05;
const PAUSE_FLOOR: f32 = 33.;
/// By how much the loudest level is forgotten with each frame: by half in 7 s.
const FORGET: f32 = 0.999;
/// Playback slows down if so many callbacks passed without a packet, and this much is left.
const IDLE: usize = 3;
const NEARLY_DRY: usize = 4 * FRAME;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Silent,
    Prefill,
    Playing,
    Conceal,
}
/// Which audio a sample of the output plays. During a crossfade that is what fades in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub timestamp: u64,
    /// So many samples right before it were merged with it, in order to catch up.
    pub merged: u64,
}
#[derive(Clone, Copy, Default)]
struct Slot {
    start: Option<u64>,
    /// Discarded before it was played.
    dropped: bool,
    level: f32,
}
/// Repeats the last periods of the voice when the audio ends in the middle.
struct Voice {
    cycle: [f32; MAX_LAG],
    /// Samples of `cycle` in use. 0 is silence.
    period: usize,
    position: usize,
    /// From the start of the cycle to the last sample that was played before.
    offset: f32,
    age: usize,
    length: usize,
}
impl Voice {
    const SILENT: Self = Self {
        cycle: [0.; MAX_LAG],
        period: 0,
        position: 0,
        offset: 0.,
        age: 0,
        length: 0,
    };
    /// Continue `history`. Without a sound at its end there is nothing to continue.
    fn start(&mut self, history: &[f32; 2 * MAX_LAG]) -> bool {
        self.period = 0;
        let end = history.len();
        // The longest period comes first. It repeats the least.
        let candidates = &history[end - WINDOW - MAX_LAG..end - MIN_LAG];
        let Some(found) = align(&history[end - WINDOW..], candidates, Prefer::First) else {
            return false;
        };
        let voiced = found.score >= ALIKE;
        self.period = if voiced {
            MAX_LAG - found.offset
        } else {
            MAX_LAG
        };
        self.length = if voiced { VOICE_FADE } else { NOISE_FADE };
        let start = end - self.period;
        self.cycle[..self.period].copy_from_slice(&history[start..]);
        // Its end becomes what came before its start, so that the cycle closes.
        let blended = (self.period / 2).min(RETURN);
        for i in 0..blended {
            let at = self.period - blended + i;
            let before = history[start - blended + i];
            let weight = (i + 1) as f32 / blended as f32;
            self.cycle[at] += (before - self.cycle[at]) * weight;
        }
        self.position = 0;
        self.age = 0;
        self.offset = history[end - 1] - self.cycle[self.period - 1];
        true
    }
    fn is_audible(&self) -> bool {
        self.period > 0 && self.age < self.length * 9 / 10
    }
    fn next(&mut self) -> i16 {
        if self.period == 0 {
            return 0;
        }
        let gain = 1. - self.age as f32 / self.length as f32;
        let offset = self.offset * (1. - self.age as f32 / RETURN as f32).max(0.);
        let x = (self.cycle[self.position] + offset) * gain;
        self.position = (self.position + 1) % self.period;
        self.age += 1;
        if self.age >= self.length {
            self.period = 0;
        }
        x.round() as i16
    }
}
pub struct JitterBuffer {
    slots: Box<[Slot; SLOTS]>,
    audio: Box<[[i16; FRAME]]>,
    state: State,
    generation: Option<u32>,
    active: bool,
    grid: u64,
    /// Playout position. While rebuffering it is provisional: reordered audio may lower it.
    head: u64,
    /// Everything before this has been played or discarded and must never be heard again,
    /// except for a period that is repeated at once. Skipping missing frames moves `head` alone.
    committed: u64,
    end: u64,
    phase: f64,
    filtered: f64,
    last_arrival: Option<(u64, u64)>,
    /// `jitter_us`, but stalls count as little more than jitter.
    steady_us: f64,
    stable: usize,
    needs: Needs,
    /// Packets since the last callback, and callbacks since the last packet.
    fresh: usize,
    idle: usize,
    /// Callbacks since the last time that playback stopped.
    calm: usize,
    /// Concealing a hole that has audio queued beyond it: the timeline keeps moving instead
    /// of holding position to prefill.
    gliding: bool,
    /// Whether the caller wants silence without losing what is held.
    held: bool,
    /// `concealed_samples` when playback ran dry, until audio arrives again.
    dry_since: Option<u64>,
    /// Callbacks spent silent while holding audio, bounded by the ceiling.
    waited: u64,
    /// The caller resamples by `ppm`, so render exactly one input sample per output.
    external_drift: bool,
    initial: usize,
    target: usize,
    /// Whether playback is faster than the microphone, and samples that may be left out now.
    catching_up: bool,
    credit: usize,
    /// Callbacks with more latency than `BEHIND` allows.
    behind: usize,
    /// Samples until playback may slow down again.
    rest: usize,
    /// The level of the voice.
    level: f32,
    voice: Voice,
    /// Samples until real audio may continue the concealment in phase.
    delay: usize,
    /// Samples left out since the last one that was traced.
    merged: u64,
    last: i16,
    fade: [f64; FADE],
    /// The audio that fades out, over `length` samples of which `blend` have passed.
    tail: [i16; WINDOW],
    blend: usize,
    length: usize,
    pub jitter_us: f64,
    pub ppm: f64,
    pub underruns: u64,
    /// Frames that were discarded because there was too much.
    pub overflows: u64,
    pub concealed_samples: u64,
    /// By how much playing faster has lowered the latency.
    pub caught_up_samples: u64,
    /// Audio that arrived and was not played, except for what a fence or a sleep discards.
    pub discarded_samples: u64,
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
            slots: Box::new([Slot::default(); SLOTS]),
            audio: vec![[0; FRAME]; SLOTS].into_boxed_slice(),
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
            steady_us: 0.,
            stable: 0,
            needs: Needs::new(),
            fresh: 0,
            idle: 0,
            calm: RELATED,
            gliding: false,
            held: false,
            dry_since: None,
            waited: 0,
            external_drift: false,
            initial,
            target: initial,
            catching_up: false,
            credit: 0,
            behind: 0,
            rest: 0,
            level: 0.,
            voice: Voice::SILENT,
            delay: 0,
            merged: 0,
            last: 0,
            fade: std::array::from_fn(|i| {
                0.5 - 0.5 * (std::f64::consts::PI * i as f64 / (FADE - 1) as f64).cos()
            }),
            tail: [0; WINDOW],
            blend: FADE,
            length: FADE,
            jitter_us: 0.,
            ppm: 0.,
            underruns: 0,
            overflows: 0,
            concealed_samples: 0,
            caught_up_samples: 0,
            discarded_samples: 0,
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
    /// Playout latency: the timeline distance to the newest frame, including missing frames
    /// but not dropped ones.
    pub fn latency_samples(&self) -> u64 {
        let ahead = self.queued(true).filter(|t| *t >= self.head);
        self.end.saturating_sub(self.head) - ahead.count() as u64 * F
    }
    /// Start times of frames holding unplayed audio, the oldest first.
    fn buffered(&self) -> impl Iterator<Item = u64> + '_ {
        self.queued(false)
    }
    /// The same for frames that were dropped, or that were not. It looks no further than the
    /// newest frame, so it takes few steps while little is queued.
    fn queued(&self, dropped: bool) -> impl Iterator<Item = u64> + '_ {
        let first = if self.end > self.head {
            self.head - (self.head - self.grid) % F
        } else {
            self.end
        };
        (first..self.end).step_by(FRAME).filter(move |t| {
            let slot = &self.slots[Self::index(*t)];
            slot.start == Some(*t) && slot.dropped == dropped
        })
    }
    /// How much longer the packet that was pushed last took than the fastest one lately.
    pub fn lateness_us(&self) -> u64 {
        self.needs.lateness_us()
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
        // Nothing was missing: the route had ended before the fence arrived.
        if let Some(before) = self.dry_since
            && self.concealed_samples - before <= END
        {
            self.underruns -= 1;
            self.concealed_samples = before;
        }
        self.needs.forget();
        self.target = self.initial;
        self.discard(if active {
            State::Prefill
        } else {
            State::Silent
        });
        true
    }
    /// Discard everything buffered after media stopped arriving. The generation stays
    /// valid, so newly arriving audio prefills and plays again. So does what is known about
    /// the link, which matters most after such a pause.
    pub fn expire(&mut self) {
        // While silent, a frame may still be waiting for others to join it.
        if self.active && (self.state != State::Silent || self.last_arrival.is_some()) {
            self.target = self.target.max(self.initial);
            self.discard(State::Silent);
        }
    }
    /// Play nothing while `held`, but keep what is buffered.
    pub fn hold(&mut self, held: bool) {
        self.held = held;
    }
    /// Continue from silence. For a caller that dropped the last rendered block unheard,
    /// where fading from its end would play audio that was meant to be gone.
    pub fn forget_output(&mut self) {
        self.last = 0;
        self.voice.period = 0;
        self.blend = self.length;
    }
    fn discard(&mut self, state: State) {
        self.discards += 1;
        self.slots.fill(Slot::default());
        self.last_arrival = None;
        self.head = 0;
        self.committed = 0;
        self.end = 0;
        self.phase = 0.;
        self.filtered = 0.;
        self.ppm = 0.;
        self.stable = 0;
        self.fresh = 0;
        self.idle = 0;
        self.calm = RELATED;
        self.gliding = false;
        self.held = false;
        self.dry_since = None;
        self.waited = 0;
        self.jitter_us = 0.;
        self.steady_us = 0.;
        self.catching_up = false;
        self.credit = 0;
        self.behind = 0;
        self.rest = 0;
        self.level = 0.;
        self.voice = Voice::SILENT;
        self.delay = 0;
        self.merged = 0;
        self.state = state;
        self.tail.fill(self.last);
        self.blend = 0;
        self.length = FADE;
    }
    fn desired(&self) -> usize {
        ((2. + self.steady_us / 2500.).ceil() as usize).clamp(2, MAX_JITTER_TARGET)
    }
    fn observe(&mut self, t: u64, us: u64, overtaken: usize) {
        let late = self.needs.learn(t, us, overtaken);
        if let Some((prev, at)) = self.last_arrival {
            let d = (i128::from(us) - i128::from(at)) as f64
                - (i128::from(t) - i128::from(prev)) as f64 / 0.048;
            self.jitter_us += (d.abs() - self.jitter_us) / 16.;
            // A stall and what piled up in it are no jitter. `needs` knows whether they return.
            if !late || overtaken > 0 {
                self.steady_us += (d.abs().min(MAX_JITTER_US) - self.steady_us) / 16.;
            }
        }
        self.last_arrival = Some((t, us));
        self.want(self.desired());
        // A target of 0 asks for nothing.
        let needed = self.needs.target();
        if needed > 0 {
            self.want(needed);
        }
    }
    fn want(&mut self, target: usize) {
        if target >= self.target {
            self.target = target;
            self.stable = 0;
        }
    }
    fn index(t: u64) -> usize {
        ((t / F) % SLOTS as u64) as usize
    }
    /// The slot of the frame at or before `t`, whether or not it was dropped.
    fn slot(&self, t: u64) -> Option<usize> {
        let start = t - (t - self.grid) % F;
        let index = Self::index(start);
        (self.slots[index].start == Some(start)).then_some(index)
    }
    /// Whatever is still in memory for `t`, even if it was played or dropped.
    fn raw(&self, t: u64) -> Option<i16> {
        let index = self.slot(t)?;
        Some(self.audio[index][((t - self.grid) % F) as usize])
    }
    fn sample(&self, t: u64) -> Option<i16> {
        self.slot(t)
            .filter(|index| !self.slots[*index].dropped)
            .and_then(|_| self.raw(t))
    }
    /// Sample at `t` plus the fractional playout phase.
    fn interpolated(&self, t: u64) -> Option<i16> {
        let index = self.slot(t)?;
        if self.slots[index].dropped {
            return None;
        }
        let at = ((t - self.grid) % F) as usize;
        let a = self.audio[index][at];
        if self.phase == 0. {
            return Some(a);
        }
        let next = self.audio[index].get(at + 1).copied();
        let b = next.or_else(|| self.sample(t + 1)).unwrap_or(a);
        Some((a as f64 + (b as f64 - a as f64) * self.phase).round() as i16)
    }
    /// Copy what is in memory from `t` on, and return for how many samples there was any.
    fn copy(&self, t: u64, out: &mut [f32]) -> usize {
        let mut done = 0;
        while done < out.len() {
            let at = t + done as u64;
            let Some(index) = self.slot(at) else {
                break;
            };
            let audio = &self.audio[index][((at - self.grid) % F) as usize..];
            for (out, x) in out[done..].iter_mut().zip(audio) {
                *out = f32::from(*x);
            }
            done = (done + audio.len()).min(out.len());
        }
        done
    }
    /// Copy the audio right before `t` if all of it is in memory.
    fn copy_before(&self, t: u64, out: &mut [f32]) -> bool {
        // Nothing lies before the first frame of a route.
        t.checked_sub(out.len() as u64)
            .is_some_and(|from| from >= self.grid && self.copy(from, out) == out.len())
    }
    /// Samples from `head` on that can be played without a break, up to `most`.
    fn unbroken(&self, most: usize) -> usize {
        let mut samples = 0;
        while samples < most {
            let at = self.head + samples as u64;
            if self.slot(at).is_none_or(|index| self.slots[index].dropped) {
                break;
            }
            samples += (F - (at - self.grid) % F) as usize;
        }
        samples.min(most)
    }
    /// The same for a pause.
    fn unbroken_pause(&self, most: usize) -> usize {
        let mut samples = 0;
        while samples < most {
            let at = self.head + samples as u64;
            let paused = |index: usize| !self.slots[index].dropped && self.is_pause(index);
            if !self.slot(at).is_some_and(paused) {
                break;
            }
            samples += (F - (at - self.grid) % F) as usize;
        }
        samples.min(most)
    }
    fn is_pause(&self, index: usize) -> bool {
        self.slots[index].level < (self.level * PAUSE_LEVEL).max(PAUSE_FLOOR)
    }
    /// Fade from the last output. `blend == 0` means a source is already armed and nothing
    /// has been rendered since, so that source still continues the output.
    fn arm_fade(&mut self) {
        if self.blend != 0 {
            self.tail.fill(self.last);
            self.blend = 0;
            self.length = FADE;
        }
    }
    /// Fade over `length` samples from what `due` gives, continuing any fade in progress.
    fn arm_crossfade(&mut self, length: usize, mut due: impl FnMut(&mut Self, u64) -> Option<i16>) {
        if self.blend == 0 {
            return;
        }
        let mut last = self.last;
        for i in 0..length {
            last = due(self, i as u64).unwrap_or(last);
            // Reads stay ahead of writes because `blend` is at least one.
            self.tail[i] = self.faded(self.blend + i, last);
        }
        self.blend = 0;
        self.length = length;
    }
    /// Stop in the middle of the timeline.
    fn conceal(&mut self) {
        self.state = State::Conceal;
        self.waited = 0;
        self.underruns += 1;
        self.dry_since = (self.depth_samples() == 0).then_some(self.concealed_samples);
        // One stall is no reason for a larger target, but losses that go on are.
        if self.calm < RELATED {
            let more = (self.target + 1).min(MAX_JITTER_TARGET);
            self.needs.suffer(more);
            self.want(more);
        }
        self.calm = 0;
        self.stable = 0;
        self.catching_up = false;
        self.credit = 0;
        let mut history = [0.; 2 * MAX_LAG];
        if !self.copy_before(self.head, &mut history) || !self.voice.start(&history) {
            self.voice.period = 0;
            self.arm_fade();
        }
    }
    /// Go on with the audio at `head`, but if a voice is still being continued, not before
    /// it is where that audio fits.
    fn resume(&mut self) {
        self.delay = 0;
        let mut ahead = [0.; WINDOW];
        let there = self.copy(self.head, &mut ahead) == WINDOW;
        if self.voice.is_audible() {
            let mut going = [0.; WINDOW + RANGE];
            let voice = &self.voice;
            let going = &mut going[..WINDOW + voice.period];
            for (i, x) in going.iter_mut().enumerate() {
                *x = voice.cycle[(voice.position + i) % voice.period];
            }
            if there
                && let Some(found) = align(&ahead, going, Prefer::First)
                && found.score >= ALIKE
            {
                self.delay = found.offset;
            }
        }
        // A sound that returns out of silence needs a longer fade than a mere level.
        if self.state == State::Conceal && self.voice.period == 0 && there && !is_flat(&ahead) {
            let last = self.last;
            self.arm_crossfade(WINDOW, |_, _| Some(last));
        }
        if self.delay == 0 {
            self.enter();
        }
    }
    fn enter(&mut self) {
        self.state = State::Playing;
        self.gliding = false;
        self.waited = 0;
        if self.voice.period > 0 {
            self.arm_crossfade(RETURN, |b, _| Some(b.voice.next()));
            self.voice.period = 0;
        } else {
            self.arm_fade();
        }
    }
    /// Whether the frame that is missing now is probably still on its way. Then it is better to
    /// wait and catch up afterwards than to lose it.
    fn expected(&self) -> bool {
        let patience = self.needs.patience().min(MAX_PATIENCE) as u64;
        self.latency_samples() < patience * F && self.waited < patience
    }
    /// Move the playout position past missing frames to the oldest buffered audio.
    fn skip_gap(&mut self) {
        let oldest = self.buffered().next();
        if let Some(t) = oldest
            && t > self.head
        {
            self.head = t;
            self.phase = 0.;
        }
    }
    /// Playback may start once the target is really buffered. Under sustained loss that can
    /// never happen, so the wait is also bounded.
    fn ready(&self) -> bool {
        let depth = self.depth_samples();
        if self.held || depth == 0 {
            return false;
        }
        let missing = self.buffered().next().is_some_and(|t| t > self.head);
        if missing && self.expected() {
            return false;
        }
        depth >= self.target as u64 * F || self.waited >= self.target.max(PATIENCE) as u64
    }
    /// Make room on the timeline for a frame that ends at `end`.
    fn make_room(&mut self, end: u64) {
        let Some(oldest) = end.checked_sub(SLOTS as u64 * F).filter(|t| *t > self.head) else {
            return;
        };
        let lost = self.buffered().filter(|t| *t < oldest).count() as u64;
        self.overflows += lost;
        self.discarded_samples += lost * F;
        if self.state == State::Playing {
            let from = self.head;
            self.arm_crossfade(RETURN, |b, i| b.raw(from + i));
        }
        self.head = oldest;
        self.committed = self.committed.max(oldest);
        self.phase = 0.;
    }
    /// Drop one frame that was not begun yet: the oldest one of a pause, or else the oldest.
    fn drop_one(&mut self) {
        let whole = self.buffered().filter(|t| *t >= self.head);
        // The edges of a pause are quiet too, and may belong to a word.
        let paused = |t: u64| self.slot(t).is_some_and(|index| self.is_pause(index));
        let inside = |t: &u64| paused(*t) && paused(t + F) && t.checked_sub(F).is_some_and(paused);
        let Some(oldest) = whole.min_by_key(|t| (!inside(t), *t)) else {
            return;
        };
        self.slots[Self::index(oldest)].dropped = true;
        self.overflows += 1;
        self.discarded_samples += F;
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
        let overtaken = self.end.saturating_sub(end);
        if t < self.head {
            if t < self.committed || overtaken >= CEILING {
                self.late += 1;
                self.discarded_samples += F;
                // Its slot was not reused yet, so it is no duplicate of a played frame.
                if overtaken < CEILING {
                    self.needs.learn(t, us, (overtaken / F) as usize);
                    self.want(self.needs.target());
                }
                return false;
            }
            self.head = t;
        }
        if overtaken > 0 {
            self.reordered += 1
        }
        self.observe(t, us, (overtaken / F) as usize);
        self.make_room(end);
        self.end = self.end.max(end);
        let level = data.iter().map(|x| f32::from(*x).powi(2)).sum::<f32>() / FRAME as f32;
        let level = level.sqrt();
        self.level = level.max(self.level * FORGET);
        self.slots[idx] = Slot {
            start: Some(t),
            dropped: false,
            level,
        };
        self.audio[idx].copy_from_slice(data);
        if self.end - self.head > CEILING && self.buffered().count() > CEILING_FRAMES {
            self.drop_one();
        }
        self.received += 1;
        self.dry_since = None;
        self.fresh += 1;
        true
    }
    /// `x` crossfaded with the fade source at position `i`.
    fn faded(&self, i: usize, x: i16) -> i16 {
        if i >= self.length {
            return x;
        }
        let weight = if self.length == FADE {
            self.fade[i]
        } else {
            // The same curve, read between its points.
            let at = i as f64 * (FADE - 1) as f64 / (self.length - 1) as f64;
            let (low, part) = (at as usize, at.fract());
            let next = self.fade[(low + 1).min(FADE - 1)];
            self.fade[low] + (next - self.fade[low]) * part
        };
        let a = self.tail[i] as f64;
        (a + (x as f64 - a) * weight).round() as i16
    }
    fn mix(&mut self, x: i16) -> i16 {
        self.last = self.faded(self.blend, x);
        self.blend = (self.blend + 1).min(self.length);
        self.last
    }
    /// Render one 10 ms callback. No heap operations or synchronization.
    pub fn render(&mut self, out: &mut [i16; FRAME]) {
        self.render_traced(out, |_, _| ());
    }
    /// As `render`, and tells for each sample which audio it plays, or `None` for silence and
    /// concealment, and its value.
    pub fn render_traced(
        &mut self,
        out: &mut [i16; FRAME],
        mut trace: impl FnMut(Option<Source>, i16),
    ) {
        self.idle = if self.fresh > 0 { 0 } else { self.idle + 1 };
        self.fresh = 0;
        self.calm = self.calm.saturating_add(1);
        if self.held {
            if self.state == State::Playing {
                self.conceal();
            }
            // Another Mac may play soon, so nothing goes on here for longer than this fade.
            if self.voice.period > 0 {
                self.arm_crossfade(WINDOW, |b, _| Some(b.voice.next()));
                self.voice.period = 0;
            }
            self.gliding = false;
            self.delay = 0;
        }
        let stopped = |b: &Self| !b.gliding && b.delay == 0;
        if self.active && self.state != State::Playing && stopped(self) && self.ready() {
            self.skip_gap();
            self.resume();
        }
        if self.state == State::Playing {
            self.control();
            self.stretch();
        } else if stopped(self) {
            for x in out {
                let voice = self.voice.next();
                *x = self.mix(voice);
                trace(None, *x);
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
            if self.state == State::Playing && (self.head - self.grid).is_multiple_of(F) {
                self.pass_dropped();
            }
            let mut due = self.interpolated(self.head);
            if due.is_some() && self.state != State::Playing && self.delay == 0 {
                self.resume();
            } else if due.is_none() && self.state == State::Playing {
                self.conceal();
                // With much queued, go on there with the next callback instead.
                let near = self.latency_samples() <= self.target as u64 * F + BEHIND;
                self.gliding = near && self.depth_samples() > 0 && !self.expected();
            }
            if self.delay > 0 {
                due = None;
            }
            if due.is_none() {
                self.concealed_samples += 1;
            }
            let value = due.unwrap_or_else(|| self.voice.next());
            *x = self.mix(value);
            let source = due.map(|_| Source {
                timestamp: self.head,
                merged: std::mem::take(&mut self.merged),
            });
            trace(source, *x);
            if self.delay > 0 {
                self.delay -= 1;
                if self.delay == 0 {
                    self.enter();
                }
                continue;
            }
            // With nothing queued, hold position so that late audio is still playable.
            if due.is_some() || self.gliding {
                self.phase += step;
                let consumed = self.phase as u64;
                self.phase -= consumed as f64;
                self.head = self.head.saturating_add(consumed);
            }
        }
        self.committed = self.committed.max(self.head);
    }
    /// Per-callback target decay and drift correction, frozen outside Playing.
    fn control(&mut self) {
        let goal = self.desired().max(self.needs.target());
        if goal < self.target {
            self.stable += 1;
            // What was needed is remembered for long enough. Below the start, wait until
            // drift correction has followed.
            let followed = self.latency_samples() <= (self.target + MARGIN) as u64 * F;
            let due = if self.target > self.initial {
                self.stable >= 10
            } else if followed {
                self.stable >= 1000
            } else {
                self.stable -= 1;
                false
            };
            if due {
                self.target -= 1;
                self.stable = 0;
            }
        }
        // Drift correction is not for catching up.
        if !self.catching_up {
            let err = self.latency_samples() as f64 / 48. - self.target as f64 * 10.;
            self.filtered += (err - self.filtered) / 100.;
            self.ppm = (40. * self.filtered).clamp(-300., 300.);
        }
    }
    /// Skip dropped frames at the playout position.
    fn pass_dropped(&mut self) {
        let from = self.head;
        while self.slot(self.head).is_some_and(|i| self.slots[i].dropped) {
            self.head += F;
        }
        if self.head != from {
            self.arm_crossfade(RETURN, |b, i| b.raw(from + i));
        }
    }
    /// Leave out or repeat periods of the voice at the start of a callback, so that the latency
    /// returns to the target, or the audio lasts until more arrives. At most one search.
    fn stretch(&mut self) {
        let target = self.target as u64 * F;
        let excess = self.latency_samples().saturating_sub(target);
        self.behind = if excess > BEHIND { self.behind + 1 } else { 0 };
        self.catching_up = if self.catching_up {
            excess > F / 2
        } else {
            excess > FAR_BEHIND || self.behind >= LASTING
        };
        self.rest = self.rest.saturating_sub(FRAME);
        if !self.catching_up {
            self.credit = 0;
            if self.idle >= IDLE && self.rest == 0 && self.blend >= self.length {
                self.slow_down();
            }
            return;
        }
        let share = if excess > FAR_BEHIND { HURRY } else { EASE };
        self.credit = (self.credit + share).min(2 * MAX_LAG);
        if self.blend < self.length {
            return;
        }
        let most = excess as usize + FRAME / 2;
        let pause = self.unbroken_pause(WINDOW + PAUSE_LAG);
        if pause >= WINDOW + MIN_LAG {
            self.leave_out((pause - WINDOW).min(most), true);
        } else if self.credit >= MAX_LAG {
            let there = self.unbroken(WINDOW + MAX_LAG);
            if there >= WINDOW + MIN_LAG {
                self.leave_out((there - WINDOW).min(most).min(MAX_LAG), false);
            }
        }
    }
    /// Leave out at most `most` samples, by fading to audio that is as much later.
    fn leave_out(&mut self, most: usize, pause: bool) {
        let mut ahead = [0.; WINDOW + PAUSE_LAG];
        self.copy(self.head, &mut ahead);
        let least = most.saturating_sub(RANGE).max(MIN_LAG);
        let found = align(&ahead[..WINDOW], &ahead[least..WINDOW + most], Prefer::Last);
        let lag = match found {
            // Without any shape, all places are the same.
            None => most,
            Some(Match { score, .. }) if score < ALIKE && !pause && self.credit < 2 * MAX_LAG => {
                return;
            }
            Some(found) => least + found.offset,
        };
        let from = self.head;
        self.arm_crossfade(WINDOW, |b, i| b.interpolated(from + i));
        self.head += lag as u64;
        self.merged += lag as u64;
        self.caught_up_samples += lag as u64;
        if !pause {
            self.credit = self.credit.saturating_sub(lag);
        }
    }
    /// Repeat a period if playback is about to run dry.
    fn slow_down(&mut self) {
        let left = self.unbroken(NEARLY_DRY + 1);
        if !(WINDOW..=NEARLY_DRY).contains(&left) {
            return;
        }
        let mut around = [0.; MAX_LAG + WINDOW];
        let (before, ahead) = around.split_at_mut(MAX_LAG);
        if !self.copy_before(self.head, before) || self.copy(self.head, ahead) < WINDOW {
            return;
        }
        let candidates = &around[..MAX_LAG - MIN_LAG + WINDOW];
        let Some(found) = align(&around[MAX_LAG..], candidates, Prefer::Last) else {
            return;
        };
        if found.score < VERY_ALIKE || is_flat(&around[..MAX_LAG]) {
            return;
        }
        let lag = MAX_LAG - found.offset;
        let from = self.head;
        self.arm_crossfade(WINDOW, |b, i| b.interpolated(from + i));
        self.head -= lag as u64;
        self.rest = 4 * lag;
    }
}
