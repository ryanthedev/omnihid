//! 48 kHz mono PCM. All timestamps in a generation share a frame grid.
use crate::packet::{LAN, OVERLAY};
pub const FRAME: usize = 480;
const F: u64 = FRAME as u64;
const FADE: usize = 96;
// One extra slot for partial consumption at the head.
const SLOTS: usize = 13;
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
    head: u64,
    end: u64,
    started: bool,
    phase: f64,
    filtered: f64,
    last_arrival: Option<(u64, u64)>,
    stable: usize,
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
            end: 0,
            started: false,
            phase: 0.,
            filtered: 0.,
            last_arrival: None,
            stable: 0,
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
        }
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn depth_samples(&self) -> u64 {
        self.end.saturating_sub(self.head)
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
        for s in &mut self.slots {
            s.start = None
        }
        self.started = false;
        self.last_arrival = None;
        self.head = 0;
        self.end = 0;
        self.phase = 0.;
        self.filtered = 0.;
        self.ppm = 0.;
        self.stable = 0;
        self.target = self.initial;
        self.jitter_us = 0.;
        self.state = if active {
            State::Prefill
        } else {
            State::Silent
        };
        self.tail.fill(self.last);
        self.blend = 0;
        true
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
        if t < self.head {
            if self.started || self.end - t > 12 * F {
                self.late += 1;
                return false;
            }
            self.head = t;
        }
        let idx = Self::index(t);
        if self.slots[idx].start == Some(t) {
            return false;
        }
        if end < self.end {
            self.reordered += 1
        }
        self.observe(t, us);
        self.end = self.end.max(end);
        if self.depth_samples() > 12 * F {
            for i in 0..FADE {
                self.tail[i] = self.sample(self.head + i as u64).unwrap_or(self.last);
            }
            self.blend = 0;
            self.overflows += 1;
            self.head = self.end - self.target as u64 * F;
        }
        self.slots[idx].start = Some(t);
        self.slots[idx].data.copy_from_slice(data);
        self.received += 1;
        true
    }
    fn mix(&mut self, x: i16) -> i16 {
        self.last = if self.blend < FADE {
            let i = self.blend;
            self.blend += 1;
            let a = self.tail[i] as f64;
            (a + (x as f64 - a) * self.fade[i]).round() as i16
        } else {
            x
        };
        self.last
    }
    /// Render one 10 ms callback. No heap operations or synchronization.
    pub fn render(&mut self, out: &mut [i16; FRAME]) {
        if self.active
            && self.state != State::Playing
            && self.depth_samples() >= self.target as u64 * F
        {
            self.state = State::Playing;
            self.started = true;
            if self.blend == FADE {
                self.tail.fill(0);
                self.blend = 0;
            }
        }
        if self.state != State::Playing {
            for x in out {
                *x = self.mix(0)
            }
            if self.state == State::Conceal {
                self.concealed_samples += F;
            }
            return;
        }
        if self.desired() < self.target {
            self.stable += 1;
            if self.stable >= 1000 {
                self.target -= 1;
                self.stable = 0;
            }
        }
        let err = self.depth_samples() as f64 / 48. - self.target as f64 * 10.;
        self.filtered += (err - self.filtered) / 100.;
        self.ppm = (40. * self.filtered).clamp(-300., 300.);
        let step = 1. + self.ppm / 1e6;
        for x in out {
            let value = if let Some(a) = self.sample(self.head) {
                if self.state == State::Conceal {
                    self.state = State::Playing;
                    self.tail.fill(0);
                    self.blend = 0;
                }
                let b = self.sample(self.head + 1).unwrap_or(a);
                (a as f64 + (b as f64 - a as f64) * self.phase).round() as i16
            } else {
                if self.state == State::Playing {
                    self.state = State::Conceal;
                    self.stable = 0;
                    self.underruns += 1;
                    self.target = (self.target + 1).min(8);
                    self.tail.fill(self.last);
                    self.blend = 0;
                }
                self.concealed_samples += 1;
                0
            };
            *x = self.mix(value);
            self.phase += step;
            let consumed = self.phase as u64;
            self.phase -= consumed as f64;
            self.head = self.head.saturating_add(consumed);
        }
    }
}
