//! Versioned, domain-separated integrity digests.

use std::fmt;
use std::io::{self, Read};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// The hash algorithm carried by a [`Digest`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum DigestAlgorithm {
    /// SHA-256.
    Sha256,
}

impl DigestAlgorithm {
    const fn identifier(self) -> &'static [u8] {
        match self {
            Self::Sha256 => b"sha-256",
        }
    }
}

// One table defines each domain and its identifier, so the digest text
// encodes and decodes the same spelling the digest frame hashes.
macro_rules! digest_domains {
    ($($(#[doc = $doc:expr])* $variant:ident => $identifier:literal,)*) => {
        /// The semantic domain whose bytes a digest identifies.
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        #[non_exhaustive]
        pub enum DigestDomain {
            $($(#[doc = $doc])* $variant,)*
        }

        impl DigestDomain {
            const fn identifier(self) -> &'static [u8] {
                match self {
                    $(Self::$variant => $identifier,)*
                }
            }

            fn from_identifier(identifier: &[u8]) -> Option<Self> {
                match identifier {
                    $($identifier => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

digest_domains! {
    /// Sensitive replay envelope identity and raw payload.
    ReplayEnvelope => b"replay-envelope",
    /// All request-affecting inputs in a validated plan.
    RequestPlan => b"request-plan",
    /// One immutable protocol, route, model, profile, and capability binding.
    ModelBinding => b"model-binding",
    /// A canonical model-facing tool definition.
    ToolDefinition => b"tool-definition",
    /// Raw blob bytes.
    Blob => b"blob",
    /// Framed snapshot bytes.
    Snapshot => b"snapshot",
    /// Exact effect-authorization identity and policy inputs.
    EffectAuthorization => b"effect-authorization",
    /// One immutable host-local execution environment authority binding.
    ExecutionEnvironment => b"execution-environment",
    /// One explicit terminal effect-reconciliation assertion.
    EffectReconciliation => b"effect-reconciliation",
    /// One immutable result-carrier witness for promoted reconciliation audit.
    EffectReconciliationCarrier => b"effect-reconciliation-carrier",
    /// One complete canonical provider-operation response.
    ProviderOperation => b"provider-operation",
    /// One immutable data-only harness profile specification.
    HarnessProfileSpec => b"harness-profile-spec",
    /// One immutable compiled harness plan binding.
    ResolvedHarnessPlan => b"resolved-harness-plan",
    /// One closed core strategy-catalog revision.
    HarnessStrategyCatalog => b"harness-strategy-catalog",
    /// One canonical persisted harness-plan component manifest.
    HarnessPlanComponentManifest => b"harness-plan-component-manifest",
    /// One immutable semantic canonical-history segment.
    CanonicalHistorySegment => b"canonical-history-segment",
    /// Ordered immutable canonical-history segment identities.
    CanonicalHistory => b"canonical-history",
    /// One committed plus bounded-working model-visible projection.
    HistoryProjection => b"history-projection",
    /// One ordered canonical-item prefix independent of semantic segment boundaries.
    CanonicalItemPrefix => b"canonical-item-prefix",
    /// One immutable provider-neutral stable request prefix.
    StableRequestPrefix => b"stable-request-prefix",
    /// One exact scoped input-token measurement fact.
    TokenMeasurement => b"token-measurement",
    /// One exact context window and output reservation.
    ContextBudget => b"context-budget",
    /// One checked whole-projection context admission.
    ContextAdmission => b"context-admission",
    /// One closed whole-group context history plan or retained candidate.
    ContextPlan => b"context-plan",
    /// One runtime-owned branch cache-affinity identity.
    CacheAffinity => b"cache-affinity",
    /// One complete caller-selected provider configuration.
    SelectedProviderConfiguration => b"selected-provider-configuration",
    /// One complete compiled semantic provider configuration.
    EffectiveProviderConfiguration => b"effective-provider-configuration",
    /// One bounded provider-owned semantic evidence projection.
    ProviderSemanticEvidence => b"provider-semantic-evidence",
    /// One stable resolved provider/account/credential-authority binding.
    ProviderAuthorityBinding => b"provider-authority-binding",
    /// One model-visible prompt or tool-description string.
    Prompt => b"prompt",
}

/// An error constructing a versioned digest.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum DigestError {
    /// Format version zero is reserved and cannot be emitted.
    #[error("digest format version must be nonzero")]
    ZeroVersion,
}

/// Failure while hashing one declared-length stream into a canonical digest.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DigestStreamError {
    /// The digest revision was invalid.
    #[error(transparent)]
    Digest(#[from] DigestError),
    /// The source could not be read.
    #[error("digest stream read failed")]
    Io(#[from] io::Error),
    /// The stream length differed from its declared canonical length.
    #[error("digest stream length mismatch")]
    LengthMismatch,
}

/// A complete digest identity, including algorithm, domain, and format version.
///
/// Its serde form is one string, `<algorithm>:<domain>:<version>:<hex>`, such
/// as `sha-256:blob:1:` followed by 64 lowercase hex digits, using the same
/// algorithm and domain identifiers the digest frame hashes. Decoding accepts
/// only that exact spelling: an unknown identifier, a version with a sign or
/// leading zero, version zero, or any uppercase or short hex is refused.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct Digest {
    algorithm: DigestAlgorithm,
    domain: DigestDomain,
    version: u32,
    bytes: [u8; 32],
}

impl Digest {
    /// Hashes one exact declared-length byte stream without retaining it.
    ///
    /// The result is byte-for-byte identical to `sha256(domain, version,
    /// &[complete_bytes])`. EOF before `byte_len`, or any additional byte after
    /// it, fails rather than changing the canonical preimage.
    ///
    /// # Errors
    ///
    /// Returns an error for revision zero, a source read failure, or a stream
    /// whose observed length differs from `byte_len`.
    pub fn sha256_reader(
        domain: DigestDomain,
        version: u32,
        byte_len: u64,
        reader: &mut impl Read,
    ) -> Result<Self, DigestStreamError> {
        if version == 0 {
            return Err(DigestError::ZeroVersion.into());
        }
        let mut hasher = Sha256::new();
        hasher.update(b"plak-digest\0");
        update_frame(&mut hasher, DigestAlgorithm::Sha256.identifier());
        update_frame(&mut hasher, domain.identifier());
        hasher.update(version.to_be_bytes());
        hasher.update(length_bytes(1));
        hasher.update(byte_len.to_be_bytes());

        let mut remaining = byte_len;
        let mut chunk = [0_u8; 16 * 1024];
        while remaining > 0 {
            let maximum = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(chunk.len());
            let read = reader.read(&mut chunk[..maximum])?;
            if read == 0 {
                return Err(DigestStreamError::LengthMismatch);
            }
            hasher.update(&chunk[..read]);
            remaining -= u64::try_from(read).unwrap_or(u64::MAX);
        }
        if reader.read(&mut chunk[..1])? != 0 {
            return Err(DigestStreamError::LengthMismatch);
        }
        Ok(Self {
            algorithm: DigestAlgorithm::Sha256,
            domain,
            version,
            bytes: hasher.finalize().into(),
        })
    }

    /// Reconstructs a persisted SHA-256 digest identity from canonical fields.
    ///
    /// # Errors
    ///
    /// Returns [`DigestError::ZeroVersion`] when `version` is zero.
    pub fn from_sha256_bytes(
        domain: DigestDomain,
        version: u32,
        bytes: [u8; 32],
    ) -> Result<Self, DigestError> {
        if version == 0 {
            return Err(DigestError::ZeroVersion);
        }
        Ok(Self {
            algorithm: DigestAlgorithm::Sha256,
            domain,
            version,
            bytes,
        })
    }

    /// Computes a length-delimited SHA-256 digest over ordered byte parts.
    ///
    /// The algorithm ID, domain ID, format version, part count, and length of
    /// every part are hashed before the corresponding bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DigestError::ZeroVersion`] for reserved format version zero.
    pub fn sha256(
        domain: DigestDomain,
        version: u32,
        parts: &[&[u8]],
    ) -> Result<Self, DigestError> {
        if version == 0 {
            return Err(DigestError::ZeroVersion);
        }

        let mut hasher = Sha256::new();
        hasher.update(b"plak-digest\0");
        update_frame(&mut hasher, DigestAlgorithm::Sha256.identifier());
        update_frame(&mut hasher, domain.identifier());
        hasher.update(version.to_be_bytes());
        hasher.update(length_bytes(parts.len()));
        for part in parts {
            update_frame(&mut hasher, part);
        }
        let bytes: [u8; 32] = hasher.finalize().into();
        Ok(Self {
            algorithm: DigestAlgorithm::Sha256,
            domain,
            version,
            bytes,
        })
    }

    /// Returns the digest algorithm.
    #[must_use]
    pub const fn algorithm(self) -> DigestAlgorithm {
        self.algorithm
    }

    /// Returns the semantic digest domain.
    #[must_use]
    pub const fn domain(self) -> DigestDomain {
        self.domain
    }

    /// Returns the domain format version.
    #[must_use]
    pub const fn version(self) -> u32 {
        self.version
    }

    /// Returns the raw digest bytes.
    #[must_use]
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// Returns a stable length-framed encoding of the complete digest identity.
    ///
    /// This includes algorithm, domain, version, and raw bytes and is suitable
    /// for embedding one digest inside another versioned canonical preimage.
    #[must_use]
    pub fn identity_bytes(&self) -> Vec<u8> {
        let algorithm = self.algorithm.identifier();
        let domain = self.domain.identifier();
        let mut encoded = Vec::with_capacity(
            8_usize
                .saturating_mul(2)
                .saturating_add(algorithm.len())
                .saturating_add(domain.len())
                .saturating_add(4)
                .saturating_add(self.bytes.len()),
        );
        encoded.extend_from_slice(&length_bytes(algorithm.len()));
        encoded.extend_from_slice(algorithm);
        encoded.extend_from_slice(&length_bytes(domain.len()));
        encoded.extend_from_slice(domain);
        encoded.extend_from_slice(&self.version.to_be_bytes());
        encoded.extend_from_slice(&self.bytes);
        encoded
    }
}

/// Lowercase hexadecimal encoding of `bytes`.
#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

/// Decodes exactly 64 lowercase hexadecimal digits, the only spelling
/// [`hex_lower`] writes for 32 bytes. Uppercase digits are refused, so every
/// value has one text form.
#[must_use]
pub fn parse_hex_lower32(text: &str) -> Option<[u8; 32]> {
    fn nibble(digit: u8) -> Option<u8> {
        match digit {
            b'0'..=b'9' => Some(digit - b'0'),
            b'a'..=b'f' => Some(digit - b'a' + 10),
            _ => None,
        }
    }
    let digits: &[u8; 64] = text.as_bytes().try_into().ok()?;
    let mut bytes = [0_u8; 32];
    for (byte, [high, low]) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(bytes)
}

/// Serde for a fixed 32-byte value as its [`hex_lower`] text.
pub(crate) mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub(crate) fn serialize<S: Serializer>(
        bytes: &[u8; 32],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::hex_lower(bytes))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<[u8; 32], D::Error> {
        let text = String::deserialize(decoder)?;
        super::parse_hex_lower32(&text)
            .ok_or_else(|| D::Error::custom("expected 64 lowercase hex digits"))
    }
}

/// SHA-256 over the exact concatenation of `parts`.
///
/// This is the plain primitive: no domain separator, no version, and no length
/// framing, so `["ab", "c"]` and `["a", "bc"]` collide. It exists so callers
/// that already own their preimage stop hand-rolling a hasher. Anything that
/// needs a distinguishable, versioned identity wants [`Digest::sha256`]
/// instead, which frames every part and binds a [`DigestDomain`].
#[must_use]
pub fn sha256_bytes(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// Lowercase hex SHA-256 over the exact concatenation of `parts`.
///
/// Carries the same unframed contract as [`sha256_bytes`].
#[must_use]
pub fn sha256_hex(parts: &[&[u8]]) -> String {
    hex_lower(&sha256_bytes(parts))
}

fn update_frame(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update(length_bytes(bytes.len()));
    hasher.update(bytes);
}

fn length_bytes(length: usize) -> [u8; 8] {
    u64::try_from(length).unwrap_or(u64::MAX).to_be_bytes()
}

impl fmt::Display for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.bytes {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Digest")
            .field("algorithm", &self.algorithm)
            .field("domain", &self.domain)
            .field("version", &self.version)
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = |identifier| std::str::from_utf8(identifier).unwrap_or_default();
        serializer.collect_str(&format_args!(
            "{}:{}:{}:{self}",
            text(self.algorithm.identifier()),
            text(self.domain.identifier()),
            self.version,
        ))
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DigestText;

        impl de::Visitor<'_> for DigestText {
            type Value = Digest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a digest such as sha-256:blob:1:<64 lowercase hex digits>")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Digest, E> {
                parse_digest(text).ok_or_else(|| {
                    E::custom(format_args!(
                        "invalid digest, expected {}",
                        &self as &dyn de::Expected
                    ))
                })
            }
        }

        deserializer.deserialize_str(DigestText)
    }
}

fn parse_digest(text: &str) -> Option<Digest> {
    let mut fields = text.split(':');
    let (Some(algorithm), Some(domain), Some(version), Some(hex), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return None;
    };
    if algorithm.as_bytes() != DigestAlgorithm::Sha256.identifier()
        || version.starts_with('0')
        || !version.bytes().all(|digit| digit.is_ascii_digit())
    {
        return None;
    }
    Digest::from_sha256_bytes(
        DigestDomain::from_identifier(domain.as_bytes())?,
        version.parse().ok()?,
        parse_hex_lower32(hex)?,
    )
    .ok()
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
