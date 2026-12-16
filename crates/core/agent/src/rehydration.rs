//! Bounded canonical persistence for the harness-plan component of rehydration.
//!
//! It preserves only immutable profile-compiler facts and carries no
//! session topology, conversation state, providers, credentials, callbacks,
//! executors, or trait objects.

use std::fmt;

use plakous_model::{Digest, DigestDomain};
use thiserror::Error;

use crate::profile::{
    HARNESS_COMPILER_INPUT_ENCODING_VERSION, HARNESS_PROFILE_COMPILER_REVISION,
    HARNESS_PROFILE_ENCODING_VERSION, HARNESS_PROFILE_SCHEMA_VERSION,
    HARNESS_STRATEGY_CATALOG_REVISION, HarnessCompilerInputs, HarnessProfileCompiler,
    HarnessProfileSpec, ProfileError, RESOLVED_HARNESS_PLAN_ENCODING_VERSION, ResolvedHarnessPlan,
    canonical_compiler_input_bytes, canonical_plan_bytes, canonical_profile_bytes,
    decode_canonical_compiler_inputs, decode_canonical_profile,
};

/// Application/runtime-policy interpretation bound into the harness-plan
/// component. Frozen; a change bumps the runtime format epoch instead.
pub const RUNTIME_POLICY_REVISION: u32 = 5;
/// Canonical JSON envelope format emitted by this codec.
pub const HARNESS_PLAN_COMPONENT_FORMAT_VERSION: u32 = 2;
/// Hard limit for one encoded envelope.
pub(crate) const MAX_HARNESS_PLAN_COMPONENT_BYTES: usize = 2 * 1024 * 1024;

const MAGIC: &str = "PLAKHPC";
const ENVELOPE_KIND: u8 = 1;
const MANIFEST_DIGEST_VERSION: u32 = 1;
const MAX_PROFILE_BYTES: usize = 256 * 1024;
const MAX_INPUT_BYTES: usize = 512 * 1024;
const MAX_PLAN_BYTES: usize = 1024 * 1024;

/// Reconstructible neutral facts for one harness plan, not a session snapshot.
#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessPlanComponentManifest {
    profile_schema_version: u32,
    compiler_revision: u32,
    strategy_catalog_revision: u32,
    runtime_policy_version: u32,
    profile_encoding_version: u32,
    compiler_input_encoding_version: u32,
    resolved_plan_encoding_version: u32,
    #[serde(with = "canonical_json")]
    profile_bytes: Vec<u8>,
    #[serde(with = "canonical_json")]
    compiler_input_bytes: Vec<u8>,
    #[serde(with = "canonical_json")]
    resolved_plan_bytes: Vec<u8>,
    profile_digest: Digest,
    resolved_plan_digest: Digest,
}

// These three codecs already emit JSON. Embed their exact bytes without
// charging a second encoding against the plan's envelope limit.
mod canonical_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::value::RawValue;

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let raw: &RawValue = serde_json::from_slice(bytes).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Vec<u8>, D::Error> {
        Ok(<&RawValue>::deserialize(decoder)?.get().as_bytes().to_vec())
    }
}

impl fmt::Debug for HarnessPlanComponentManifest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HarnessPlanComponentManifest")
            .field("profile_schema_version", &self.profile_schema_version)
            .field("compiler_revision", &self.compiler_revision)
            .field("strategy_catalog_revision", &self.strategy_catalog_revision)
            .field("runtime_policy_version", &self.runtime_policy_version)
            .field("profile_encoding_version", &self.profile_encoding_version)
            .field(
                "compiler_input_encoding_version",
                &self.compiler_input_encoding_version,
            )
            .field(
                "resolved_plan_encoding_version",
                &self.resolved_plan_encoding_version,
            )
            .field(
                "profile_bytes",
                &format_args!("<{} bytes>", self.profile_bytes.len()),
            )
            .field(
                "compiler_input_bytes",
                &format_args!("<{} bytes>", self.compiler_input_bytes.len()),
            )
            .field(
                "resolved_plan_bytes",
                &format_args!("<{} bytes>", self.resolved_plan_bytes.len()),
            )
            .field("profile_digest", &self.profile_digest)
            .field("resolved_plan_digest", &self.resolved_plan_digest)
            .finish()
    }
}

