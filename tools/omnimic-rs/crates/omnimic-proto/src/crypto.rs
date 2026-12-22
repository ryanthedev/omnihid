//! Session times use monotonic milliseconds. Use a fresh session ID and secret on rekey.
use crate::{ChaCha20Poly1305, HkdfSha256, packet::*};
use chacha20poly1305::{AeadInPlace, KeyInit};
use zeroize::{ZeroizeOnDrop, Zeroizing};

#[derive(PartialEq, Eq)]
pub struct Secret(pub(crate) Zeroizing<[u8; 32]>);
impl ZeroizeOnDrop for Secret {}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
impl Secret {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }
    pub fn random() -> Result<Self, getrandom::Error> {
        let mut s = Self::new([0; 32]);
        getrandom::getrandom(s.0.as_mut())?;
        Ok(s)
    }
    fn derive(&self, id: u64, studio: bool) -> Self {
        let mut key = Self::new([0; 32]);
        let info: &[u8] = if studio {
            b"omnimic/v1/studio-to-sink"
        } else {
            b"omnimic/v1/sink-to-studio"
        };
        HkdfSha256::new(Some(&id.to_be_bytes()), self.0.as_ref())
            .expand(info, key.0.as_mut())
            .expect("fixed HKDF length");
        key
    }
    fn cipher(&self) -> ChaCha20Poly1305 {
        ChaCha20Poly1305::new((&*self.0).into())
    }
}

#[derive(Default)]
struct Replay {
    high: u32,
    bits: [u64; 4],
}
impl Replay {
    // Sequence modulo 256 identifies a bit uniquely within the current window.
    fn bit(&mut self, n: u32) -> (&mut u64, u64) {
        (&mut self.bits[(n as usize / 64) % 4], 1 << (n % 64))
    }
    fn commit(&mut self, n: u32) -> Result<(), Error> {
        if self.high.saturating_sub(n) >= 256 {
            return Err(Error::Replay);
        }
        if n > self.high {
            if n - self.high >= 256 {
                self.bits = [0; 4]
            } else {
                for i in self.high + 1..=n {
                    let (w, m) = self.bit(i);
                    *w &= !m;
                }
            }
            self.high = n;
        }
        let (w, m) = self.bit(n);
        if *w & m != 0 {
            return Err(Error::Replay);
        }
        *w |= m;
        Ok(())
    }
}

pub const REKEY_SEQ: u32 = 0xf0000000;
pub const REKEY_MS: u64 = 43_200_000;
fn nonce(seq: u32) -> [u8; 12] {
    let mut n = [0; 12];
    n[8..].copy_from_slice(&seq.to_be_bytes());
    n
}
pub struct Session {
    id: u64,
    tx: Secret,
    rx: Secret,
    start: u64,
    next: u32,
    replay: Replay,
}
impl Session {
    pub fn new(secret: &Secret, id: u64, studio: bool, now: u64) -> Self {
        Self {
            id,
            tx: secret.derive(id, studio),
            rx: secret.derive(id, !studio),
            start: now,
            next: 0,
            replay: Replay::default(),
        }
    }
    pub fn rekey_due(&self, now: u64) -> bool {
        self.next >= REKEY_SEQ || now.saturating_sub(self.start) >= REKEY_MS
    }
    /// Supply plaintext between header and tag slots. Session assigns ID and sequence.
    pub fn seal(&mut self, mut h: Header, d: &mut [u8], now: u64) -> Result<Header, Error> {
        if self.rekey_due(now) {
            return Err(Error::Rekey);
        }
        h.session_id = self.id;
        h.seq = self.next;
        d.get_mut(..HEADER)
            .ok_or(Error::Length)?
            .copy_from_slice(&h.encode());
        Header::parse(d)?;
        self.next += 1;
        let (aad, body) = d.split_at_mut(HEADER);
        let (p, t) = body.split_at_mut(body.len() - TAG);
        let tag = self
            .tx
            .cipher()
            .encrypt_in_place_detached(&nonce(h.seq).into(), aad, p)
            .map_err(|_| Error::Authentication)?;
        t.copy_from_slice(&tag);
        Ok(h)
    }
    /// Only consume plaintext on success.
    pub fn open(&mut self, d: &mut [u8]) -> Result<Header, Error> {
        let h = Header::parse(d)?;
        if h.session_id != self.id {
            return Err(Error::Session);
        }
        if h.seq >= REKEY_SEQ {
            return Err(Error::Rekey);
        }
        let (aad, body) = d.split_at_mut(HEADER);
        let (p, t) = body.split_at_mut(body.len() - TAG);
        self.rx
            .cipher()
            .decrypt_in_place_detached(&nonce(h.seq).into(), aad, p, (&*t).into())
            .map_err(|_| Error::Authentication)?;
        self.replay.commit(h.seq)?;
        Ok(h)
    }
}
pub struct Sessions {
    current: Session,
    previous: Option<(Session, u64)>,
}
impl Sessions {
    pub fn new(s: Session) -> Self {
        Self {
            current: s,
            previous: None,
        }
    }
    pub fn current(&mut self) -> &mut Session {
        &mut self.current
    }
    pub fn rotate(&mut self, next: Session, now: u64) -> Result<(), Error> {
        if next.id == self.current.id
            || self.previous.as_ref().is_some_and(|(s, _)| s.id == next.id)
        {
            return Err(Error::Session);
        }
        self.previous = Some((std::mem::replace(&mut self.current, next), now));
        Ok(())
    }
    pub fn expire(&mut self, now: u64) {
        if self
            .previous
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_sub(*at) >= 500)
        {
            self.previous = None;
        }
    }
    pub fn open(&mut self, d: &mut [u8], now: u64) -> Result<Header, Error> {
        self.expire(now);
        if Header::parse(d)?.session_id == self.current.id {
            return self.current.open(d);
        }
        self.previous.as_mut().ok_or(Error::Session)?.0.open(d)
    }
}
#[cfg(test)]
#[test]
fn sequence_limit() {
    let mut s = Session::new(&Secret::new([0; 32]), 1, true, 0);
    s.next = REKEY_SEQ - 1;
    let h = Header {
        flags: SILENCE,
        codec: CONTROL,
        path_id: LAN,
        session_id: 1,
        route_gen: 0,
        seq: 0,
        timestamp_samples: 0,
    };
    let mut d = [0; 48];
    assert_eq!(s.seal(h, &mut d, 1).unwrap().seq, REKEY_SEQ - 1);
    assert_eq!(s.seal(h, &mut d, 1), Err(Error::Rekey));
    assert_eq!(s.next, REKEY_SEQ);
}
