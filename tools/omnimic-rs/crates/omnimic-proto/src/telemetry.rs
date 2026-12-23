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
/// Consecutive LAN recovery probe replies.
struct Streak {
    first: u64,
    last: u64,
    count: u32,
}
impl Streak {
    /// Recovery probes are spaced 200 ms apart, independently of the shorter
    /// ACK deadline on a path carrying continuous audio.
    fn unbroken(&self, now: u64) -> bool {
        now.saturating_sub(self.last) <= 250
    }
    /// Ten replies and two seconds of stability since the first of them.
    fn recovered(&self, now: u64) -> bool {
        self.count >= 10 && now.saturating_sub(self.first) >= 2000 && self.unbroken(now)
    }
}
pub struct Telemetry {
    pub lan: Path,
    pub overlay: Path,
    /// When LAN was last selected, at startup or on restoration.
    lan_since: u64,
    send: Send,
    /// When the current duplication window began. `None` while in `Send::Both` means
    /// startup duplication, which lasts only until LAN answers or misses its deadline.
    fail: Option<u64>,
    probes: Option<Streak>,
}
impl Telemetry {
    pub fn new(start: u64) -> Self {
        Self {
            lan: Path::default(),
            overlay: Path::default(),
            lan_since: start,
            send: Send::Lan,
            fail: None,
            probes: None,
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
        self.ack(LAN, now, rtt);
        let (first, count) = match &self.probes {
            Some(run) if run.unbroken(now) => (run.first, run.count.saturating_add(1)),
            _ => (now, 1),
        };
        self.probes = Some(Streak {
            first,
            last: now,
            count,
        });
    }
    pub fn tick(&mut self, now: u64) -> Send {
        // A newly selected LAN gets one full deadline to acknowledge live audio.
        let suspect = !self.lan.qualified(now)
            && now.saturating_sub(self.lan_since) as f64 >= self.lan.timeout();
        match self.send {
            Send::Lan if suspect => {
                self.fail = Some(now);
                self.probes = None;
                self.send = Send::Both;
            }
            // Overlay answered first at startup: let audio flow on it without cutting
            // short the LAN's own chance to qualify.
            Send::Lan if self.lan.last.is_none() && self.overlay.qualified(now) => {
                self.fail = None;
                self.send = Send::Both;
            }
            Send::Both if self.fail.is_none() => {
                if !suspect {
                    if self.lan.last.is_some() {
                        self.send = Send::Lan;
                    }
                } else if self.lan.last.is_none() && self.overlay.qualified(now) {
                    self.send = Send::Overlay;
                } else {
                    // Neither path is live at the deadline: fail over as usual.
                    self.fail = Some(now);
                    self.probes = None;
                }
            }
            Send::Both
                if self.fail.is_some_and(|at| now.saturating_sub(at) >= 250)
                    && self.overlay.qualified(now) =>
            {
                self.send = Send::Overlay
            }
            Send::Overlay if !self.overlay.qualified(now) => {
                self.fail = Some(now);
                self.send = Send::Both;
            }
            _ => {}
        }
        if self.send != Send::Lan && self.probes.as_ref().is_some_and(|p| p.recovered(now)) {
            self.send = Send::Lan;
            self.lan_since = now;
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
