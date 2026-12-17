//! Opaque provider-owned continuation state carried between model rounds.
//!
//! A provider family returns one [`ProviderState`] with a completed response
//! and receives the latest one back with the next preparation. The runtime
//! stores it as one row per session and kind and never decodes `bytes`; the
//! family owns `kind`, `version` and the encoding. A value is a cache, never
//! authority: a family that cannot decode it prepares a full request. It must
//! never hold credential material.

use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Maximum opaque bytes in one provider state.
pub const MAX_PROVIDER_STATE_BYTES: usize = 1024 * 1024;

/// Maximum bytes in one provider state kind.
pub const MAX_PROVIDER_STATE_KIND_BYTES: usize = 64;

/// The family-chosen name of one provider state format.
///
/// It is 1 to 64 printable ASCII bytes, without spaces.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ProviderStateKind(String);

impl ProviderStateKind {
    /// Validates one kind name.
    ///
    /// # Errors
    ///
    /// Rejects an empty, oversized or non-printable-ASCII name.
    pub fn new(kind: impl Into<String>) -> Result<Self, ProviderStateError> {
        let kind = kind.into();
        if kind.is_empty()
            || kind.len() > MAX_PROVIDER_STATE_KIND_BYTES
            || !kind.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(ProviderStateError::InvalidKind);
        }
        Ok(Self(kind))
    }

    /// Returns the kind name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ProviderStateKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// One provider-encoded state value: a kind, its version and opaque bytes.
///
/// Serde encodes the bytes as padded standard base64. `Debug` prints only
/// their length.
#[derive(Clone, Eq, PartialEq)]
pub struct ProviderState {
    kind: ProviderStateKind,
    version: u32,
    bytes: Arc<[u8]>,
}

impl ProviderState {
    /// Wraps provider-encoded bytes.
    ///
    /// # Errors
    ///
    /// Rejects version 0 and more than [`MAX_PROVIDER_STATE_BYTES`] bytes.
    pub fn new(
        kind: ProviderStateKind,
        version: u32,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<Self, ProviderStateError> {
        let bytes = bytes.into();
        if version == 0 {
            return Err(ProviderStateError::ZeroVersion);
        }
        if bytes.len() > MAX_PROVIDER_STATE_BYTES {
            return Err(ProviderStateError::TooLarge {
                bytes: bytes.len(),
                limit: MAX_PROVIDER_STATE_BYTES,
            });
        }
        Ok(Self {
            kind,
            version,
            bytes,
        })
    }

    /// Returns the family-chosen format name.
    #[must_use]
    pub const fn kind(&self) -> &ProviderStateKind {
        &self.kind
    }

    /// Returns the family-owned format version, at least 1.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Returns the opaque encoded bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the bytes when `kind` and `version` both match, else `None`.
    #[must_use]
    pub fn bytes_for(&self, kind: &str, version: u32) -> Option<&[u8]> {
        (self.kind.as_str() == kind && self.version == version).then_some(&*self.bytes)
    }
}

impl fmt::Debug for ProviderState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderState")
            .field("kind", &self.kind.as_str())
            .field("version", &self.version)
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .finish()
    }
}

#[derive(Serialize)]
struct ProviderStateRef<'a> {
    kind: &'a ProviderStateKind,
    version: u32,
    bytes: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderStateWire {
    kind: ProviderStateKind,
    version: u32,
    bytes: String,
}

impl Serialize for ProviderState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ProviderStateRef {
            kind: &self.kind,
            version: self.version,
            bytes: STANDARD.encode(&self.bytes),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProviderState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ProviderStateWire::deserialize(deserializer)?;
        if wire.bytes.len() > MAX_PROVIDER_STATE_BYTES.div_ceil(3) * 4 {
            return Err(serde::de::Error::custom(ProviderStateError::TooLarge {
                bytes: wire.bytes.len() / 4 * 3,
                limit: MAX_PROVIDER_STATE_BYTES,
            }));
        }
        // STANDARD requires canonical padding and rejects other alphabets.
        let bytes = STANDARD
            .decode(&wire.bytes)
            .map_err(|_| serde::de::Error::custom("provider state bytes are not base64"))?;
        Self::new(wire.kind, wire.version, bytes).map_err(serde::de::Error::custom)
    }
}

