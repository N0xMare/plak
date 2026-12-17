//! Bytes as lowercase hex text in runner JSON payloads, and the serde
//! adapter (`#[serde(with = "...")]`) the payload types carry them with.

use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

use super::{ExecutionBackendError, invalid_request};

pub(super) fn malformed() -> ExecutionBackendError {
    invalid_request("runner wire value is malformed")
}

/// Encodes raw instruction paths and file slices for runner JSON payloads.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Decodes raw bytes from runner JSON payloads.
///
/// # Errors
/// Refuses odd-length text or a non-hexadecimal byte.
pub fn unhex(text: &str) -> Result<Vec<u8>, ExecutionBackendError> {
    if !text.len().is_multiple_of(2) {
        return Err(malformed());
    }
    (0..text.len())
        .step_by(2)
        .map(|index| {
            text.get(index..index + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(malformed)
        })
        .collect()
}

pub(super) fn serialize<S: Serializer>(
    bytes: &impl AsRef<[u8]>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&hex(bytes.as_ref()))
}

pub(super) fn deserialize<'de, D: Deserializer<'de>, T: TryFrom<Vec<u8>>>(
    deserializer: D,
) -> Result<T, D::Error> {
    let bytes = unhex(&String::deserialize(deserializer)?).map_err(D::Error::custom)?;
    T::try_from(bytes).map_err(|_| D::Error::custom("runner wire bytes have the wrong length"))
}
