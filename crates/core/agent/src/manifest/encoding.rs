//! Canonical bundle encodings of manifest metadata, provider configuration,
//! components, and ledger records.

#![allow(
    clippy::wildcard_imports,
    reason = "a split of the manifest module that shares its vocabulary"
)]

use super::*;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeManifestBundleMetadata {
    provenance: ProducerProvenance,
    pub(crate) topology: RuntimeTopology,
    #[serde(with = "lifecycle_envelope")]
    pub(crate) lifecycle: RuntimeLifecycle,
    interpreter_observation: Option<InterpreterObservation>,
    pub(crate) jobs: JobLedger,
    pub(crate) durability: RuntimeDurability,
}

pub(crate) fn encode_bundle_metadata(
    manifest: &RuntimeManifest,
) -> Result<Vec<u8>, RuntimeManifestError> {
    encode_bundle_metadata_value(&RuntimeManifestBundleMetadata {
        provenance: manifest.provenance.clone(),
        topology: manifest.topology,
        lifecycle: manifest.lifecycle.clone(),
        interpreter_observation: manifest.interpreter_observation.clone(),
        jobs: manifest.jobs.clone(),
        durability: manifest.durability,
    })
}

pub(crate) fn encode_bundle_metadata_value(
    metadata: &RuntimeManifestBundleMetadata,
) -> Result<Vec<u8>, RuntimeManifestError> {
    json(metadata)
}

mod lifecycle_envelope {
    use super::{RuntimeLifecycle, RuntimeLifecycleCodec};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::value::RawValue;

    pub(super) fn serialize<S: Serializer>(
        value: &RuntimeLifecycle,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let bytes = RuntimeLifecycleCodec::encode(value).map_err(serde::ser::Error::custom)?;
        let raw: &RawValue = serde_json::from_slice(&bytes).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        decoder: D,
    ) -> Result<RuntimeLifecycle, D::Error> {
        let raw = <&RawValue>::deserialize(decoder)?;
        RuntimeLifecycleCodec::decode(raw.get().as_bytes()).map_err(serde::de::Error::custom)
    }
}

pub(crate) fn decode_bundle_metadata(
    bytes: &[u8],
) -> Result<RuntimeManifestBundleMetadata, RuntimeManifestError> {
    if bytes.len() > MAX_RUNTIME_MANIFEST_BYTES {
        return Err(RuntimeManifestError::EnvelopeSize);
    }
    let metadata: RuntimeManifestBundleMetadata = parse(bytes)?;
    metadata.topology.validate()?;
    Ok(metadata)
}

pub(crate) fn assemble_bundle_manifest(
    metadata: RuntimeManifestBundleMetadata,
    harness_plan: ReconstructiveComponent,
    provider_configuration: CompiledProviderConfiguration,
    canonical: RuntimeCanonicalState,
    binding: ModelRouteBinding,
    tools: ToolRuntimeManifest,
    ledger: RuntimeOperationLedger,
    family_artifact: Option<FamilyArtifact>,
    named_state: NamedState,
) -> Result<RuntimeManifest, RuntimeManifestError> {
    RuntimeManifest::new(
        metadata.provenance,
        metadata.topology,
        metadata.lifecycle,
        harness_plan,
        provider_configuration,
        canonical,
        binding,
        tools,
        ledger,
        family_artifact,
        metadata.interpreter_observation,
        metadata.jobs,
        named_state,
        metadata.durability,
    )
}

pub(crate) fn encode_bundle_provider_configuration(
    value: &CompiledProviderConfiguration,
) -> Result<Vec<u8>, RuntimeManifestError> {
    let payload = serde_json::to_vec(value)
        .map_err(|_| RuntimeManifestError::InvalidProviderConfiguration)?;
    if payload.is_empty() || payload.len().saturating_add(12) > MAX_RUNTIME_COMPONENT_BYTES {
        return Err(RuntimeManifestError::ComponentSize);
    }
    let mut bytes = Vec::with_capacity(payload.len().saturating_add(12));
    bytes.extend_from_slice(&PROVIDER_CONFIGURATION_MAGIC);
    bytes.extend_from_slice(&RUNTIME_PROVIDER_CONFIGURATION_CODEC_REVISION.to_be_bytes());
    bytes.extend_from_slice(&payload);
    Ok(bytes)
}

pub(crate) fn decode_bundle_provider_configuration(
    bytes: &[u8],
) -> Result<CompiledProviderConfiguration, RuntimeManifestError> {
    if bytes.len() <= 12 || bytes.len() > MAX_RUNTIME_COMPONENT_BYTES {
        return Err(RuntimeManifestError::ComponentSize);
    }
    if bytes[..8] != PROVIDER_CONFIGURATION_MAGIC {
        return Err(RuntimeManifestError::InvalidMagic);
    }
    let revision = u32::from_be_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| RuntimeManifestError::Malformed)?,
    );
    if revision != RUNTIME_PROVIDER_CONFIGURATION_CODEC_REVISION {
        return Err(RuntimeManifestError::UnsupportedVersion { found: revision });
    }
    serde_json::from_slice(&bytes[12..])
        .map_err(|_| RuntimeManifestError::InvalidProviderConfiguration)
}