/// Why a provider state value was refused.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ProviderStateError {
    /// The kind was empty, longer than 64 bytes or not printable ASCII.
    #[error("provider state kind must be 1 to 64 printable ASCII bytes")]
    InvalidKind,
    /// Version 0 is reserved.
    #[error("provider state version must be at least 1")]
    ZeroVersion,
    /// The bytes exceeded the bound.
    #[error("provider state is {bytes} bytes, above the {limit}-byte limit")]
    TooLarge {
        /// Measured bytes.
        bytes: usize,
        /// Maximum bytes.
        limit: usize,
    },
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests {
    use super::*;

    fn kind(name: &str) -> ProviderStateKind {
        ProviderStateKind::new(name).expect("kind")
    }

    #[test]
    fn provider_state_kind_admits_exactly_1_to_64_printable_ascii_bytes() {
        assert!(ProviderStateKind::new("r").is_ok());
        assert!(ProviderStateKind::new("a".repeat(64)).is_ok());
        assert!(ProviderStateKind::new("family.state/v1:x").is_ok());
        for bad in [
            String::new(),
            "a".repeat(65),
            "has space".to_owned(),
            "tab\t".to_owned(),
            "é".to_owned(),
        ] {
            assert_eq!(
                ProviderStateKind::new(bad),
                Err(ProviderStateError::InvalidKind)
            );
        }
    }

    #[test]
    fn provider_state_bounds_version_and_bytes() {
        assert_eq!(
            ProviderState::new(kind("k"), 0, vec![1]),
            Err(ProviderStateError::ZeroVersion)
        );
        assert!(ProviderState::new(kind("k"), u32::MAX, Vec::new()).is_ok());
        assert!(ProviderState::new(kind("k"), 1, vec![0; MAX_PROVIDER_STATE_BYTES]).is_ok());
        assert_eq!(
            ProviderState::new(kind("k"), 1, vec![0; MAX_PROVIDER_STATE_BYTES + 1]),
            Err(ProviderStateError::TooLarge {
                bytes: MAX_PROVIDER_STATE_BYTES + 1,
                limit: MAX_PROVIDER_STATE_BYTES,
            })
        );
    }

    #[test]
    fn provider_state_serde_round_trips_and_validates() {
        let state = ProviderState::new(kind("family"), 3, b"\x00\xffstate".to_vec()).unwrap();
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"family","version":3,"bytes":"AP9zdGF0ZQ=="}"#
        );
        assert_eq!(serde_json::from_str::<ProviderState>(&json).unwrap(), state);
        for bad in [
            r#"{"kind":"","version":1,"bytes":""}"#,
            r#"{"kind":"k","version":0,"bytes":""}"#,
            r#"{"kind":"k","version":1,"bytes":"AP9zdGF0ZQ"}"#,
            r#"{"kind":"k","version":1,"bytes":"AP9z-GF0ZQ=="}"#,
            r#"{"kind":"k","version":1,"bytes":"","extra":1}"#,
        ] {
            assert!(serde_json::from_str::<ProviderState>(bad).is_err(), "{bad}");
        }
        let oversized = format!(
            r#"{{"kind":"k","version":1,"bytes":"{}"}}"#,
            STANDARD.encode(vec![0; MAX_PROVIDER_STATE_BYTES + 1])
        );
        assert!(serde_json::from_str::<ProviderState>(&oversized).is_err());
    }

    #[test]
    fn provider_state_bytes_for_requires_exact_kind_and_version() {
        let state = ProviderState::new(kind("family"), 2, b"x".to_vec()).unwrap();
        assert_eq!(state.bytes_for("family", 2), Some(&b"x"[..]));
        assert_eq!(state.bytes_for("family", 1), None);
        assert_eq!(state.bytes_for("other", 2), None);
    }

    #[test]
    fn provider_state_debug_shows_length_only() {
        let state = ProviderState::new(kind("k"), 1, b"resp_secretish".to_vec()).unwrap();
        let debug = format!("{state:?}");
        assert!(!debug.contains("resp_secretish"));
        assert!(debug.contains("<14 bytes>"));
    }
}
