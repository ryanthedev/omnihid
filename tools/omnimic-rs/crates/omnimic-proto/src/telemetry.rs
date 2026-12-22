//! Studio path selection. Times and RTT samples are monotonic milliseconds.
use crate::packet::{AckPayload, LAN, OVERLAY};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Send {
    Lan,
    Overlay,
    Both,
}
#[derive(Default, Debug)]
pub struct Path {
    pub srtt: f64,
    pub rttvar: f64,
    last: Option<u64>,
}
impl Path {
    fn observe(&mut self, now: u64, rtt: f64) {
        if self.last.is_none() {
            self.srtt = rtt;
            self.rttvar = rtt / 2.;
        } else {
            self.rttvar += ((rtt - self.srtt).abs() - self.rttvar) / 4.;
            self.srtt += (rtt - self.srtt) / 8.;
        }
        self.last = Some(now)
    }
    pub fn timeout(&self) -> f64 {
        (self.srtt + 4. * self.rttvar).max(60.)
    }
    pub fn qualified(&self, now: u64) -> bool {
        self.last
            .is_some_and(|at| (now.saturating_sub(at) as f64) < self.timeout())
    }
}
pub struct Telemetry {
    pub lan: Path,
    pub overlay: Path,
    start: u64,
    send: Send,
    fail: Option<u64>,
    probes: [Option<u64>; 10],
    since: u64,
}
impl Telemetry {
    pub fn new(start: u64) -> Self {
        Self {
            lan: Path::default(),
            overlay: Path::default(),
            start,
            send: Send::Lan,
            fail: None,
            probes: [None; 10],
            since: 0,
        }
    }
    /// Only pass authenticated replies matched to outstanding challenges.
    pub fn ack(&mut self, path: u8, now: u64, rtt: u64) {
        match path {
            LAN => self.lan.observe(now, rtt as f64),
            OVERLAY => self.overlay.observe(now, rtt as f64),
            _ => panic!("unknown path"),
        }
    }
    pub fn lan_probe(&mut self, now: u64, rtt: u64) {
        // Recovery probes are spaced 200 ms apart, independently of the
        // shorter ACK deadline on a path carrying continuous audio.
        if self.probes[9].is_none_or(|last| now.saturating_sub(last) > 250) {
            self.probes.fill(None);
            self.since = now;
        }
        self.ack(LAN, now, rtt);
        self.probes.rotate_left(1);
        self.probes[9] = Some(now);
    }
    pub fn tick(&mut self, now: u64) -> Send {
        let healthy = self.lan.qualified(now);
        match self.send {
            Send::Lan if !healthy && now.saturating_sub(self.start) >= 60 => {
                self.fail = Some(now);
                self.probes.fill(None);
                self.send = Send::Both;
            }
            Send::Both
                if self.fail.is_some_and(|at| now.saturating_sub(at) >= 250)
                    && self.overlay.qualified(now) =>
            {
                self.send = Send::Overlay
            }
            Send::Overlay if !self.overlay.qualified(now) => self.send = Send::Both,
            _ => {}
        }
        if self.probes[0].is_some_and(|at| now.saturating_sub(at) <= 2000)
            && now.saturating_sub(self.since) >= 2000
            && healthy
        {
            self.send = Send::Lan;
            self.fail = None;
        }
        self.send
    }
}
pub const PLAYING: u32 = 1;
pub fn playout_alive(a: &AckPayload, generation: u32) -> bool {
    a.rendered_gen == generation
        && a.state_flags & PLAYING != 0
        && a.rendered_samples > 0
        && a.callback_age_us < 60_000
}
