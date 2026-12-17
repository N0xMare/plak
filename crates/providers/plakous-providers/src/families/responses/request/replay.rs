//! Replay context, prefix bindings and exact output-item replay for request lowering.

use super::{
    ActiveFamilyArtifact, BTreeSet, ContentBlock, ConversationItem, Digest, DigestDomain,
    MAX_REPLAY_KIND_BYTES, MAX_RESPONSE_ID_BYTES, ModelFamilyId, ModelRequest,
    RESPONSES_ARTIFACT_CODEC_REVISION, RESPONSES_ARTIFACT_SCHEMA_REVISION, ReplayEnvelope,
    ReplayKindId, ResolvedModelDescriptor, ResponsesArtifact, ResponsesArtifactBinding,
    ResponsesArtifactCodec, ResponsesReplayError, ResponsesReplayMode, ResponsesReplayPolicy,
    ResponsesReplayPurpose, ResponsesRequestConfig, ResponsesRequestError, ResponsesRequestPolicy,
    ResponsesSemanticRevisions, ResponsesStorageMode, ResponsesStoragePolicy, Timestamp,
    ValidatedRequestPlan, Value, fmt, parse_output_item, validate_output_semantic_pair,
};
use crate::families::responses::{
    ResponsesAuthorizedReplay, ResponsesCanonicalToolKind, ResponsesContinuation,
    ResponsesOutputItem, parse_unique_json_value,
};

/// One versioned replay-envelope kind admitted by the selected dialect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesReplayKind<'a> {
    name: &'a str,
    version: u32,
}

impl<'a> ResponsesReplayKind<'a> {
    /// Creates a borrowed replay-kind pin. Validation occurs at lowering.
    #[must_use]
    pub const fn new(name: &'a str, version: u32) -> Self {
        Self { name, version }
    }

    /// Returns the exact replay kind.
    #[must_use]
    pub const fn name(self) -> &'a str {
        self.name
    }

    /// Returns the exact replay payload revision.
    #[must_use]
    pub const fn version(self) -> u32 {
        self.version
    }
}

/// Exact current-operation authority used to derive replay bindings.
///
/// Construction proves that the admitted target binding names this request's
/// stable prefix and complete history projection. The identity additionally
/// binds route, account, model/profile, tool plan, semantic revisions, and
/// storage policy. It contains no credential material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponsesRequestAuthority {
    binding: ResponsesArtifactBinding,
    storage: ResponsesStoragePolicy,
    request: Digest,
    plan: Digest,
    identity: Digest,
}

impl ResponsesRequestAuthority {
    /// Constructs authority including the runtime-owned branch cache affinity.
    ///
    /// # Errors
    ///
    /// Rejects incomplete admitted facts, a foreign cache-affinity digest, or
    /// an authority whose exact identity cannot be constructed.
    pub fn from_admitted_operation(
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        request: &ModelRequest,
        account: Digest,
        revisions: ResponsesSemanticRevisions,
        cache_affinity: Option<Digest>,
        storage: ResponsesStoragePolicy,
    ) -> Result<Self, ResponsesReplayError> {
        let binding = ResponsesArtifactBinding::from_admitted_operation(
            descriptor,
            plan,
            request,
            account,
            revisions,
            cache_affinity,
        )
        .map_err(|error| match error {
            crate::families::responses::ResponsesArtifactError::MissingHarnessPlanIdentity => {
                ResponsesReplayError::IncompleteAuthority
            }
            crate::families::responses::ResponsesArtifactError::AdmissionMismatch => {
                ResponsesReplayError::AuthorityMismatch
            }
            _ => ResponsesReplayError::AuthorityConstruction,
        })?;
        let request_identity = request.identity();
        let plan_identity = plan.digest();
        let identity =
            operation_authority_digest(&binding, storage, request_identity, plan_identity)?;
        Ok(Self {
            binding,
            storage,
            request: request_identity,
            plan: plan_identity,
            identity,
        })
    }

    /// Returns the exact producing binding for an artifact created by this operation.
    #[must_use]
    pub const fn artifact_binding(&self) -> &ResponsesArtifactBinding {
        &self.binding
    }

