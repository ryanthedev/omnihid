//! Real-time callback trampoline: C buffer lists in, plain slices out.
use super::{
    Timebase,
    object::{Listener, address, check, get_blob, has},
};
use crate::{
    backend::BackendError,
    capture::{BufferRef, CaptureIo},
    playback::{BufferMut, PlaybackIo},
};
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp, AudioTimeStampFlags};
use std::{
    cell::UnsafeCell,
    ffi::c_void,
    mem::offset_of,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{NonNull, null},
    sync::atomic::{AtomicBool, Ordering},
};

/// More streams than any real device exposes. Outputs past this stay silent
/// because the HAL zeroes the buffers before each cycle.
const MAX_BUFFERS: usize = 64;

/// Validated `(data, samples, channels)` of each enabled buffer.
///
/// # Safety
/// `list` must point to a list with `mNumberBuffers` readable entries.
unsafe fn buffers(
    list: NonNull<AudioBufferList>,
) -> impl Iterator<Item = (NonNull<f32>, usize, usize)> {
    let list = list.as_ptr();
    // SAFETY: guaranteed by the caller. Raw places keep provenance over the
    // entries beyond the declared one-element array.
    let (count, first) = unsafe {
        (
            (*list).mNumberBuffers as usize,
            (&raw const (*list).mBuffers).cast::<AudioBuffer>(),
        )
    };
    (0..count).filter_map(move |i| {
        // SAFETY: `i` is below the entry count.
        let buffer = unsafe { *first.add(i) };
        let data = NonNull::new(buffer.mData.cast::<f32>())?;
        let channels = buffer.mNumberChannels as usize;
        let samples = buffer.mDataByteSize as usize / size_of::<f32>();
        let samples = samples - samples.checked_rem(channels)?;
        (data.is_aligned() && samples > 0).then_some((data, samples, channels))
    })
}

/// # Safety
/// Each non-null entry of `list` must hold its declared bytes of `f32`, unaliased
/// by writers until `body` returns.
unsafe fn with_inputs(list: NonNull<AudioBufferList>, body: impl FnOnce(&[BufferRef<'_>])) {
    let mut slots: [BufferRef<'_>; MAX_BUFFERS] = std::array::from_fn(|_| BufferRef {
        data: &[],
        channels: 1,
    });
    let mut used = 0;
    // SAFETY: forwarded from the caller; `buffers` checked null and alignment.
    for (slot, (data, len, channels)) in slots.iter_mut().zip(unsafe { buffers(list) }) {
        *slot = BufferRef {
            // SAFETY: as above.
            data: unsafe { std::slice::from_raw_parts(data.as_ptr(), len) },
            channels,
        };
        used += 1;
    }
    // An empty cycle is not progress, so let the stall watchdog see it.
    if used > 0 {
        body(&slots[..used]);
    }
}

/// # Safety
/// As [`with_inputs`], with every entry writable, distinct and unaliased.
unsafe fn with_outputs(list: NonNull<AudioBufferList>, body: impl FnOnce(&mut [BufferMut<'_>])) {
    let mut slots: [BufferMut<'_>; MAX_BUFFERS] = std::array::from_fn(|_| BufferMut {
        data: &mut [],
        channels: 1,
    });
    let mut used = 0;
    // SAFETY: forwarded from the caller; `buffers` checked null and alignment.
    for (slot, (data, len, channels)) in slots.iter_mut().zip(unsafe { buffers(list) }) {
        *slot = BufferMut {
            // SAFETY: as above, and the HAL gives each stream its own buffer.
            data: unsafe { std::slice::from_raw_parts_mut(data.as_ptr(), len) },
            channels,
        };
        used += 1;
    }
    if used > 0 {
        body(&mut slots[..used]);
    }
}

pub(super) struct Cycle {
    input: NonNull<AudioBufferList>,
    output: NonNull<AudioBufferList>,
    /// When the first input sample was captured, if the HAL says so.
    captured_ns: Option<u64>,
}

/// A callback body driven by one IO cycle.
pub(super) trait Callback: Send {
    /// Scope whose streams this callback does not use.
    const UNUSED_SCOPE: u32;
    /// # Safety
    /// `cycle` must hold the buffer lists of the IO cycle in progress.
    unsafe fn run(&mut self, cycle: &Cycle);
}
impl Callback for CaptureIo {
    const UNUSED_SCOPE: u32 = kAudioObjectPropertyScopeOutput;
    unsafe fn run(&mut self, cycle: &Cycle) {
        // The time now would make delayed audio look fresh and could give it to the wrong
        // route. Lasting trouble shows up as a stall, because nothing counts as progress.
        let Some(host_ns) = cycle.captured_ns else {
            return self.skip();
        };
        // SAFETY: the caller passes live HAL buffers in the checked format.
        unsafe { with_inputs(cycle.input, |b| self.capture(b, host_ns)) };
    }
}
impl Callback for PlaybackIo {
    const UNUSED_SCOPE: u32 = kAudioObjectPropertyScopeInput;
    unsafe fn run(&mut self, cycle: &Cycle) {
        // SAFETY: the caller passes live HAL buffers in the checked format.
        unsafe { with_outputs(cycle.output, |b| self.render(b)) };
    }
}

struct Context<T> {
    io: UnsafeCell<Box<T>>,
    timebase: Timebase,
    busy: AtomicBool,
    closed: AtomicBool,
}
impl<T: Callback> Context<T> {
    /// Run `body` unless closed. Sequential consistency makes either the close
    /// visible here, or this entry visible to [`Self::close`].
    fn enter(&self, body: impl FnOnce(&mut T)) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        if !self.closed.load(Ordering::SeqCst) {
            // SAFETY: `busy` admits one caller at a time and `close` waits for it.
            let io = unsafe { &mut *self.io.get() };
            // Unwinding into the HAL would be undefined. Closing instead stops the
            // heartbeat, which the supervisor reports as a stall.
            if catch_unwind(AssertUnwindSafe(|| body(io))).is_err() {
                self.closed.store(true, Ordering::SeqCst);
            }
        }
        self.busy.store(false, Ordering::SeqCst);
    }
    /// After this returns no callback can touch `io` again.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        while self.busy.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
    }
}

