//! Wire protocol boundary.

pub use base64::engine::general_purpose::STANDARD;
pub use chacha20poly1305::ChaCha20Poly1305;
pub type HkdfSha256 = hkdf::Hkdf<sha2::Sha256>;
use serde::{Deserialize, Serialize};

pub fn encode_json<T: Serialize>(message: &T) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(message)
}
pub fn decode_json<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> serde_json::Result<T> {
    serde_json::from_slice(bytes)
}

#[cfg(test)]
#[test]
fn key_material_and_json_bindings() {
    use base64::Engine;
    use chacha20poly1305::KeyInit;

    #[derive(Serialize, Deserialize)]
    struct Message {
        data: String,
    }
    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    HkdfSha256::new(None, b"test input")
        .expand(b"test key", key.as_mut())
        .unwrap();
    assert!(ChaCha20Poly1305::new_from_slice(key.as_ref()).is_ok());
    let bytes = b"test";
    let json = encode_json(&Message {
        data: STANDARD.encode(bytes),
    })
    .unwrap();
    let message: Message = decode_json(&json).unwrap();
    assert_eq!(STANDARD.decode(message.data).unwrap(), bytes);
}

pub mod crypto;
pub mod handshake;
pub mod jitter;
mod needs;
pub mod packet;
mod stretch;
pub mod telemetry;