    /// Returns the runtime-owned branch cache-affinity identity, when present.
    #[must_use]
    pub const fn cache_affinity(&self) -> Option<Digest> {
        self.binding.cache_affinity()
    }

    pub(in crate::families::responses) const fn storage(&self) -> ResponsesStoragePolicy {
        self.storage
    }

    /// Returns the derived current-operation authority identity.
    #[must_use]
    pub const fn identity(&self) -> Digest {
        self.identity
    }
}

/// One recomputable canonical-prefix integrity binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesPrefixBinding {
    prefix_items: usize,
    prefix: Digest,
    binding: Digest,
}

impl ResponsesPrefixBinding {
    /// Derives one binding from the immutable request and current authority.
    ///
    /// # Errors
    ///
    /// Returns a bounded request error when authority is stale, the prefix is
    /// outside the request projection, or canonical serialization fails.
    pub fn for_request(
        request: &ModelRequest,
        prefix_items: usize,
        authority: &ResponsesRequestAuthority,
    ) -> Result<Self, ResponsesRequestError> {
        validate_authority(request, authority)?;
        let prefix = request
            .input()
            .canonical_item_prefix_identity(prefix_items)
            .map_err(|_| ResponsesReplayError::MissingPrefixBinding)?
            .identity();
        let binding = prefix_binding_digest(authority.identity, prefix)?;
        Ok(Self {
            prefix_items,
            prefix,
            binding,
        })
    }
}

/// Exact coordinates for one raw official output-item replay envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesOutputReplayCoordinate {
    envelope: Digest,
    canonical_position: usize,
    pub(super) call_kind: Option<ResponsesCanonicalToolKind>,
}

/// Owned, bounded bridge from one validated family artifact to a next request.
///
/// Payloads stay in the canonical history. Only the active artifact can
/// authorize their coordinates for this exact request.
pub struct ResponsesArtifactReplayBridge {
    authority: ResponsesRequestAuthority,
    output_coordinates: Vec<ResponsesOutputReplayCoordinate>,
    continuation: Option<ResponsesProviderContinuation>,
}

struct ResponsesProviderContinuation {
    response_id: String,
    prefix_items: usize,
}

/// Borrowed replay-validation data for one request lowering.
pub type ResponsesReplayContext<'a> = &'a ResponsesArtifactReplayBridge;

impl fmt::Debug for ResponsesArtifactReplayBridge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesArtifactReplayBridge")
            .field("authority", &self.authority.identity)
            .field("output_coordinates", &self.output_coordinates.len())
            .finish_non_exhaustive()
    }
}

impl ResponsesArtifactReplayBridge {
    /// Admits the sole active neutral Responses artifact for this exact request.
    ///
    /// The neutral wrapper must name the exact release-owned Responses
    /// artifact schema and codec plus the decoded producer binding. Its bytes
    /// remain inert until family-local target, storage, expiry, and
    /// canonical-prefix validation succeeds.
    ///
    /// # Errors
    ///
    /// Returns a bounded request error for an incompatible neutral wrapper,
    /// invalid artifact bytes, target/storage drift, expiry, canonical-prefix
    /// mismatch, or replay-kind drift. Only this validated active artifact can
    /// authorize continuation.
    pub fn from_active_artifact(
        active: &ActiveFamilyArtifact,
        request: &ModelRequest,
        authority: ResponsesRequestAuthority,
        output_item: ResponsesReplayKind<'_>,
        opaque_output: Option<ResponsesReplayKind<'_>>,
        previous_response: Option<ResponsesReplayKind<'_>>,
        now: Timestamp,
    ) -> Result<Self, ResponsesRequestError> {
        validate_authority(request, &authority)?;
        if active.family() != "responses"
            || active.schema_revision() != RESPONSES_ARTIFACT_SCHEMA_REVISION
            || active.codec_revision() != RESPONSES_ARTIFACT_CODEC_REVISION
        {
            return Err(ResponsesReplayError::InvalidArtifact.into());
        }
        let artifact = ResponsesArtifactCodec::decode_inert(active.bytes())
            .map_err(|_| ResponsesReplayError::InvalidArtifact)?;
        if active.binding() != artifact.binding().identity() {
            return Err(ResponsesReplayError::AuthorityMismatch.into());
        }
        Self::from_latest_artifact(
            &artifact,
            request,
            authority,
            output_item,
            opaque_output,
            previous_response,
            now,
        )
    }