impl HarnessPlanComponentManifest {
    /// Returns the application/runtime-policy version bound by the caller.
    #[must_use]
    pub const fn runtime_policy_version(&self) -> u32 {
        self.runtime_policy_version
    }

    /// Returns the recorded plan identity without treating it as reconstruction data.
    #[must_use]
    pub const fn resolved_plan_digest(&self) -> &Digest {
        &self.resolved_plan_digest
    }
}

/// Versioned, integrity-bound canonical harness-plan component envelope.
#[derive(Clone, Eq, PartialEq)]
pub struct HarnessPlanComponentEnvelope {
    manifest: HarnessPlanComponentManifest,
}

impl fmt::Debug for HarnessPlanComponentEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HarnessPlanComponentEnvelope")
            .field("manifest", &self.manifest)
            .finish()
    }
}

impl HarnessPlanComponentEnvelope {
    /// Captures only validated, reconstructible compiler-owned data.
    ///
    /// # Errors
    ///
    /// Fails when the supplied plan is not exactly reproducible from the
    /// supplied profile and inputs, or any canonical payload exceeds a bound.
    pub fn capture(
        profile: &HarnessProfileSpec,
        inputs: &HarnessCompilerInputs,
        plan: &ResolvedHarnessPlan,
        runtime_policy_version: u32,
    ) -> Result<Self, HarnessManifestCodecError> {
        if runtime_policy_version == 0 {
            return Err(HarnessManifestCodecError::ZeroRuntimePolicyVersion);
        }
        let profile_bytes = canonical_profile_bytes(profile)?;
        let compiler_input_bytes = canonical_compiler_input_bytes(inputs)?;
        let resolved_plan_bytes = canonical_plan_bytes(plan)?;
        check_component_bounds(&profile_bytes, &compiler_input_bytes, &resolved_plan_bytes)?;

        let reproduced = HarnessProfileCompiler::new().compile(profile, inputs)?;
        if reproduced.plan_digest() != plan.plan_digest()
            || canonical_plan_bytes(&reproduced)? != resolved_plan_bytes
        {
            return Err(HarnessManifestCodecError::InconsistentPlan);
        }
        Ok(Self {
            manifest: HarnessPlanComponentManifest {
                profile_schema_version: profile.schema_version(),
                compiler_revision: plan.compiler_revision(),
                strategy_catalog_revision: HARNESS_STRATEGY_CATALOG_REVISION,
                runtime_policy_version,
                profile_encoding_version: HARNESS_PROFILE_ENCODING_VERSION,
                compiler_input_encoding_version: HARNESS_COMPILER_INPUT_ENCODING_VERSION,
                resolved_plan_encoding_version: RESOLVED_HARNESS_PLAN_ENCODING_VERSION,
                profile_bytes,
                compiler_input_bytes,
                resolved_plan_bytes,
                profile_digest: profile.content_digest()?,
                resolved_plan_digest: *plan.plan_digest(),
            },
        })
    }

    /// Encodes this component in its sole canonical JSON representation.
    ///
    /// # Errors
    ///
    /// Fails when a component or the complete envelope exceeds its bound.
    pub fn encode(&self) -> Result<Vec<u8>, HarnessManifestCodecError> {
        let body = encode_manifest(&self.manifest)?;
        let integrity = digest_manifest_bytes(&body)?;
        let bytes = serde_json::to_vec(&(
            MAGIC,
            HARNESS_PLAN_COMPONENT_FORMAT_VERSION,
            ENVELOPE_KIND,
            &self.manifest,
            integrity,
        ))
        .map_err(|_| HarnessManifestCodecError::Malformed)?;
        if bytes.len() > MAX_HARNESS_PLAN_COMPONENT_BYTES {
            return Err(HarnessManifestCodecError::EnvelopeTooLarge);
        }
        Ok(bytes)
    }

