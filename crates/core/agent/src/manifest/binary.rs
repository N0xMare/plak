//! Opaque component payloads use padded base64 rather than JSON integer arrays.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer};

use super::RuntimeManifestError;

pub(super) fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub(super) fn decode(data: &str) -> Result<Vec<u8>, RuntimeManifestError> {
    STANDARD
        .decode(data)
        .map_err(|_| RuntimeManifestError::Malformed)
}

pub(crate) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&encode(bytes))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>, T: From<Vec<u8>>>(
    decoder: D,
) -> Result<T, D::Error> {
    let data = <&str>::deserialize(decoder)?;
    decode(data)
        .map(Into::into)
        .map_err(serde::de::Error::custom)
}

// A reference must occupy the same space regardless of the payload it names.
// Keep this representation local to checkpoints; the model JSON is public.
pub(crate) mod digest {
    use plakous_model::{Digest, DigestDomain};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

    pub(crate) fn serialize<S: Serializer>(
        value: &Digest,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        (
            value.domain(),
            value.version(),
            super::encode(value.bytes()),
        )
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Digest, D::Error> {
        let (domain, version, data) = <(DigestDomain, u32, &str)>::deserialize(decoder)?;
        let bytes = super::decode(data)
            .map_err(D::Error::custom)?
            .try_into()
            .map_err(|_| D::Error::custom("invalid SHA-256 length"))?;
        Digest::from_sha256_bytes(domain, version, bytes).map_err(D::Error::custom)
    }
}