    fn from_latest_artifact(
        artifact: &ResponsesArtifact,
        request: &ModelRequest,
        authority: ResponsesRequestAuthority,
        output_item: ResponsesReplayKind<'_>,
        opaque_output: Option<ResponsesReplayKind<'_>>,
        previous_response: Option<ResponsesReplayKind<'_>>,
        now: Timestamp,
    ) -> Result<Self, ResponsesRequestError> {
        if artifact.is_expired(now) {
            return Err(ResponsesReplayError::ArtifactExpired.into());
        }
        if let Some(axis) = artifact
            .binding()
            .target_mismatch(authority.artifact_binding())
        {
            return Err(ResponsesReplayError::ArtifactTargetMismatch { axis }.into());
        }
        if artifact.storage() != storage_mode(authority.storage) {
            return Err(ResponsesReplayError::ArtifactTargetMismatch {
                axis: "storage-mode",
            }
            .into());
        }
        if !artifact.binding().matches_replay_prefix(request) {
            return Err(ResponsesReplayError::ArtifactStablePrefixMismatch.into());
        }
        validate_replay_kind(output_item)?;
        if let Some(kind) = opaque_output {
            validate_replay_kind(kind)?;
        }
        if let Some(kind) = previous_response {
            validate_replay_kind(kind)?;
        }
        validate_artifact_replay_kind(
            artifact,
            ResponsesReplayPurpose::OutputItem,
            Some(output_item),
        )?;
        validate_artifact_replay_kind(
            artifact,
            ResponsesReplayPurpose::OpaqueOutputItem,
            opaque_output,
        )?;
        let reuse = artifact
            .validate_for_reuse(authority.artifact_binding(), request, now)
            .map_err(|error| match error {
                crate::families::responses::ResponsesArtifactError::BindingMismatch => {
                    ResponsesReplayError::ArtifactBindingMismatch
                }
                crate::families::responses::ResponsesArtifactError::CanonicalCoordinateMismatch
                | crate::families::responses::ResponsesArtifactError::UnauthorizedReplayTail {
                    ..
                } => ResponsesReplayError::ArtifactCanonicalMismatch,
                _ => ResponsesReplayError::InvalidArtifact,
            })?;
        Self::from_reuse(
            request,
            authority,
            artifact.production().producing_projection_items(),
            artifact.production().covered_projection_items(),
            reuse.replay(),
            reuse.continuation().map(ResponsesContinuation::response_id),
            previous_response,
        )
    }

