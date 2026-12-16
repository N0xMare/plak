//! Canonical JSON for authenticated records and byte envelopes.

use super::{
    BTreeMap, CheckpointId, Digest, DigestDomain, DurableOperationKind, DurableOperationRecord,
    DurableOperationState, DurableOperationTransition, LIFECYCLE_MAGIC,
    MAX_DURABLE_OPERATION_TRANSITIONS, MAX_RUNTIME_LIFECYCLE_BYTES, PendingEffectDecisionState,
    RUNTIME_LIFECYCLE_CODEC_REVISION, ReconstructiveComponent, RuntimeComponentKind,
    RuntimeLifecycle, RuntimeManifestError, root_integrity, validate_digest,
    validate_lifecycle_shape,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

// Fixed field order and ordered maps keep identities deterministic without
// converting integer counters through the floating-point JCS number model.
pub(crate) fn json(value: &impl Serialize) -> Result<Vec<u8>, RuntimeManifestError> {
    serde_json::to_vec(value).map_err(|_| RuntimeManifestError::Malformed)
}

pub(crate) fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RuntimeManifestError> {
    serde_json::from_slice(bytes).map_err(|_| RuntimeManifestError::Malformed)
}

pub(crate) struct RuntimeLifecycleCodec;

impl RuntimeLifecycleCodec {
    pub(crate) fn encode(lifecycle: &RuntimeLifecycle) -> Result<Vec<u8>, RuntimeManifestError> {
        validate_lifecycle_shape(lifecycle)?;
        let body = json(lifecycle)?;
        encode_envelope(
            LIFECYCLE_MAGIC,
            RUNTIME_LIFECYCLE_CODEC_REVISION,
            &body,
            root_integrity(b"runtime-lifecycle", &body)?,
            MAX_RUNTIME_LIFECYCLE_BYTES,
        )
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<RuntimeLifecycle, RuntimeManifestError> {
        let body = decode_envelope(
            bytes,
            LIFECYCLE_MAGIC,
            RUNTIME_LIFECYCLE_CODEC_REVISION,
            MAX_RUNTIME_LIFECYCLE_BYTES,
            b"runtime-lifecycle",
        )?;
        let lifecycle = parse(body)?;
        validate_lifecycle_shape(&lifecycle)?;
        if json(&lifecycle)? != body {
            return Err(RuntimeManifestError::Malformed);
        }
        Ok(lifecycle)
    }
}

/// Persisted form of one operation record. Every component is named by the
/// content digest of its own reconstructive-component object, never inlined,
/// so a new record version re-encodes references rather than evidence bytes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperationRecordWire {
    operation_id: u64,
    kind: DurableOperationKind,
    #[serde(with = "super::binary::digest")]
    request: Digest,
    transitions: Vec<(CheckpointId, OperationStateWire)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum OperationStateWire {
    Prepared,
    Dispatched,
    DecisionRequired {
        #[serde(with = "super::binary::digest")]
        request: Digest,
        dispatch_capability_minted: bool,
    },
    Evidence {
        state: EvidenceState,
        #[serde(with = "super::binary::digest")]
        component: Digest,
    },
}

/// Operation states carrying exactly one component, by semantic kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum EvidenceState {
    Completed,
    ProvenNotDispatched,
    OutcomeUnknown,
    Finalized,
    LocatorBound,
    Claimed,
    ContinuationRequired,
    RelayDispatch,
    RelayRetryUnsent,
    RelayRetryRefused,
    RelayRetryReplay,
}

impl EvidenceState {
    fn of(state: &DurableOperationState) -> Option<(Self, &ReconstructiveComponent)> {
        Some(match state {
            DurableOperationState::Completed(component) => (Self::Completed, component),
            DurableOperationState::ProvenNotDispatched(component) => {
                (Self::ProvenNotDispatched, component)
            }
            DurableOperationState::OutcomeUnknown(component) => (Self::OutcomeUnknown, component),
            DurableOperationState::Finalized(component) => (Self::Finalized, component),
            DurableOperationState::LocatorBound(component) => (Self::LocatorBound, component),
            DurableOperationState::Claimed(component) => (Self::Claimed, component),
            DurableOperationState::ContinuationRequired(component) => {
                (Self::ContinuationRequired, component)
            }
            DurableOperationState::Prepared
            | DurableOperationState::Dispatched
            | DurableOperationState::DecisionRequired(_) => return None,
        })
    }

    fn transition(
        self,
        checkpoint_id: CheckpointId,
        component: ReconstructiveComponent,
    ) -> DurableOperationTransition {
        let state = match self {
            Self::Completed => DurableOperationState::Completed(component),
            Self::ProvenNotDispatched => DurableOperationState::ProvenNotDispatched(component),
            Self::OutcomeUnknown => DurableOperationState::OutcomeUnknown(component),
            Self::Finalized => DurableOperationState::Finalized(component),
            Self::LocatorBound => DurableOperationState::LocatorBound(component),
            Self::Claimed => DurableOperationState::Claimed(component),
            Self::ContinuationRequired => DurableOperationState::ContinuationRequired(component),
            Self::RelayDispatch => {
                return DurableOperationTransition::relay_dispatch(checkpoint_id, component);
            }
            Self::RelayRetryUnsent | Self::RelayRetryRefused | Self::RelayRetryReplay => {
                use plakous_model::ModelDispatchRetry;
                let retry = match self {
                    Self::RelayRetryUnsent => ModelDispatchRetry::ProvenUnsent,
                    Self::RelayRetryRefused => ModelDispatchRetry::Refused,
                    _ => ModelDispatchRetry::PolicyReplay,
                };
                return DurableOperationTransition::relay_dispatch(checkpoint_id, component)
                    .with_relay_retry(retry);
            }
        };
        DurableOperationTransition::new(checkpoint_id, state)
    }
}

impl OperationRecordWire {
    /// Names every component of `record` through `reference`, which returns
    /// the component object's content digest, in persisted component order.
    pub(crate) fn new<E: From<RuntimeManifestError>>(
        record: &DurableOperationRecord,
        mut reference: impl FnMut(&ReconstructiveComponent) -> Result<Digest, E>,
    ) -> Result<Self, E> {
        let request = reference(&record.request)?;
        let mut transitions = Vec::with_capacity(record.transitions.len());
        for transition in &record.transitions {
            let state = match &transition.state {
                DurableOperationState::Prepared => OperationStateWire::Prepared,
                DurableOperationState::Dispatched => match transition.relay_transmission() {
                    Some(locator) => OperationStateWire::Evidence {
                        state: match transition.relay_retry() {
                            None => EvidenceState::RelayDispatch,
                            Some(plakous_model::ModelDispatchRetry::ProvenUnsent) => {
                                EvidenceState::RelayRetryUnsent
                            }
                            Some(plakous_model::ModelDispatchRetry::Refused) => {
                                EvidenceState::RelayRetryRefused
                            }
                            Some(plakous_model::ModelDispatchRetry::PolicyReplay) => {
                                EvidenceState::RelayRetryReplay
                            }
                        },
                        component: reference(locator)?,
                    },
                    None => OperationStateWire::Dispatched,
                },
                DurableOperationState::DecisionRequired(pending) => {
                    OperationStateWire::DecisionRequired {
                        request: reference(pending.request())?,
                        dispatch_capability_minted: pending.dispatch_capability_minted(),
                    }
                }
                other => {
                    let (state, component) =
                        EvidenceState::of(other).ok_or(RuntimeManifestError::InvalidLedger)?;
                    OperationStateWire::Evidence {
                        state,
                        component: reference(component)?,
                    }
                }
            };
            transitions.push((transition.checkpoint_id, state));
        }
        Ok(Self {
            operation_id: record.operation_id,
            kind: record.kind.clone(),
            request,
            transitions,
        })
    }

    pub(crate) const fn operation_id(&self) -> u64 {
        self.operation_id
    }

    pub(crate) const fn request_component_digest(&self) -> Digest {
        self.request
    }

    /// Referenced component-object digests in persisted order: the request,
    /// then each component-carrying transition.
    pub(crate) fn component_digests(&self) -> Vec<Digest> {
        let mut digests = Vec::with_capacity(self.transitions.len().saturating_add(1));
        digests.push(self.request);
        for (_, state) in &self.transitions {
            match *state {
                OperationStateWire::Prepared | OperationStateWire::Dispatched => {}
                OperationStateWire::DecisionRequired { request, .. } => digests.push(request),
                OperationStateWire::Evidence { component, .. } => digests.push(component),
            }
        }
        digests
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, RuntimeManifestError> {
        json(self)
    }

    pub(crate) fn decode(bytes: &[u8], epoch: u32) -> Result<Self, RuntimeManifestError> {
        if !crate::checkpoint_bundle::reads_checkpoint_epoch(epoch) {
            return Err(RuntimeManifestError::UnsupportedVersion { found: epoch });
        }
        let record: Self = parse(bytes)?;
        if record.transitions.is_empty()
            || record.transitions.len() > MAX_DURABLE_OPERATION_TRANSITIONS
            || record.transitions.iter().any(|(_, state)| {
                matches!(
                    state,
                    OperationStateWire::DecisionRequired {
                        dispatch_capability_minted: true,
                        ..
                    }
                )
            })
        {
            return Err(RuntimeManifestError::InvalidLedger);
        }
        for digest in record.component_digests() {
            validate_digest(digest, DigestDomain::Blob)?;
            if digest.version() != epoch {
                return Err(RuntimeManifestError::InvalidDigest);
            }
        }
        Ok(record)
    }

    /// Rebuilds the exact record, resolving each referenced digest through
    /// `component`. Every resolved component must be operation evidence.
    pub(crate) fn resolve<E: From<RuntimeManifestError>>(
        self,
        mut component: impl FnMut(Digest) -> Result<ReconstructiveComponent, E>,
    ) -> Result<DurableOperationRecord, E> {
        // A digest repeated across transitions resolves once and shares its bytes.
        let mut resolved = BTreeMap::<[u8; 32], ReconstructiveComponent>::new();
        let mut operation = |digest: Digest| {
            if let Some(known) = resolved.get(digest.bytes()) {
                return Ok(known.clone());
            }
            let fresh = component(digest)?;
            if fresh.kind() != RuntimeComponentKind::Operation {
                return Err(E::from(RuntimeManifestError::ComponentKind));
            }
            resolved.insert(*digest.bytes(), fresh.clone());
            Ok(fresh)
        };
        let request = operation(self.request)?;
        let mut transitions = Vec::with_capacity(self.transitions.len());
        for (checkpoint_id, state) in self.transitions {
            let state = match state {
                OperationStateWire::Prepared => DurableOperationState::Prepared,
                OperationStateWire::Dispatched => DurableOperationState::Dispatched,
                OperationStateWire::DecisionRequired { request, .. } => {
                    DurableOperationState::DecisionRequired(PendingEffectDecisionState::new(
                        operation(request)?,
                    )?)
                }
                OperationStateWire::Evidence { state, component } => {
                    transitions.push(state.transition(checkpoint_id, operation(component)?));
                    continue;
                }
            };
            transitions.push(DurableOperationTransition::new(checkpoint_id, state));
        }
        Ok(DurableOperationRecord::new(
            self.operation_id,
            self.kind,
            request,
            transitions,
        )?)
    }
}

pub(super) fn encode_envelope(
    magic: [u8; 8],
    version: u32,
    body: &[u8],
    integrity: Digest,
    maximum: usize,
) -> Result<Vec<u8>, RuntimeManifestError> {
    let raw: &RawValue =
        serde_json::from_slice(body).map_err(|_| RuntimeManifestError::Malformed)?;
    let bytes = json(&(magic, version, raw, integrity))?;
    if bytes.len() > maximum {
        return Err(RuntimeManifestError::EnvelopeSize);
    }
    Ok(bytes)
}

pub(super) fn decode_envelope<'a>(
    bytes: &'a [u8],
    magic: [u8; 8],
    version: u32,
    maximum: usize,
    integrity_tag: &[u8],
) -> Result<&'a [u8], RuntimeManifestError> {
    if bytes.len() > maximum {
        return Err(RuntimeManifestError::EnvelopeSize);
    }
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let (marker, found, raw, integrity): ([u8; 8], u32, &RawValue, Digest) =
        Deserialize::deserialize(&mut decoder).map_err(|_| RuntimeManifestError::Malformed)?;
    decoder
        .end()
        .map_err(|_| RuntimeManifestError::TrailingBytes)?;
    if marker != magic {
        return Err(RuntimeManifestError::InvalidMagic);
    }
    if found != version {
        return Err(RuntimeManifestError::UnsupportedVersion { found });
    }
    let body = raw.get().as_bytes();
    if root_integrity(integrity_tag, body)? != integrity {
        return Err(RuntimeManifestError::IntegrityMismatch);
    }
    if json(&(marker, found, raw, integrity))? != bytes {
        return Err(RuntimeManifestError::Malformed);
    }
    Ok(body)
}