    /// Returns the contained neutral harness-plan component.
    #[must_use]
    pub const fn manifest(&self) -> &HarnessPlanComponentManifest {
        &self.manifest
    }
}

/// Exact harness-plan reconstruction result suitable for a session controller.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub(crate) enum HarnessPlanReadiness {
    /// A freshly compiled trusted plan exactly matches the recorded plan.
    Exact(ResolvedHarnessPlan),
    /// Valid persisted data requires an unavailable historical component.
    Mismatch(HarnessPlanMismatch),
}

/// Typed reason why exact harness-plan reconstruction is not ready.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub(crate) enum HarnessPlanMismatch {
    /// The recorded profile schema is unavailable.
    #[error("unsupported harness profile schema version {found}")]
    ProfileSchema {
        /// Persisted profile-schema version.
        found: u32,
    },
    /// The exact historical compiler is unavailable.
    #[error("unavailable harness compiler revision {found}")]
    CompilerRevision {
        /// Persisted compiler revision.
        found: u32,
    },
    /// The exact historical closed strategy catalog is unavailable.
    #[error("unavailable harness strategy catalog revision {found}")]
    StrategyCatalogRevision {
        /// Persisted strategy-catalog revision.
        found: u32,
    },
    /// The caller does not implement the recorded runtime-policy semantics.
    #[error("unavailable runtime policy version {found}")]
    RuntimePolicyVersion {
        /// Persisted runtime-policy version.
        found: u32,
    },
    /// A compiler-owned canonical component encoding is unavailable.
    #[error("unavailable {component} encoding version {found}")]
    ComponentEncoding {
        /// Stable component name.
        component: &'static str,
        /// Persisted encoding version.
        found: u32,
    },
    /// The stored profile bytes are invalid or disagree with their identity.
    #[error("recorded harness profile does not validate")]
    Profile,
    /// The stored immutable compiler inputs do not validate.
    #[error("recorded harness compiler inputs do not validate")]
    CompilerInputs,
    /// Deterministic recompilation failed under the recorded requirements.
    #[error("recorded harness plan cannot be recompiled")]
    Recompilation,
    /// Recompilation did not reproduce the recorded plan identity and bytes.
    #[error("recompiled harness plan does not exactly match the recorded plan")]
    Plan,
}

