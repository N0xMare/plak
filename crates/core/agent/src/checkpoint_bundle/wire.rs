//! Canonical checkpoint node bytes.

use super::{
    CheckpointBundleError, CheckpointId, Digest, DigestDomain, MAX_RUNTIME_CHECKPOINT_BYTES,
    MAX_RUNTIME_RECORDS, RuntimeObjectAddress, RuntimeObjectKind, WorkingProjectionLimits,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Deserialize, Serialize)]
pub(super) struct CompactDigest(
    #[serde(with = "crate::manifest::binary::digest")] pub(super) Digest,
);

impl From<RuntimeObjectAddress> for (RuntimeObjectKind, CompactDigest) {
    fn from(address: RuntimeObjectAddress) -> Self {
        (address.kind, CompactDigest(address.digest))
    }
}

impl TryFrom<(RuntimeObjectKind, CompactDigest)> for RuntimeObjectAddress {
    type Error = CheckpointBundleError;

    fn try_from(
        (kind, CompactDigest(digest)): (RuntimeObjectKind, CompactDigest),
    ) -> Result<Self, Self::Error> {
        Self::from_store_parts(kind, digest.version(), digest)
    }
}

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>, CheckpointBundleError> {
    serde_json::to_vec(value).map_err(|_| CheckpointBundleError::Malformed)
}

fn decode<T: DeserializeOwned + Serialize>(
    bytes: &[u8],
    epoch: u32,
) -> Result<T, CheckpointBundleError> {
    if !super::reads_checkpoint_epoch(epoch) {
        return Err(CheckpointBundleError::UnsupportedEpoch(epoch));
    }
    if bytes.len() > MAX_RUNTIME_CHECKPOINT_BYTES {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    let value = serde_json::from_slice(bytes).map_err(|_| CheckpointBundleError::Malformed)?;
    if encode(&value)? != bytes {
        return Err(CheckpointBundleError::NonCanonical);
    }
    Ok(value)
}

pub(super) fn parse_checkpoint_root(
    bytes: &[u8],
    epoch: u32,
) -> Result<(CheckpointId, Digest, RuntimeObjectAddress), CheckpointBundleError> {
    let (id, CompactDigest(integrity), manifest) = decode(bytes, epoch)?;
    Ok((id, integrity, manifest))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestRootSpec {
    pub(super) metadata: RuntimeObjectAddress,
    pub(super) harness: RuntimeObjectAddress,
    pub(super) provider_configuration: RuntimeObjectAddress,
    pub(super) canonical: RuntimeObjectAddress,
    pub(super) binding: RuntimeObjectAddress,
    pub(super) tools: RuntimeObjectAddress,
    pub(super) ledger: RuntimeObjectAddress,
    pub(super) family: Option<RuntimeObjectAddress>,
    pub(super) named_state: std::collections::BTreeMap<String, RuntimeObjectAddress>,
}

pub(super) fn parse_manifest_root(
    bytes: &[u8],
    epoch: u32,
) -> Result<ManifestRootSpec, CheckpointBundleError> {
    let value: ManifestRootSpec = decode(bytes, epoch)?;
    if value.named_state.len() > crate::manifest::named_state::MAX_STATE_KEYS {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    for key in value.named_state.keys() {
        crate::manifest::named_state::validate_state_key(key)
            .map_err(crate::manifest::RuntimeManifestError::from)?;
    }
    Ok(value)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SequenceNodeSpec {
    pub(super) count: usize,
    pub(super) previous: Option<RuntimeObjectAddress>,
    pub(super) value: RuntimeObjectAddress,
}

pub(super) fn parse_sequence_node(
    bytes: &[u8],
    epoch: u32,
) -> Result<SequenceNodeSpec, CheckpointBundleError> {
    let value: SequenceNodeSpec = decode(bytes, epoch)?;
    if value.count > MAX_RUNTIME_RECORDS {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    if value.count == 0 || (value.count == 1) != value.previous.is_none() {
        return Err(CheckpointBundleError::InvalidTopology);
    }
    Ok(value)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OperationNodeSpec {
    pub(super) key: u64,
    pub(super) count: usize,
    pub(super) height: u8,
    pub(super) left: Option<RuntimeObjectAddress>,
    pub(super) record: RuntimeObjectAddress,
    pub(super) right: Option<RuntimeObjectAddress>,
}

pub(super) fn parse_operation_node(
    bytes: &[u8],
    epoch: u32,
) -> Result<OperationNodeSpec, CheckpointBundleError> {
    let value: OperationNodeSpec = decode(bytes, epoch)?;
    if value.count > MAX_RUNTIME_RECORDS {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    if value.key == 0 || value.count == 0 || value.height == 0 {
        return Err(CheckpointBundleError::InvalidTopology);
    }
    Ok(value)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkingSpec {
    pub(super) limits: WorkingProjectionLimits,
    pub(super) segments: Vec<RuntimeObjectAddress>,
}

pub(super) fn parse_working(
    bytes: &[u8],
    epoch: u32,
) -> Result<WorkingSpec, CheckpointBundleError> {
    let value: WorkingSpec = decode(bytes, epoch)?;
    let limits = value.limits;
    WorkingProjectionLimits::new(
        limits.max_segments(),
        limits.max_items(),
        limits.max_retained_bytes(),
    )
    .map_err(|_| CheckpointBundleError::InvalidTopology)?;
    if value.segments.len() > MAX_RUNTIME_RECORDS {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    Ok(value)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CanonicalSpec {
    pub(super) prefix: RuntimeObjectAddress,
    pub(super) history_count: usize,
    pub(super) history_identity: Digest,
    pub(super) history_head: Option<RuntimeObjectAddress>,
    pub(super) working: RuntimeObjectAddress,
    pub(super) context: RuntimeObjectAddress,
}

pub(super) fn parse_canonical(
    bytes: &[u8],
    epoch: u32,
) -> Result<CanonicalSpec, CheckpointBundleError> {
    let value: CanonicalSpec = decode(bytes, epoch)?;
    if value.history_count > MAX_RUNTIME_RECORDS {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    if (value.history_count == 0) != value.history_head.is_none()
        || value.history_identity.domain() != DigestDomain::CanonicalHistory
    {
        return Err(CheckpointBundleError::InvalidTopology);
    }
    Ok(value)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LedgerSpec {
    pub(super) command_count: usize,
    pub(super) command_head: Option<RuntimeObjectAddress>,
    pub(super) operation_count: usize,
    pub(super) operation_head: Option<RuntimeObjectAddress>,
    pub(super) retired_local_tool_attempts: Option<(plakous_model::TurnId, u64)>,
}

pub(super) fn parse_ledger(bytes: &[u8], epoch: u32) -> Result<LedgerSpec, CheckpointBundleError> {
    let value: LedgerSpec = decode(bytes, epoch)?;
    if value.command_count > MAX_RUNTIME_RECORDS || value.operation_count > MAX_RUNTIME_RECORDS {
        return Err(CheckpointBundleError::BoundExceeded);
    }
    if (value.command_count == 0) != value.command_head.is_none()
        || (value.operation_count == 0) != value.operation_head.is_none()
    {
        return Err(CheckpointBundleError::InvalidTopology);
    }
    Ok(value)
}