    /// Builds the bridge from validated reuse facts: the canonical item
    /// counts before and after the producing response, the authorized local
    /// replay, and the stored response id when continuation was selected.
    pub(in crate::families::responses) fn from_reuse(
        request: &ModelRequest,
        authority: ResponsesRequestAuthority,
        producing_items: u32,
        covered_items: u32,
        replay: &[ResponsesAuthorizedReplay<'_>],
        continuation: Option<&str>,
        previous_response: Option<ResponsesReplayKind<'_>>,
    ) -> Result<Self, ResponsesRequestError> {
        let producing_prefix = usize::try_from(producing_items)
            .map_err(|_| ResponsesReplayError::InvalidOutputCoordinates)?;
        let covered_prefix = usize::try_from(covered_items)
            .map_err(|_| ResponsesReplayError::InvalidOutputCoordinates)?;
        let mut segment_starts = BTreeSet::new();
        let mut segment_position = 0_usize;
        for segment in request
            .input()
            .history()
            .segments()
            .iter()
            .chain(request.input().working().segments())
        {
            segment_starts.insert(segment_position);
            segment_position = segment_position
                .checked_add(segment.items().len())
                .ok_or(ResponsesReplayError::InvalidOutputCoordinates)?;
        }
        // Artifact reuse already proves exact kind, scope, position and one
        // output per item. A gap between outputs must start a new segment.
        let mut output_coordinates = Vec::with_capacity(replay.len());
        let mut canonical_items = request.input().items().iter().enumerate();
        let mut previous_end = None;
        for replay in replay.iter().filter(|item| item.purpose().is_output()) {
            let position = replay.canonical_position();
            if (previous_end.is_some_and(|end| position != end)
                && !segment_starts.contains(&position))
                || (position + 1 == producing_prefix && !segment_starts.contains(&producing_prefix))
            {
                return Err(ResponsesReplayError::InvalidOutputCoordinates.into());
            }
            previous_end = Some(position + 1);
            let (_, item) = canonical_items
                .by_ref()
                .find(|(index, _)| *index == position)
                .ok_or(ResponsesReplayError::MissingOutputCoordinate)?;
            let envelope = replay.envelope();
            let native = parse_unique_json_value(envelope.payload().get())
                .map_err(|_| ResponsesReplayError::MalformedEnvelope)?;
            let raw =
                parse_output_item(&native).map_err(|_| ResponsesReplayError::MalformedEnvelope)?;
            // Only the latest output was produced under the current catalog.
            // Earlier exec/wait calls retain their original wire kind.
            if position >= producing_prefix {
                validate_output_semantic_pair(&raw, envelope, item, request)
                    .map_err(|_| ResponsesReplayError::SemanticPairMismatch)?;
            }
            let call_kind = match raw {
                ResponsesOutputItem::FunctionCall { .. } => {
                    Some(ResponsesCanonicalToolKind::Function)
                }
                ResponsesOutputItem::CustomToolCall { .. } => {
                    Some(ResponsesCanonicalToolKind::Custom)
                }
                _ => None,
            };
            let mut calls = item.blocks().iter().filter_map(|block| match block {
                ContentBlock::ToolCall(call) => Some(call),
                _ => None,
            });
            let call = calls.next();
            if calls.next().is_some()
                || call.is_some() != call_kind.is_some()
                || call.is_some_and(|call| call.correlation().remote_call_id() != raw.identity().1)
            {
                return Err(ResponsesReplayError::SemanticPairMismatch.into());
            }
            output_coordinates.push(ResponsesOutputReplayCoordinate {
                envelope: envelope.digest(),
                canonical_position: position,
                call_kind,
            });
        }
        let continuation = match (continuation, previous_response) {
            (Some(response_id), Some(_)) => Some(ResponsesProviderContinuation {
                response_id: response_id.to_owned(),
                prefix_items: covered_prefix,
            }),
            (Some(_), None) => return Err(ResponsesReplayError::IncompatibleEnvelope.into()),
            (None, _) => None,
        };
        Ok(Self {
            authority,
            output_coordinates,
            continuation,
        })
    }

    /// Borrows this bridge as lowering context without copying replay payloads.
    #[must_use]
    pub const fn context(&self) -> ResponsesReplayContext<'_> {
        self
    }

    pub(super) fn coordinate(&self, position: usize) -> Option<&ResponsesOutputReplayCoordinate> {
        self.output_coordinates
            .binary_search_by_key(&position, |coordinate| coordinate.canonical_position)
            .ok()
            .map(|index| &self.output_coordinates[index])
    }
}

pub(super) fn select_replay(
    request: &ModelRequest,
    config: ResponsesRequestConfig<'_>,
) -> Result<ResponsesReplayMode, ResponsesRequestError> {
    let Some(replay) = config.replay else {
        return Ok(ResponsesReplayMode::Full);
    };
    validate_authority_for_config(request, config, &replay.authority)?;
    let Some(continuation) = &replay.continuation else {
        return Ok(ResponsesReplayMode::Full);
    };
    if continuation.response_id.is_empty() || continuation.response_id.len() > MAX_RESPONSE_ID_BYTES
    {
        return Err(ResponsesReplayError::InvalidResponseId.into());
    }
    Ok(ResponsesReplayMode::PreviousResponse {
        response_id: continuation.response_id.clone(),
        prefix_items: continuation.prefix_items,
    })
}