fn host_ticks(stamp: &AudioTimeStamp) -> Option<u64> {
    let valid = stamp.mFlags.contains(AudioTimeStampFlags::HostTimeValid);
    valid.then_some(stamp.mHostTime)
}

unsafe extern "C-unwind" fn io_proc<T: Callback>(
    _: AudioObjectID,
    _: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    input_time: NonNull<AudioTimeStamp>,
    output: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the `Context<T>` registered with this proc. It is freed
    // only after the HAL confirms the proc is destroyed.
    let context = unsafe { &*client.cast::<Context<T>>().cast_const() };
    context.enter(|io| {
        // SAFETY: the HAL passes valid timestamps for this cycle.
        let ticks = host_ticks(unsafe { input_time.as_ref() });
        let cycle = Cycle {
            input,
            output,
            captured_ns: ticks.map(|t| context.timebase.ticks_to_ns(t)),
        };
        // SAFETY: both lists belong to this cycle.
        unsafe { io.run(&cycle) };
    });
    0
}

/// Turn off streams in the direction this proc ignores. Without this, playing to
/// a loopback device also starts its input, which needs microphone consent.
fn disable_streams(
    id: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    scope: u32,
) -> Result<(), BackendError> {
    let streams = address(kAudioDevicePropertyStreams, scope);
    if !has(id, streams) || get_blob(id, streams)?.1 == 0 {
        return Ok(());
    }
    let count = get_blob(id, streams)?.1 / size_of::<AudioObjectID>();
    // `AudioHardwareIOProcStreamUsage`: pointer, count, then one zero flag each.
    let flags = offset_of!(AudioHardwareIOProcStreamUsage, mStreamIsOn);
    let size = flags + count * size_of::<u32>();
    let mut usage = vec![0_u64; size.div_ceil(8).max(2)];
    let base = usage.as_mut_ptr().cast::<AudioHardwareIOProcStreamUsage>();
    let count = u32::try_from(count).map_err(|_| BackendError::Format)?;
    // SAFETY: `usage` is aligned and at least as large as the struct. An
    // `AudioDeviceIOProcID` is an optional function pointer, hence pointer-sized.
    unsafe {
        (&raw mut (*base).mIOProc)
            .cast::<AudioDeviceIOProcID>()
            .write(proc_id);
        (&raw mut (*base).mNumberStreams).write(count);
    }
    let mut target = address(kAudioDevicePropertyIOProcStreamUsage, scope);
    // SAFETY: `size` bytes of `usage` are initialized and outlive the call.
    check(unsafe {
        AudioObjectSetPropertyData(
            id,
            NonNull::from(&mut target),
            0,
            null(),
            u32::try_from(size).map_err(|_| BackendError::Format)?,
            NonNull::from(usage.as_mut_slice()).cast(),
        )
    })
}

