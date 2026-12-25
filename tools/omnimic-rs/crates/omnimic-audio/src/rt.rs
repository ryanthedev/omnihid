//! Scheduling helpers for the threads that feed or drain CoreAudio.
use mach2::{
    kern_return::{KERN_SUCCESS, kern_return_t},
    thread_policy::{
        THREAD_EXTENDED_POLICY, THREAD_EXTENDED_POLICY_COUNT, THREAD_TIME_CONSTRAINT_POLICY,
        THREAD_TIME_CONSTRAINT_POLICY_COUNT, thread_extended_policy, thread_policy_get,
        thread_policy_set, thread_time_constraint_policy,
    },
};
use std::{io, time::Duration};

use crate::hal::Timebase;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Qos {
    UserInteractive,
    UserInitiated,
    Utility,
}

/// Set the calling thread's QoS class. Do this before [`set_time_constraint`]:
/// the kernel drops a thread out of QoS once it has a real-time policy.
pub fn set_qos(qos: Qos) -> io::Result<()> {
    let class = match qos {
        Qos::UserInteractive => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        Qos::UserInitiated => libc::qos_class_t::QOS_CLASS_USER_INITIATED,
        Qos::Utility => libc::qos_class_t::QOS_CLASS_UTILITY,
    };
    // SAFETY: affects only the calling thread and takes no pointers.
    match unsafe { libc::pthread_set_qos_class_self_np(class, 0) } {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code)),
    }
}

fn policy(
    timebase: Timebase,
    period: Duration,
    computation: Duration,
    constraint: Duration,
) -> io::Result<thread_time_constraint_policy> {
    if computation.is_zero() || computation > constraint || constraint > period {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "need 0 < computation <= constraint <= period",
        ));
    }
    let ticks = |d: Duration| {
        u64::try_from(d.as_nanos())
            .ok()
            .and_then(|ns| u32::try_from(timebase.ns_to_ticks(ns)).ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "duration too long"))
    };
    Ok(thread_time_constraint_policy {
        period: ticks(period)?,
        computation: ticks(computation)?,
        constraint: ticks(constraint)?,
        preemptible: 1,
    })
}

/// Give the calling thread a Mach real-time policy.
pub fn set_time_constraint(
    period: Duration,
    computation: Duration,
    constraint: Duration,
) -> io::Result<()> {
    let mut policy = policy(Timebase::system(), period, computation, constraint)?;
    // SAFETY: `pthread_mach_thread_np` borrows this live thread's port, so there
    // is no right to release. The policy struct matches the flavor and count.
    let status = unsafe {
        thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            THREAD_TIME_CONSTRAINT_POLICY,
            (&raw mut policy).cast(),
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    check("thread_policy_set", status)
}

fn check(call: &str, status: kern_return_t) -> io::Result<()> {
    if status == KERN_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{call} failed with kern_return {status}"
        )))
    }
}

/// Return the calling thread to ordinary time sharing. Its QoS class stays lost, so this is
/// for a thread that still has to clean up or wait, not for one with long work to do.
pub fn clear_time_constraint() -> io::Result<()> {
    let mut policy = thread_extended_policy { timeshare: 1 };
    // SAFETY: as in `set_time_constraint`.
    let status = unsafe {
        thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            THREAD_EXTENDED_POLICY,
            (&raw mut policy).cast(),
            THREAD_EXTENDED_POLICY_COUNT,
        )
    };
    check("thread_policy_set", status)
}

/// Whether the kernel schedules the calling thread under a real-time policy.
pub fn has_time_constraint() -> io::Result<bool> {
    let mut policy = thread_time_constraint_policy {
        period: 0,
        computation: 0,
        constraint: 0,
        preemptible: 0,
    };
    let mut count = THREAD_TIME_CONSTRAINT_POLICY_COUNT;
    // The kernel sets this when the thread has no such policy, and reports the default one.
    let mut default = 0;
    // SAFETY: as in `set_time_constraint`. All out-pointers live through the call, and
    // `count` holds the size of `policy`.
    let status = unsafe {
        thread_policy_get(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            THREAD_TIME_CONSTRAINT_POLICY,
            (&raw mut policy).cast(),
            &raw mut count,
            &raw mut default,
        )
    };
    check("thread_policy_get", status)?;
    Ok(default == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn policy_is_expressed_in_mach_ticks() {
        let p = policy(Timebase::new(125, 3), MS * 10, MS * 2, MS * 5).unwrap();
        assert_eq!(
            (p.period, p.computation, p.constraint),
            (240_000, 48_000, 120_000)
        );
    }
    #[test]
    fn invalid_policies_are_rejected() {
        for (period, computation, constraint) in [
            (MS, Duration::ZERO, MS),
            (MS * 10, MS * 6, MS * 5),
            (MS * 10, MS, MS * 11),
            (MS * 10_000_000, MS, MS),
        ] {
            assert!(policy(Timebase::new(1, 1), period, computation, constraint).is_err());
        }
    }
    #[test]
    fn kernel_accepts_policies() {
        std::thread::spawn(|| {
            set_qos(Qos::UserInitiated).unwrap();
            assert!(!has_time_constraint().unwrap());
            set_time_constraint(MS * 10, MS, MS * 5).unwrap();
            assert!(has_time_constraint().unwrap());
            clear_time_constraint().unwrap();
            assert!(!has_time_constraint().unwrap());
            // QoS is gone for good, but the thread can become real-time again.
            assert!(set_qos(Qos::UserInitiated).is_err());
            set_time_constraint(MS * 10, MS, MS * 5).unwrap();
            assert!(has_time_constraint().unwrap());
        })
        .join()
        .unwrap();
    }
}
