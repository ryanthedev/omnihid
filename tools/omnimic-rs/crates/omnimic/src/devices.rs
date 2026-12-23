//! `omnimic devices`: what the HAL offers, by the exact names that the config accepts.
use crate::audio::backend::{AudioBackend, BackendError, Transport};
use serde_json::{Value, json};

fn transport_name(transport: Transport) -> String {
    match transport {
        Transport::Unknown => "unknown".into(),
        Transport::BuiltIn => "built_in".into(),
        Transport::Usb => "usb".into(),
        Transport::Bluetooth => "bluetooth".into(),
        Transport::Virtual => "virtual".into(),
        Transport::Aggregate => "aggregate".into(),
        Transport::Other(code) => format!("other_{code:08x}"),
    }
}
pub fn list<B: AudioBackend>(backend: &B) -> Result<Value, BackendError> {
    let default = backend.default_input()?;
    let one = |d: crate::audio::backend::DeviceInfo| {
        json!({
            "name": d.name,
            "uid": d.uid,
            "transport": transport_name(d.transport),
            "input_channels": d.input_channels,
            "output_channels": d.output_channels,
            "sample_rate": d.sample_rate,
            "default_input": default == Some(d.id),
        })
    };
    Ok(backend.list_devices()?.into_iter().map(one).collect())
}

#[cfg(test)]
#[test]
fn devices_are_listed_with_the_default_marked() {
    use crate::audio::backend::FakeBackend;
    let backend = FakeBackend::new(
        vec![
            FakeBackend::device(4, "Mic", Transport::Usb),
            FakeBackend::device(9, "BlackHole 2ch", Transport::Virtual),
        ],
        Some(4),
    );
    let devices = list(&backend).unwrap();
    assert_eq!(devices[0]["name"], "Mic");
    assert_eq!(devices[0]["transport"], "usb");
    assert_eq!(devices[0]["default_input"], true);
    assert_eq!(devices[1]["transport"], "virtual");
    assert_eq!(devices[1]["default_input"], false);
}
