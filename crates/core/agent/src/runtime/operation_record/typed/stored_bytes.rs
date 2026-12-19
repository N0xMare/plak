//! Field adapters that store opaque bytes in a row body as padded base64
//! instead of a JSON list of integers. Only the row body's own field uses
//! them; the field type's own encoding, which feed facts, wire values and
//! digests may use, is unchanged.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer};

fn decode<'de, D: Deserializer<'de>>(decoder: D) -> Result<Vec<u8>, D::Error> {
    STANDARD
        .decode(<&str>::deserialize(decoder)?)
        .map_err(serde::de::Error::custom)
}

/// Variable-length bytes.
pub(in crate::runtime) mod vec {
    use super::{Deserializer, STANDARD, Serializer};
    use base64::Engine as _;

    pub(in crate::runtime) fn serialize<S: Serializer>(
        bytes: &[u8],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(in crate::runtime) fn deserialize<'de, D: Deserializer<'de>>(
        decoder: D,
    ) -> Result<Vec<u8>, D::Error> {
        super::decode(decoder)
    }
}

/// A fixed-width value: an identity or entropy of exactly its width.
pub(in crate::runtime) trait Fixed: Sized {
    type Bytes: AsRef<[u8]>;
    fn bytes(&self) -> Self::Bytes;
    fn from_bytes(bytes: &[u8]) -> Option<Self>;
}

impl<const N: usize> Fixed for [u8; N] {
    type Bytes = Self;

    fn bytes(&self) -> Self {
        *self
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok()
    }
}

impl Fixed for crate::SessionWorkflowId {
    type Bytes = [u8; plakous_model::SESSION_WORKFLOW_ROOT_ID_BYTES];

    fn bytes(&self) -> Self::Bytes {
        *self.as_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::new(bytes.try_into().ok()?).ok()
    }
}

impl Fixed for crate::manifest::ProcessSessionId {
    type Bytes = [u8; crate::manifest::PROCESS_SESSION_ID_BYTES];

    fn bytes(&self) -> Self::Bytes {
        self.as_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::new(bytes.try_into().ok()?).ok()
    }
}

/// A [`Fixed`] value.
pub(in crate::runtime) mod fixed {
    use super::{Deserializer, Fixed, STANDARD, Serializer};
    use base64::Engine as _;

    pub(in crate::runtime) fn serialize<T: Fixed, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(value.bytes()))
    }

    pub(in crate::runtime) fn deserialize<'de, T: Fixed, D: Deserializer<'de>>(
        decoder: D,
    ) -> Result<T, D::Error> {
        T::from_bytes(&super::decode(decoder)?)
            .ok_or_else(|| serde::de::Error::custom("stored bytes have the wrong width"))
    }
}
