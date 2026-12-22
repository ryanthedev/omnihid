//! Platform boundary for the macOS audio engine.
pub use omnimic_dsp as dsp;

pub use mach2::mach_time::mach_timebase_info_data_t as Timebase;
pub use objc2_av_foundation::AVCaptureDevice;
pub use objc2_core_audio::AudioDeviceID;
pub use rtrb::RingBuffer;

#[cfg(test)]
#[test]
fn core_audio_bindings_and_callback_queue() {
    use objc2_core_audio_types::AudioTimeStamp;
    let _: Option<&AVCaptureDevice> = None;
    let _: Option<&AudioTimeStamp> = None;
    let (mut tx, mut rx) = RingBuffer::<(AudioDeviceID, Timebase)>::new(1);
    tx.push((1, Timebase { numer: 1, denom: 1 })).unwrap();
    assert_eq!(rx.pop().unwrap().0, 1);
}