/// A running IOProc and the callback state it borrows.
pub struct HalStream<T> {
    id: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    /// `Some` until shut down. Points to a leaked `Box`.
    context: Option<NonNull<Context<T>>>,
    /// Dropped after the stream stops.
    _listeners: Vec<Listener>,
}
#[allow(private_bounds)] // `Callback` is an implementation detail of the two streams.
impl<T: Callback> HalStream<T> {
    pub(super) fn open(
        id: AudioObjectID,
        io: Box<T>,
        listeners: Vec<Listener>,
        start: bool,
    ) -> Result<Self, (BackendError, Box<T>)> {
        let context = NonNull::from(Box::leak(Box::new(Context {
            io: UnsafeCell::new(io),
            timebase: Timebase::system(),
            busy: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        })));
        let mut proc_id: AudioDeviceIOProcID = None;
        // SAFETY: `context` stays allocated until the proc is destroyed.
        let created = check(unsafe {
            AudioDeviceCreateIOProcID(
                id,
                Some(io_proc::<T>),
                context.as_ptr().cast(),
                NonNull::from(&mut proc_id),
            )
        });
        let mut stream = Self {
            id,
            proc_id,
            context: Some(context),
            _listeners: listeners,
        };
        let started = created
            .and_then(|()| disable_streams(id, proc_id, T::UNUSED_SCOPE))
            .and_then(|()| {
                if start {
                    // SAFETY: `proc_id` was created on this device.
                    check(unsafe { AudioDeviceStart(id, proc_id) })
                } else {
                    Ok(())
                }
            });
        match started {
            Ok(()) => Ok(stream),
            Err(error) => {
                let io = stream.shut_down().expect("not yet shut down");
                Err((error, io))
            }
        }
    }
    fn shut_down(&mut self) -> Option<Box<T>> {
        let context = self.context.take()?;
        let destroyed = self.proc_id.is_none() || {
            // SAFETY: `proc_id` was created on this device. Stopping an idle or
            // vanished device only returns an error; Destroy decides below.
            unsafe {
                AudioDeviceStop(self.id, self.proc_id);
                AudioDeviceDestroyIOProcID(self.id, self.proc_id) == 0
            }
        };
        // SAFETY: allocated in `open` and freed only below.
        unsafe { context.as_ref() }.close();
        if destroyed {
            // SAFETY: the HAL has forgotten the proc, so this is the sole owner.
            Some(unsafe { Box::from_raw(context.as_ptr()) }.io.into_inner())
        } else {
            // The HAL still knows the proc, so leak the small closed context it may
            // read. `close` guarantees nobody touches `io`, and it is never dropped
            // there, so moving the box out is a unique transfer.
            // SAFETY: as above.
            Some(unsafe { context.as_ref().io.get().read() })
        }
    }
    pub(super) fn close(mut self) -> Box<T> {
        self.shut_down().expect("a stream closes once")
    }
}
impl<T> Drop for HalStream<T> {
    fn drop(&mut self) {
        // `close` already took the context. A stream dropped without it must still
        // stop using the device, so gate the callback and leak what it borrows.
        if let Some(context) = self.context.take() {
            // SAFETY: allocated in `open`, never freed on this path, and `proc_id`
            // was created on this device.
            unsafe {
                context.as_ref().closed.store(true, Ordering::SeqCst);
                AudioDeviceStop(self.id, self.proc_id);
                AudioDeviceDestroyIOProcID(self.id, self.proc_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::capture_channel;
    use omnimic_dsp::FrameFlags;

    #[repr(C)]
    struct List<const N: usize> {
        count: u32,
        buffers: [AudioBuffer; N],
    }
    fn entry(data: *mut f32, samples: usize, channels: u32) -> AudioBuffer {
        AudioBuffer {
            mNumberChannels: channels,
            mDataByteSize: u32::try_from(samples * 4).unwrap(),
            mData: data.cast(),
        }
    }
    fn list<const N: usize>(buffers: [AudioBuffer; N]) -> List<N> {
        List {
            count: u32::try_from(N).unwrap(),
            buffers,
        }
    }

    #[test]
    fn inputs_skip_disabled_and_malformed_buffers() {
        let mut stereo = [1., 2., 3., 4., 5.];
        let mut mono = [6., 7.];
        let misaligned = stereo.as_mut_ptr().cast::<u8>().wrapping_add(1).cast();
        let mut raw = list([
            entry(std::ptr::null_mut(), 4, 1),
            entry(stereo.as_mut_ptr(), 5, 2),
            entry(mono.as_mut_ptr(), 2, 0),
            entry(misaligned, 1, 1),
            entry(mono.as_mut_ptr(), 0, 1),
            entry(mono.as_mut_ptr(), 2, 1),
        ]);
        let mut seen = Vec::new();
        // SAFETY: the list describes live local arrays.
        unsafe {
            with_inputs(NonNull::from(&mut raw).cast(), |b| {
                seen.extend(b.iter().map(|b| (b.data.to_vec(), b.channels)));
            });
        }
        // The odd trailing sample is not a whole stereo frame.
        assert_eq!(seen, [(vec![1., 2., 3., 4.], 2), (vec![6., 7.], 1)]);
    }
    #[test]
    fn outputs_reach_every_buffer() {
        let (mut left, mut right) = ([0.; 4], [0.; 4]);
        let mut raw = list([
            entry(left.as_mut_ptr(), 4, 1),
            entry(right.as_mut_ptr(), 4, 2),
        ]);
        // SAFETY: the list describes distinct live local arrays.
        unsafe {
            with_outputs(NonNull::from(&mut raw).cast(), |b| {
                assert_eq!((b[0].channels, b[1].channels), (1, 2));
                b.iter_mut().for_each(|b| b.data.fill(0.5));
            });
        }
        assert_eq!((left, right), ([0.5; 4], [0.5; 4]));
    }
    #[test]
    fn empty_lists_do_not_count_as_progress() {
        let mut raw = list([entry(std::ptr::null_mut(), 4, 1)]);
        // SAFETY: the only entry is null and is skipped.
        unsafe {
            with_inputs(NonNull::from(&mut raw).cast(), |_| panic!("called"));
            with_outputs(NonNull::from(&mut raw).cast(), |_| panic!("called"));
        }
    }

    #[test]
    fn audio_without_a_capture_time_is_not_progress() {
        let (mut io, mut reader, shared) = capture_channel();
        let mut samples = [0.5; 480];
        let mut input = list([entry(samples.as_mut_ptr(), 480, 1)]);
        let mut output = list([]);
        let mut cycle = Cycle {
            input: NonNull::from(&mut input).cast(),
            output: NonNull::from(&mut output).cast(),
            captured_ns: None,
        };
        // SAFETY: the lists describe live local arrays.
        unsafe { io.run(&cycle) };
        assert_eq!(shared.callbacks(), 0);
        assert!(reader.read(0).is_none());

        cycle.captured_ns = Some(1);
        // SAFETY: as above.
        unsafe { io.run(&cycle) };
        assert_eq!(shared.callbacks(), 1);
        let frame = reader.read(0).unwrap();
        assert_eq!(frame.pcm, [0.5; 480]);
        assert!(frame.flags.contains(FrameFlags::DISCONTINUITY));

        let mut stamp = AudioTimeStamp {
            mHostTime: 7,
            // SAFETY: plain C data, for which zeros are valid.
            ..unsafe { std::mem::zeroed() }
        };
        assert_eq!(host_ticks(&stamp), None);
        stamp.mFlags = AudioTimeStampFlags::HostTimeValid;
        assert_eq!(host_ticks(&stamp), Some(7));
    }

    struct Probe(u32);
    impl Callback for Probe {
        const UNUSED_SCOPE: u32 = 0;
        unsafe fn run(&mut self, _: &Cycle) {
            self.0 += 1;
        }
    }
    #[test]
    fn closing_or_panicking_ends_callbacks() {
        let context = |n| Context {
            io: UnsafeCell::new(Box::new(Probe(n))),
            timebase: Timebase::new(1, 1),
            busy: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        };
        let closed = context(0);
        closed.enter(|p| p.0 += 1);
        closed.close();
        closed.enter(|p| p.0 += 1);
        assert_eq!(closed.io.into_inner().0, 1);

        let poisoned = context(0);
        // `resume_unwind` skips the panic hook, keeping test output clean.
        poisoned.enter(|_| std::panic::resume_unwind(Box::new(())));
        poisoned.enter(|p| p.0 += 1);
        poisoned.close();
        assert_eq!(poisoned.io.into_inner().0, 0);
    }
}