pub(super) fn exact_output_replay<'a>(
    item_index: usize,
    item: &'a ConversationItem,
    config: ResponsesRequestConfig<'_>,
) -> Result<Option<&'a ReplayEnvelope>, ResponsesRequestError> {
    let Some(coordinate) = config
        .replay
        .and_then(|bridge| bridge.coordinate(item_index))
    else {
        return Ok(None);
    };
    let envelope = item
        .blocks()
        .iter()
        .filter_map(crate::families::responses::artifact::canonical_replay)
        .find(|replay| replay.digest() == coordinate.envelope)
        .ok_or(ResponsesReplayError::MissingOutputCoordinate)?;
    Ok(Some(envelope))
}

pub(in crate::families::responses) fn validate_replay_kind(
    kind: ResponsesReplayKind<'_>,
) -> Result<(), ResponsesReplayError> {
    if kind.name.len() > MAX_REPLAY_KIND_BYTES || ReplayKindId::new(kind.name).is_err() {
        return Err(ResponsesReplayError::InvalidKind);
    }
    if kind.version == 0 {
        return Err(ResponsesReplayError::InvalidVersion);
    }
    Ok(())
}

fn validate_artifact_replay_kind(
    artifact: &ResponsesArtifact,
    purpose: ResponsesReplayPurpose,
    expected: Option<ResponsesReplayKind<'_>>,
) -> Result<(), ResponsesReplayError> {
    match (artifact.replay_contract().for_purpose(purpose), expected) {
        (Some(actual), Some(expected))
            if actual.kind().as_str() == expected.name && actual.version() == expected.version =>
        {
            Ok(())
        }
        (None, None) => Ok(()),
        _ => Err(ResponsesReplayError::IncompatibleEnvelope),
    }
}

pub(in crate::families::responses) fn validate_authority_for_config(
    request: &ModelRequest,
    config: ResponsesRequestConfig<'_>,
    authority: &ResponsesRequestAuthority,
) -> Result<(), ResponsesReplayError> {
    validate_authority(request, authority)?;
    if authority.binding.dialect() != config.protocol
        || authority.binding.model_family() != config.model_family
        || authority.binding.model() != config.model
        || config
            .account
            .is_some_and(|account| *account != authority.binding.account())
        || authority.storage != config.policy.storage
    {
        return Err(ResponsesReplayError::AuthorityMismatch);
    }
    Ok(())
}

pub(in crate::families::responses) fn validate_authority(
    request: &ModelRequest,
    authority: &ResponsesRequestAuthority,
) -> Result<(), ResponsesReplayError> {
    if authority.request != request.identity()
        || !authority.binding.names_request(request)
        || operation_authority_digest(
            &authority.binding,
            authority.storage,
            authority.request,
            authority.plan,
        )? != authority.identity
    {
        return Err(ResponsesReplayError::AuthorityMismatch);
    }
    Ok(())
}

pub(super) fn operation_authority_digest(
    binding: &ResponsesArtifactBinding,
    storage: ResponsesStoragePolicy,
    request: Digest,
    plan: Digest,
) -> Result<Digest, ResponsesReplayError> {
    let revisions = binding.revisions();
    let family_kernel = revisions.family_kernel().to_be_bytes();
    let dialect_revision = revisions.dialect().to_be_bytes();
    let adapter_revision = revisions.adapter().to_be_bytes();
    let cache_affinity = binding
        .cache_affinity()
        .map(|cache_affinity| cache_affinity.identity_bytes());
    let cache_affinity_present = [u8::from(cache_affinity.is_some())];
    let family = binding.model_family().map_or("", ModelFamilyId::as_str);
    let storage = match storage {
        ResponsesStoragePolicy::ProviderStored => b"provider-stored".as_slice(),
        ResponsesStoragePolicy::Stateless => b"stateless".as_slice(),
    };
    let stable_prefix = binding.stable_prefix().identity_bytes();
    let projection = binding.projection().identity_bytes();
    let item_prefix = binding.item_prefix().identity_bytes();
    let tool_plan = binding.tool_plan().identity_bytes();
    let account = binding.account().identity_bytes();
    let semantic_model = binding.semantic_model().identity_bytes();
    let request = request.identity_bytes();
    let plan = plan.identity_bytes();
    Digest::sha256(
        DigestDomain::ModelBinding,
        6,
        &[
            b"plak-responses-current-operation-authority-v4",
            binding.dialect().as_str().as_bytes(),
            binding.route().as_str().as_bytes(),
            account.as_slice(),
            binding.model().as_str().as_bytes(),
            family.as_bytes(),
            binding.adapter().as_str().as_bytes(),
            semantic_model.as_slice(),
            &family_kernel,
            &dialect_revision,
            &adapter_revision,
            &cache_affinity_present,
            cache_affinity.as_deref().unwrap_or_default(),
            stable_prefix.as_slice(),
            projection.as_slice(),
            item_prefix.as_slice(),
            tool_plan.as_slice(),
            storage,
            request.as_slice(),
            plan.as_slice(),
        ],
    )
    .map_err(|_| ResponsesReplayError::AuthorityConstruction)
}

