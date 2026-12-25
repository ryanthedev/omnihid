//! Real-time scheduling for the threads that carry live audio.
use crate::{
    audio::rt::{Qos, clear_time_constraint, set_qos, set_time_constraint},
    denoise::Realtime,
    transport::Log,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// How one kind of thread is scheduled. A policy that the kernel refuses is logged once,
/// and audio goes on without it.
pub struct Schedule {
    what: &'static str,
    period: Duration,
    computation: Duration,
    constraint: Duration,
    log: Log,
    reported: AtomicBool,
}
impl Schedule {
    /// In milliseconds: how often the thread runs, how much of that it computes, and how
    /// soon after becoming ready it must be done.
    fn new(what: &'static str, period: u64, computation: u64, constraint: u64, log: &Log) -> Self {
        Self {
            what,
            period: Duration::from_millis(period),
            computation: Duration::from_millis(computation),
            constraint: Duration::from_millis(constraint),
            log: Arc::clone(log),
            reported: AtomicBool::new(false),
        }
    }
    /// Captures, processes and hands out one 10 ms frame at a time.
    pub fn dsp(log: &Log) -> Self {
        Self::new("DSP", 10, 3, 8, log)
    }
    /// A DFN3 hop costs about 1 to 2 ms, and its result is due when the next one starts.
    pub fn denoiser(log: &Log) -> Self {
        Self::new("DFN3 worker", 10, 3, 8, log)
    }
    /// Writes 5 ms blocks to OmniMic.driver.
    pub fn driver_feed(log: &Log) -> Self {
        Self::new("virtual microphone", 5, 1, 4, log)
    }
    /// Seals and sends audio packets, or receives and opens them. Either takes far less than
    /// a millisecond, but several may be waiting.
    pub fn media(log: &Log) -> Self {
        Self::new("UDP audio", 10, 2, 5, log)
    }
    fn report(&self, result: io::Result<()>) {
        let Err(e) = result else { return };
        if self.reported.swap(true, Ordering::Relaxed) {
            return;
        }
        let (log, what) = (Arc::clone(&self.log), self.what);
        // Writing the log may block, which the calling thread cannot afford.
        let line = format!("{what} thread is not real-time: {e}");
        if thread::Builder::new().spawn(move || log(&line)).is_err() {
            self.reported.store(false, Ordering::Relaxed);
        }
    }
}
impl Realtime for Schedule {
    fn enter(&self) {
        // Only a fallback in case the policy is refused. The kernel does not accept a class
        // from a thread that was real-time before.
        let _ = set_qos(Qos::UserInteractive);
        self.report(set_time_constraint(
            self.period,
            self.computation,
            self.constraint,
        ));
    }
    fn leave(&self) {
        self.report(clear_time_constraint());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::rt::has_time_constraint;
    use std::sync::mpsc;

    fn logging() -> (Log, mpsc::Receiver<(thread::ThreadId, String)>) {
        let (tx, rx) = mpsc::channel();
        let log: Log =
            Arc::new(move |line| tx.send((thread::current().id(), line.into())).unwrap());
        (log, rx)
    }
    #[test]
    fn every_schedule_is_accepted_and_can_be_left() {
        let (log, lines) = logging();
        for schedule in [
            Schedule::dsp,
            Schedule::denoiser,
            Schedule::driver_feed,
            Schedule::media,
        ] {
            let schedule = schedule(&log);
            thread::spawn(move || {
                for _ in 0..2 {
                    schedule.enter();
                    assert!(has_time_constraint().unwrap());
                    schedule.leave();
                    assert!(!has_time_constraint().unwrap());
                }
            })
            .join()
            .unwrap();
        }
        assert!(lines.recv_timeout(Duration::from_millis(100)).is_err());
    }
    #[test]
    fn a_refused_policy_is_logged_once_by_another_thread() {
        let (log, lines) = logging();
        // More computation than its deadline allows.
        let schedule = Schedule::new("test", 10, 9, 8, &log);
        let caller = thread::spawn(move || {
            for _ in 0..3 {
                schedule.enter();
                assert!(!has_time_constraint().unwrap());
            }
            thread::current().id()
        });
        let caller = caller.join().unwrap();
        let (logger, line) = lines.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(logger, caller);
        assert!(line.starts_with("test thread is not real-time: "), "{line}");
        assert!(lines.recv_timeout(Duration::from_millis(100)).is_err());
    }
}