/// Decodes, verifies, and recompiles the harness-plan component.
///
/// Unknown envelope versions/tags, malformed fields, trailing bytes, corrupt
/// integrity, zero runtime-policy versions, and oversized data fail closed.
/// Available-component disagreements remain typed readiness mismatches.
///
/// # Errors
///
/// Returns [`HarnessManifestCodecError`] for invalid durable bytes.
pub(crate) fn rehydrate_harness_plan(
    bytes: &[u8],
    available_runtime_policy_version: u32,
) -> Result<HarnessPlanReadiness, HarnessManifestCodecError> {
    if available_runtime_policy_version == 0 {
        return Err(HarnessManifestCodecError::ZeroRuntimePolicyVersion);
    }
    let envelope = decode_envelope(bytes)?;
    let manifest = envelope.manifest;
    if manifest.profile_schema_version != HARNESS_PROFILE_SCHEMA_VERSION {
        return Ok(mismatch(HarnessPlanMismatch::ProfileSchema {
            found: manifest.profile_schema_version,
        }));
    }
    if manifest.compiler_revision != HARNESS_PROFILE_COMPILER_REVISION {
        return Ok(mismatch(HarnessPlanMismatch::CompilerRevision {
            found: manifest.compiler_revision,
        }));
    }
    if manifest.strategy_catalog_revision != HARNESS_STRATEGY_CATALOG_REVISION {
        return Ok(mismatch(HarnessPlanMismatch::StrategyCatalogRevision {
            found: manifest.strategy_catalog_revision,
        }));
    }
    if manifest.runtime_policy_version != available_runtime_policy_version {
        return Ok(mismatch(HarnessPlanMismatch::RuntimePolicyVersion {
            found: manifest.runtime_policy_version,
        }));
    }
    for (component, found, available) in [
        (
            "profile",
            manifest.profile_encoding_version,
            HARNESS_PROFILE_ENCODING_VERSION,
        ),
        (
            "compiler-input",
            manifest.compiler_input_encoding_version,
            HARNESS_COMPILER_INPUT_ENCODING_VERSION,
        ),
        (
            "resolved-plan",
            manifest.resolved_plan_encoding_version,
            RESOLVED_HARNESS_PLAN_ENCODING_VERSION,
        ),
    ] {
        if found != available {
            return Ok(mismatch(HarnessPlanMismatch::ComponentEncoding {
                component,
                found,
            }));
        }
    }

    let Ok(profile) = decode_canonical_profile(&manifest.profile_bytes) else {
        return Ok(mismatch(HarnessPlanMismatch::Profile));
    };
    if profile.schema_version() != manifest.profile_schema_version
        || profile.content_digest()? != manifest.profile_digest
    {
        return Ok(mismatch(HarnessPlanMismatch::Profile));
    }
    let Ok(inputs) = decode_canonical_compiler_inputs(&manifest.compiler_input_bytes) else {
        return Ok(mismatch(HarnessPlanMismatch::CompilerInputs));
    };
    let Ok(plan) = HarnessProfileCompiler::new().compile(&profile, &inputs) else {
        return Ok(mismatch(HarnessPlanMismatch::Recompilation));
    };
    if plan.plan_digest() != &manifest.resolved_plan_digest
        || canonical_plan_bytes(&plan)? != manifest.resolved_plan_bytes
    {
        return Ok(mismatch(HarnessPlanMismatch::Plan));
    }
    Ok(HarnessPlanReadiness::Exact(plan))
}

const fn mismatch(reason: HarnessPlanMismatch) -> HarnessPlanReadiness {
    HarnessPlanReadiness::Mismatch(reason)
}

fn encode_manifest(
    manifest: &HarnessPlanComponentManifest,
) -> Result<Vec<u8>, HarnessManifestCodecError> {
    if manifest.runtime_policy_version == 0 {
        return Err(HarnessManifestCodecError::ZeroRuntimePolicyVersion);
    }
    check_component_bounds(
        &manifest.profile_bytes,
        &manifest.compiler_input_bytes,
        &manifest.resolved_plan_bytes,
    )?;
    if manifest.profile_encoding_version == 0
        || manifest.compiler_input_encoding_version == 0
        || manifest.resolved_plan_encoding_version == 0
    {
        return Err(HarnessManifestCodecError::ZeroVersion);
    }
    if manifest.profile_digest.domain() != DigestDomain::HarnessProfileSpec
        || manifest.resolved_plan_digest.domain() != DigestDomain::ResolvedHarnessPlan
    {
        return Err(HarnessManifestCodecError::InvalidDigest);
    }
    serde_json::to_vec(manifest).map_err(|_| HarnessManifestCodecError::Malformed)
}

