//! Random gateway ids, shared by the relay client and the relay server core.

use crate::gateway::protocol::UuidText;
use crate::gateway::protocol::{HexDigest, envelope::RelayEnvelope};
use sha2::{Digest, Sha256};

const HEX: &[u8; 16] = b"0123456789abcdef";

pub(in crate::transport) fn relay_scope(envelope: &RelayEnvelope) -> HexDigest {
    let mut hash = Sha256::new();
    hash.update(b"plak-gateway-v3-relay-scope");
    for part in [
        envelope.method.as_bytes(),
        envelope.url.as_bytes(),
        envelope.expected.account_binding.as_str().as_bytes(),
        &envelope.expected.generation.to_be_bytes(),
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    HexDigest::from_bytes(&hash.finalize().into())
}

/// A fresh random version 4 UUID.
pub(in crate::transport) fn random_uuid() -> Option<UuidText> {
    let mut bytes = [0_u8; 16];
    #[cfg(target_arch = "wasm32")]
    getrandom::fill(&mut bytes).ok()?;
    #[cfg(not(target_arch = "wasm32"))]
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    let text = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    UuidText::new(text).ok()
}
