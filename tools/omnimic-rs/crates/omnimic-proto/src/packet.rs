//! Fixed-width v1 datagrams. Parsed headers are untrusted until open succeeds.
pub const HEADER: usize = 32;
pub const TAG: usize = 16;
pub const AUDIO_SIZE: usize = 1008;
/// Content of an acknowledgement. Whoever changes it must raise `handshake::VERSION`.
pub const ACK_SIZE: usize = 92;
pub const AUDIO: u8 = 1;
pub const SILENCE: u8 = 2;
pub const HEARTBEAT: u8 = 4;
pub const ACK: u8 = 8;
pub const PROBE: u8 = 16;
pub const CONTROL: u8 = 0;
pub const PCM: u8 = 1;
pub const RESERVED_OPUS: u8 = 2;
pub const LAN: u8 = 1;
pub const OVERLAY: u8 = 2;
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Error {
    Length,
    Version,
    Flags,
    Codec,
    Path,
    Authentication,
    Replay,
    Session,
    Rekey,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Header {
    pub flags: u8,
    pub codec: u8,
    pub path_id: u8,
    pub session_id: u64,
    pub route_gen: u32,
    pub seq: u32,
    pub timestamp_samples: u64,
}
impl Header {
    pub fn encode(self) -> [u8; HEADER] {
        let mut b = [0; HEADER];
        b[..4].copy_from_slice(b"OMIC");
        b[4..8].copy_from_slice(&[1, self.flags, self.codec, self.path_id]);
        b[8..16].copy_from_slice(&self.session_id.to_be_bytes());
        b[16..20].copy_from_slice(&self.route_gen.to_be_bytes());
        b[20..24].copy_from_slice(&self.seq.to_be_bytes());
        b[24..].copy_from_slice(&self.timestamp_samples.to_be_bytes());
        b
    }
    pub fn parse(b: &[u8]) -> Result<Self, Error> {
        if b.len() < HEADER {
            return Err(Error::Length);
        }
        if &b[..5] != b"OMIC\x01" {
            return Err(Error::Version);
        }
        let (codec, size) = match b[5] {
            AUDIO => (PCM, 960),
            ACK => (CONTROL, ACK_SIZE),
            SILENCE => (CONTROL, 0),
            HEARTBEAT | PROBE => (CONTROL, 8),
            _ => return Err(Error::Flags),
        };
        if b[6] != codec {
            return Err(Error::Codec);
        }
        if !matches!(b[7], LAN | OVERLAY) {
            return Err(Error::Path);
        }
        if b.len() != HEADER + size + TAG {
            return Err(Error::Length);
        }
        Ok(Self {
            flags: b[5],
            codec,
            path_id: b[7],
            session_id: u64::from_be_bytes(b[8..16].try_into().unwrap()),
            route_gen: u32::from_be_bytes(b[16..20].try_into().unwrap()),
            seq: u32::from_be_bytes(b[20..24].try_into().unwrap()),
            timestamp_samples: u64::from_be_bytes(b[24..32].try_into().unwrap()),
        })
    }
}

/// Fields appear in wire order. The two 64-bit fields occupy bytes 16..32.
macro_rules! ack {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
        pub struct AckPayload {
            $(pub $field: $ty),+
        }

        impl AckPayload {
            pub fn encode(self) -> [u8; ACK_SIZE] {
                let mut bytes = [0; ACK_SIZE];
                let mut dst = &mut bytes[..];
                $(
                    dst.split_off_mut(..size_of::<$ty>()).unwrap()
                        .copy_from_slice(&self.$field.to_be_bytes());
                )+
                debug_assert!(dst.is_empty());
                bytes
            }

            pub fn decode(mut bytes: &[u8]) -> Result<Self, Error> {
                if bytes.len() != ACK_SIZE {
                    return Err(Error::Length);
                }
                Ok(Self {
                    $($field: <$ty>::from_be_bytes(
                        bytes.split_off(..size_of::<$ty>()).unwrap().try_into().unwrap()
                    )),+
                })
            }
        }
    }
}

ack!(
    echo_seq: u32,
    rendered_gen: u32,
    state_flags: u32,
    jitter_us: u32,
    echo_challenge: u64,
    rendered_samples: u64,
    depth_samples: u32,
    target_samples: u32,
    received: u32,
    lost: u32,
    late: u32,
    reordered: u32,
    underruns: u32,
    overflows: u32,
    concealed_samples: u32,
    // By how much playing faster has lowered the latency.
    caught_up_samples: u32,
    // Audio that arrived, but too late or too much of it.
    discarded_samples: u32,
    // How long new audio waits in the sink now, as far as it is not played faster.
    latency_samples: u32,
    callback_age_us: u32,
    // The longest within the last one to two seconds, so that losing a few
    // acknowledgements hides nothing.
    arrival_gap_us: u32,
    sink_pause_us: u32,
);