pub(crate) fn encode_bundle_stable_prefix(
    value: &StableRequestPrefix,
) -> Result<Vec<u8>, RuntimeManifestError> {
    if value.canonical_bytes().len() > MAX_RUNTIME_COMPONENT_BYTES {
        return Err(RuntimeManifestError::ComponentSize);
    }
    json(value)
}

pub(crate) fn decode_bundle_stable_prefix(
    bytes: &[u8],
) -> Result<StableRequestPrefix, RuntimeManifestError> {
    if bytes.len() > MAX_RUNTIME_COMPONENT_BYTES + 512 {
        return Err(RuntimeManifestError::ComponentSize);
    }
    serde_json::from_slice(bytes).map_err(|_| RuntimeManifestError::InvalidModelComponent)
}

pub(crate) fn encode_bundle_history_segment(
    segment: &HistorySegment,
) -> Result<Vec<u8>, RuntimeManifestError> {
    if segment.canonical_bytes().len() > MAX_CHECKPOINT_HISTORY_SEGMENT_BYTES {
        return Err(RuntimeManifestError::ComponentSize);
    }
    Ok(segment.canonical_bytes().to_vec())
}

pub(crate) fn decode_bundle_history_segment(
    bytes: &[u8],
) -> Result<HistorySegment, RuntimeManifestError> {
    if bytes.len() > MAX_CHECKPOINT_HISTORY_SEGMENT_BYTES {
        return Err(RuntimeManifestError::ComponentSize);
    }
    HistorySegment::from_canonical(bytes).map_err(|error| match error {
        plakous_model::HistoryError::IntegrityMismatch { .. } => {
            RuntimeManifestError::IntegrityMismatch
        }
        _ => RuntimeManifestError::InvalidModelComponent,
    })
}

pub(crate) fn encode_bundle_component(
    component: &ReconstructiveComponent,
) -> Result<Vec<u8>, RuntimeManifestError> {
    if component.bytes.is_empty() || component.bytes.len() > component.kind.max_bytes() {
        return Err(RuntimeManifestError::ComponentSize);
    }
    json(&(
        component.kind,
        component.codec_revision,
        binary::encode(&component.bytes),
        component.integrity,
    ))
}

pub(crate) fn decode_bundle_component(
    bytes: &[u8],
) -> Result<ReconstructiveComponent, RuntimeManifestError> {
    if bytes.len() > MAX_RUNTIME_OPERATION_COMPONENT_BYTES.div_ceil(3) * 4 + 512 {
        return Err(RuntimeManifestError::ComponentSize);
    }
    let (kind, revision, data, integrity): (RuntimeComponentKind, u32, &str, Digest) =
        serde_json::from_slice(bytes).map_err(|_| RuntimeManifestError::Malformed)?;
    ReconstructiveComponent::from_recorded(kind, revision, binary::decode(data)?.into(), integrity)
}

pub(crate) fn encode_bundle_family_artifact(
    artifact: &FamilyArtifact,
) -> Result<Vec<u8>, RuntimeManifestError> {
    json(&(
        &artifact.family,
        artifact.schema_revision,
        artifact.codec_revision,
        &artifact.binding_component,
        binary::encode(&artifact.bytes),
        artifact.integrity,
    ))
}

pub(crate) fn decode_bundle_family_artifact(
    bytes: &[u8],
) -> Result<FamilyArtifact, RuntimeManifestError> {
    let (family, schema, codec, binding, data, integrity): (
        String,
        u32,
        u32,
        ReconstructiveComponent,
        String,
        Digest,
    ) = parse(bytes)?;
    FamilyArtifact::from_recorded(
        family,
        schema,
        codec,
        &binding,
        binary::decode(&data)?.into(),
        integrity,
    )
}

pub(crate) fn encode_bundle_operation_record(
    record: &DurableOperationRecord,
) -> Result<Vec<u8>, RuntimeManifestError> {
    OperationRecordWire::new(record, crate::checkpoint_bundle::component_object_digest)?.encode()
}

pub(super) fn ledger_prefix_identity(
    kind: &[u8],
    previous: Option<Digest>,
    record: &[u8],
) -> Result<Digest, RuntimeManifestError> {
    let previous_present = [u8::from(previous.is_some())];
    Digest::sha256(
        DigestDomain::Blob,
        1,
        &[
            b"plakous-agent/runtime-ledger-prefix-v1",
            kind,
            &previous_present,
            previous.as_ref().map_or(&[][..], |digest| digest.bytes()),
            record,
        ],
    )
    .map_err(|_| RuntimeManifestError::InvalidDigest)
}

pub(crate) fn decode_line_job_terminal(
    bytes: &[u8],
) -> Result<LineJobTerminal, RuntimeManifestError> {
    let terminal: LineJobTerminal = parse(bytes)?;
    terminal.validate()?;
    if json(&terminal)? != bytes {
        return Err(RuntimeManifestError::Malformed);
    }
    Ok(terminal)
}
