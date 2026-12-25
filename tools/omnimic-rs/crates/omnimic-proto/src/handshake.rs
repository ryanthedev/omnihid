//! SSH control stream. The caller supplies trusted local interface bindings.
use crate::{STANDARD, crypto::Secret};
use base64::Engine;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr},
};
use zeroize::Zeroizing;
/// The router refuses a sink that says another version in its `Hello`.
pub const VERSION: u8 = 3;
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
pub enum Class {
    Lan,
    Overlay,
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub struct CandidateAddr {
    pub ip: IpAddr,
    pub prefix_len: u8,
    pub port: u16,
    pub if_index: u32,
    pub class: Class,
}
impl CandidateAddr {
    /// Allow only exact (interface, address) pairs from physical LAN discovery or configured overlay.
    pub fn allowed(&self, lan: &[(u32, IpAddr)], overlay: &[(u32, IpAddr)]) -> bool {
        let bindings = match self.class {
            Class::Lan => lan,
            Class::Overlay => overlay,
        };
        self.port != 0
            && self.if_index != 0
            && !self.ip.is_loopback()
            && !self.ip.is_unspecified()
            && !self.ip.is_multicast()
            && self.prefix_len <= if self.ip.is_ipv4() { 32 } else { 128 }
            && bindings.contains(&(self.if_index, self.ip))
    }
}
mod secret {
    use super::*;
    pub fn serialize<S: Serializer>(s: &Secret, out: S) -> Result<S::Ok, S::Error> {
        let mut buf = Zeroizing::new([0; 44]);
        STANDARD
            .encode_slice(s.0.as_ref(), buf.as_mut())
            .expect("base64 length");
        out.serialize_str(std::str::from_utf8(buf.as_ref()).unwrap())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Secret, D::Error> {
        let text = <&str>::deserialize(d)?;
        let mut s = Secret::new([0; 32]);
        if STANDARD.decode_slice(text, s.0.as_mut()) != Ok(32) {
            return Err(serde::de::Error::custom("invalid secret"));
        }
        Ok(s)
    }
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum Message {
    Hello {
        version: u8,
        codecs: Vec<u8>,
        candidates: Vec<CandidateAddr>,
    },
    Config {
        session_id: u64,
        #[serde(with = "secret")]
        secret_b64: Secret,
        codec: u8,
        route_gen: u32,
        active: bool,
        candidates: Vec<CandidateAddr>,
        /// The sink's own overlay address according to the Studio's configuration. This is
        /// authorization to bind exactly this address, and only if the sink holds it.
        #[serde(deserialize_with = "Option::deserialize")]
        sink_overlay: Option<Ipv4Addr>,
    },
    Ready {
        device_uid: String,
        render_callbacks: u64,
    },
    RouteFence {
        route_gen: u32,
        active: bool,
    },
    CandidatesUpdate {
        candidates: Vec<CandidateAddr>,
    },
    Rekey {
        session_id: u64,
        #[serde(with = "secret")]
        secret_b64: Secret,
    },
    /// Asks the sink for one `Meter` with the same `id`.
    MeterRequest {
        id: u32,
    },
    /// Everything that the sink has written to its output device so far.
    Meter {
        id: u32,
        /// Sum of squares of all samples.
        power: f64,
        samples: u64,
    },
}
const MAX: usize = 16384;
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid control frame")
}
pub fn write_frame(mut w: impl Write, m: &Message) -> io::Result<()> {
    let mut buf = Zeroizing::new(vec![0; MAX]);
    let mut cursor = io::Cursor::new(buf.as_mut_slice());
    serde_json::to_writer(&mut cursor, m).map_err(|_| invalid())?;
    let n = cursor.position() as usize;
    buf.truncate(n);
    w.write_all(&(buf.len() as u32).to_be_bytes())?;
    w.write_all(&buf)?;
    w.flush()
}
pub fn read_frame(mut r: impl Read) -> io::Result<Message> {
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let n = u32::from_be_bytes(size) as usize;
    if !(1..=MAX).contains(&n) {
        return Err(invalid());
    }
    let mut b = Zeroizing::new(vec![0; n]);
    r.read_exact(&mut b)?;
    serde_json::from_slice(&b).map_err(|_| invalid())
}