fn decode_envelope(
    bytes: &[u8],
) -> Result<HarnessPlanComponentEnvelope, HarnessManifestCodecError> {
    use serde::Deserialize;
    if bytes.len() > MAX_HARNESS_PLAN_COMPONENT_BYTES {
        return Err(HarnessManifestCodecError::EnvelopeTooLarge);
    }
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let (magic, found, tag, manifest, integrity): (
        &str,
        u32,
        u8,
        HarnessPlanComponentManifest,
        Digest,
    ) = Deserialize::deserialize(&mut decoder).map_err(|_| HarnessManifestCodecError::Malformed)?;
    decoder
        .end()
        .map_err(|_| HarnessManifestCodecError::TrailingBytes)?;
    if magic != MAGIC {
        return Err(HarnessManifestCodecError::InvalidMagic);
    }
    if found != HARNESS_PLAN_COMPONENT_FORMAT_VERSION {
        return Err(HarnessManifestCodecError::UnsupportedEnvelopeVersion { found });
    }
    if tag != ENVELOPE_KIND {
        return Err(HarnessManifestCodecError::UnknownTag { tag });
    }
    if integrity.domain() != DigestDomain::HarnessPlanComponentManifest {
        return Err(HarnessManifestCodecError::InvalidDigest);
    }
    if digest_manifest_bytes(&encode_manifest(&manifest)?)? != integrity {
        return Err(HarnessManifestCodecError::IntegrityMismatch);
    }
    if serde_json::to_vec(&(magic, found, tag, &manifest, integrity))
        .map_err(|_| HarnessManifestCodecError::Malformed)?
        != bytes
    {
        return Err(HarnessManifestCodecError::Malformed);
    }
    Ok(HarnessPlanComponentEnvelope { manifest })
}

fn digest_manifest_bytes(bytes: &[u8]) -> Result<Digest, HarnessManifestCodecError> {
    Digest::sha256(
        DigestDomain::HarnessPlanComponentManifest,
        MANIFEST_DIGEST_VERSION,
        &[bytes],
    )
    .map_err(|error| HarnessManifestCodecError::Profile(error.into()))
}

fn check_component_bounds(
    profile: &[u8],
    inputs: &[u8],
    plan: &[u8],
) -> Result<(), HarnessManifestCodecError> {
    if profile.len() > MAX_PROFILE_BYTES
        || inputs.len() > MAX_INPUT_BYTES
        || plan.len() > MAX_PLAN_BYTES
    {
        return Err(HarnessManifestCodecError::ComponentTooLarge);
    }
    Ok(())
}

/// Fail-closed framing and validation errors for persisted component bytes.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum HarnessManifestCodecError {
    /// The complete envelope exceeds its hard bound.
    #[error("harness-plan component envelope is too large")]
    EnvelopeTooLarge,
    /// One embedded compiler-owned component exceeds its hard bound.
    #[error("harness-plan component is too large")]
    ComponentTooLarge,
    /// Runtime-policy version zero is reserved.
    #[error("runtime policy version must be nonzero")]
    ZeroRuntimePolicyVersion,
    /// A persisted component or digest version is zero.
    #[error("persisted component version must be nonzero")]
    ZeroVersion,
    /// Capture inputs do not reproduce the supplied plan.
    #[error("harness plan is inconsistent with its profile and compiler inputs")]
    InconsistentPlan,
    /// The fixed envelope magic is absent.
    #[error("invalid harness-plan component magic")]
    InvalidMagic,
    /// The outer JSON envelope version is not implemented.
    #[error("unsupported harness-plan component envelope version {found}")]
    UnsupportedEnvelopeVersion {
        /// Persisted envelope version.
        found: u32,
    },
    /// A closed JSON tag is not implemented.
    #[error("unknown harness-plan component tag {tag}")]
    UnknownTag {
        /// Persisted tag.
        tag: u8,
    },
    /// Bytes are truncated or contain an impossible length.
    #[error("malformed harness-plan component encoding")]
    Malformed,
    /// Bytes remain after the fixed envelope fields.
    #[error("harness-plan component encoding has trailing bytes")]
    TrailingBytes,
    /// A digest has the wrong domain, algorithm, or version.
    #[error("invalid harness-plan component digest identity")]
    InvalidDigest,
    /// The embedded integrity digest disagrees with the manifest bytes.
    #[error("harness-plan component integrity mismatch")]
    IntegrityMismatch,
    /// A compiler-owned component failed validation.
    #[error(transparent)]
    Profile(#[from] ProfileError),
}

#[cfg(test)]
mod tests;