pub(super) fn prefix_binding_digest(
    authority: Digest,
    prefix: Digest,
) -> Result<Digest, ResponsesRequestError> {
    let authority = authority.identity_bytes();
    let prefix = prefix.identity_bytes();
    Digest::sha256(
        DigestDomain::ModelBinding,
        7,
        &[
            b"plak-responses-authorized-item-prefix-v3",
            authority.as_slice(),
            prefix.as_slice(),
        ],
    )
    .map_err(|_| ResponsesReplayError::AuthorityConstruction.into())
}

pub(in crate::families::responses) fn storage_mode(
    policy: ResponsesStoragePolicy,
) -> ResponsesStorageMode {
    match policy {
        ResponsesStoragePolicy::ProviderStored => ResponsesStorageMode::ProviderStored,
        ResponsesStoragePolicy::Stateless => ResponsesStorageMode::Stateless,
    }
}

/// Grok Build: `status` is output-only and rejected on input; function_call
/// `id`/`status` are likewise omitted. Reasoning `content` parts need the
/// `reasoning_text` discriminator when present.
pub(super) fn omit_output_only_input_fields(policy: ResponsesRequestPolicy, item: &mut Value) {
    if !policy.omits_output_only_input_fields() {
        return;
    }
    let Some(kind) = item.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let Some(object) = item.as_object_mut() else {
        return;
    };
    match kind.as_str() {
        "reasoning" => {
            object.remove("status");
            if let Some(content) = object.get_mut("content").and_then(Value::as_array_mut) {
                for part in content {
                    if let Some(part) = part.as_object_mut() {
                        part.entry("type")
                            .or_insert_with(|| Value::String("reasoning_text".to_owned()));
                    }
                }
            }
        }
        "function_call" | "function_call_output" => {
            object.remove("id");
            object.remove("status");
        }
        _ => {}
    }
}

pub(super) fn replay_output_for_policy(
    config: ResponsesRequestConfig<'_>,
    replay: &ReplayEnvelope,
) -> Result<Option<Value>, ResponsesRequestError> {
    let replayed: Value = serde_json::from_str(replay.payload().get())
        .map_err(|_| ResponsesReplayError::MalformedEnvelope)?;
    if replayed.get("type").and_then(Value::as_str) == Some("reasoning") {
        // Codex's reference-client reasoning item has no `status` field,
        // while SuperGrok's exact proxy item does. A present status must be
        // terminal; absence is valid only because the dialect-specific
        // projection decides whether status is required before promotion.
        let terminal = replayed
            .get("status")
            .and_then(Value::as_str)
            .is_none_or(|status| status == "completed");
        let replayable = terminal
            && replayed
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty());
        return match config.policy.replay {
            ResponsesReplayPolicy::Strict if !replayable => {
                Err(ResponsesReplayError::StrictEncryptedReasoning.into())
            }
            ResponsesReplayPolicy::DropUnreplayableReasoning => Ok(replayable.then_some(replayed)),
            ResponsesReplayPolicy::Strict => Ok(Some(replayed)),
        };
    }
    Ok(Some(replayed))
}
