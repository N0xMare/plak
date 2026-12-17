//! The plain, versioned Responses [`ProviderState`].
//!
//! It keeps what the next request of a session reads from the latest
//! Responses response: the target that produced it, the canonical item
//! counts and prefixes it covers, the replay kinds it admits, the storage
//! mode and the stored response id. Replay payloads stay on canonical items
//! as replay envelopes. Nothing here is a credential: the account is the
//! non-secret binding digest.
//!
//! A state of another kind or version, or one that does not decode, yields
//! no reuse, and the request is prepared with full replay.

use std::fmt;

use plakous_model::{
    Actor, DataClassification, Digest, DigestAlgorithm, DigestDomain, ModelAdapterProfileId,
    ModelFamilyId, ModelId, ModelRequest, ProtocolId, Provenance, ProviderState, ProviderStateKind,
    ReplayEnvelope, ReplayKindId, RouteId, Timestamp,
};
use serde::{Deserialize, Serialize};

use super::artifact::{canonical_replay, native_compaction};
use super::request::{storage_mode, validate_authority, validate_replay_kind};
use super::{
    MAX_RESPONSES_REPLAY_ITEMS, ResponsesArtifact, ResponsesArtifactBinding,
    ResponsesArtifactReplayBridge, ResponsesAuthorizedReplay, ResponsesReplayError,
    ResponsesReplayKind, ResponsesReplayPurpose, ResponsesRequestAuthority, ResponsesRequestError,
    ResponsesStorageMode,
};

/// The [`ProviderState`] kind this codec reads and writes.
pub const RESPONSES_STATE_KIND: &str = "responses";
/// The [`ProviderState`] version this codec reads and writes.
pub const RESPONSES_STATE_VERSION: u32 = 1;

const MAX_RESPONSE_ID_BYTES: usize = 1_024;
const MAX_REPLAY_KIND_BYTES: usize = 256;

/// The latest Responses continuation and replay facts of one session.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponsesState {
    target: Target,
    storage: ResponsesStorageMode,
    replay: ReplayKinds,
    producing_items: u32,
    producing_prefix: Digest,
    covered_items: u32,
    covered_prefix: Digest,
    /// Canonical item count and prefix a provider cache fact covers.
    cache: Option<(u32, Digest)>,
    response_id: Option<String>,
    expires_at: Option<Timestamp>,
}

/// The axes a later request must share for the state to apply.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    dialect: ProtocolId,
    route: RouteId,
    account: Digest,
    model: ModelId,
    model_family: Option<ModelFamilyId>,
    adapter: ModelAdapterProfileId,
    semantic_model: Digest,
    /// Family kernel, dialect and adapter revisions.
    revisions: [u32; 3],
    tool_plan: Digest,
    cache_affinity: Option<Digest>,
    stable_prefix: Digest,
}

impl Target {
    fn mismatch(&self, current: &ResponsesArtifactBinding) -> Option<&'static str> {
        let revisions = current.revisions();
        [
            (self.dialect != *current.dialect(), "dialect"),
            (self.route != *current.route(), "route"),
            (self.account != current.account(), "account"),
            (self.model != *current.model(), "model"),
            (
                self.model_family.as_ref() != current.model_family(),
                "model-family",
            ),
            (self.adapter != *current.adapter(), "adapter"),
            (
                self.semantic_model != current.semantic_model(),
                "semantic-model",
            ),
            (
                self.revisions
                    != [
                        revisions.family_kernel(),
                        revisions.dialect(),
                        revisions.adapter(),
                    ],
                "revisions",
            ),
            (self.tool_plan != current.tool_plan(), "tool-plan"),
        ]
        .into_iter()
        .find_map(|(mismatch, axis)| mismatch.then_some(axis))
    }

    /// A native compaction trigger keeps the source request's replay prefix.
    fn matches_replay_prefix(&self, request: &ModelRequest) -> bool {
        self.stable_prefix == request.stable_prefix().reuse_identity()
            || native_compaction::source_prefix(request) == Some(self.stable_prefix)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayKind {
    kind: ReplayKindId,
    version: u32,
}

impl ReplayKind {
    fn matches(&self, envelope: &ReplayEnvelope) -> bool {
        self.kind == *envelope.kind() && self.version == envelope.version()
    }

    fn admits(this: Option<&Self>, expected: Option<ResponsesReplayKind<'_>>) -> bool {
        match (this, expected) {
            (Some(pin), Some(expected)) => {
                pin.kind.as_str() == expected.name() && pin.version == expected.version()
            }
            (None, None) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayKinds {
    output: ReplayKind,
    opaque_output: Option<ReplayKind>,
    encrypted_reasoning: Option<ReplayKind>,
}

impl ReplayKinds {
    const fn for_purpose(&self, purpose: ResponsesReplayPurpose) -> Option<&ReplayKind> {
        match purpose {
            ResponsesReplayPurpose::OutputItem => Some(&self.output),
            ResponsesReplayPurpose::OpaqueOutputItem => self.opaque_output.as_ref(),
            ResponsesReplayPurpose::EncryptedReasoning => self.encrypted_reasoning.as_ref(),
        }
    }

    fn purpose_for_kind(&self, kind: &ReplayKindId) -> Option<ResponsesReplayPurpose> {
        [
            ResponsesReplayPurpose::OutputItem,
            ResponsesReplayPurpose::OpaqueOutputItem,
            ResponsesReplayPurpose::EncryptedReasoning,
        ]
        .into_iter()
        .find(|purpose| {
            self.for_purpose(*purpose)
                .is_some_and(|pin| pin.kind == *kind)
        })
    }

    fn valid(&self) -> bool {
        let pins = [
            Some(&self.output),
            self.opaque_output.as_ref(),
            self.encrypted_reasoning.as_ref(),
        ];
        let pins: Vec<&ReplayKind> = pins.into_iter().flatten().collect();
        pins.iter().enumerate().all(|(index, pin)| {
            pin.version != 0
                && pin.kind.as_str().len() <= MAX_REPLAY_KIND_BYTES
                && pins[index + 1..].iter().all(|other| other.kind != pin.kind)
        })
    }
}

impl ResponsesState {
    /// Captures the reuse facts of one Responses artifact.
    #[must_use]
    pub fn from_artifact(artifact: &ResponsesArtifact) -> Self {
        let binding = artifact.binding();
        let production = artifact.production();
        let contract = artifact.replay_contract();
        let pin = |kind: &super::ResponsesArtifactReplayKind| ReplayKind {
            kind: kind.kind().clone(),
            version: kind.version(),
        };
        let revisions = binding.revisions();
        Self {
            target: Target {
                dialect: binding.dialect().clone(),
                route: binding.route().clone(),
                account: binding.account(),
                model: binding.model().clone(),
                model_family: binding.model_family().cloned(),
                adapter: binding.adapter().clone(),
                semantic_model: binding.semantic_model(),
                revisions: [
                    revisions.family_kernel(),
                    revisions.dialect(),
                    revisions.adapter(),
                ],
                tool_plan: binding.tool_plan(),
                cache_affinity: binding.cache_affinity(),
                stable_prefix: binding.stable_prefix(),
            },
            storage: artifact.storage(),
            replay: ReplayKinds {
                output: pin(contract.output()),
                opaque_output: contract
                    .for_purpose(ResponsesReplayPurpose::OpaqueOutputItem)
                    .map(pin),
                encrypted_reasoning: contract
                    .for_purpose(ResponsesReplayPurpose::EncryptedReasoning)
                    .map(pin),
            },
            producing_items: production.producing_projection_items(),
            producing_prefix: binding.item_prefix(),
            covered_items: production.covered_projection_items(),
            covered_prefix: production.covered_projection(),
            cache: artifact.cache_coverage(),
            response_id: artifact
                .continuation()
                .map(|continuation| continuation.response_id().to_owned()),
            expires_at: artifact.expires_at(),
        }
    }

    /// Encodes this state as kind [`RESPONSES_STATE_KIND`], version
    /// [`RESPONSES_STATE_VERSION`]. `None` means the session keeps no state
    /// and the next request replays in full.
    #[must_use]
    pub fn encode(&self) -> Option<ProviderState> {
        let bytes = serde_json::to_vec(self).ok()?;
        let kind = ProviderStateKind::new(RESPONSES_STATE_KIND).ok()?;
        ProviderState::new(kind, RESPONSES_STATE_VERSION, bytes).ok()
    }

    /// Decodes a state this codec wrote. Another kind or version, malformed
    /// bytes or inconsistent facts decode to `None`.
    #[must_use]
    pub fn decode(state: &ProviderState) -> Option<Self> {
        let bytes = state.bytes_for(RESPONSES_STATE_KIND, RESPONSES_STATE_VERSION)?;
        let value: Self = serde_json::from_slice(bytes).ok()?;
        value.valid().then_some(value)
    }

    /// Returns the provider-stored response id, when the route stores responses.
    #[must_use]
    pub fn response_id(&self) -> Option<&str> {
        self.response_id.as_deref()
    }

    /// Returns the response-retention mode the state was produced under.
    #[must_use]
    pub const fn storage(&self) -> ResponsesStorageMode {
        self.storage
    }

    /// Returns the canonical item count the producing response covers.
    #[must_use]
    pub const fn covered_items(&self) -> u32 {
        self.covered_items
    }

    /// Builds the replay bridge for one exact admitted request.
    ///
    /// The checks and their errors are those of
    /// [`ResponsesArtifactReplayBridge::from_active_artifact`], so a request
    /// lowered through either path carries the same `previous_response_id`
    /// and replay items.
    pub fn replay_bridge(
        &self,
        request: &ModelRequest,
        authority: ResponsesRequestAuthority,
        output_item: ResponsesReplayKind<'_>,
        opaque_output: Option<ResponsesReplayKind<'_>>,
        previous_response: Option<ResponsesReplayKind<'_>>,
        now: Timestamp,
    ) -> Result<ResponsesArtifactReplayBridge, ResponsesRequestError> {
        validate_authority(request, &authority)?;
        if self.expires_at.is_some_and(|expiry| expiry <= now) {
            return Err(ResponsesReplayError::ArtifactExpired.into());
        }
        let current = authority.artifact_binding();
        if let Some(axis) = self.target.mismatch(current) {
            return Err(ResponsesReplayError::ArtifactTargetMismatch { axis }.into());
        }
        if self.storage != storage_mode(authority.storage()) {
            return Err(ResponsesReplayError::ArtifactTargetMismatch {
                axis: "storage-mode",
            }
            .into());
        }
        if !self.target.matches_replay_prefix(request) {
            return Err(ResponsesReplayError::ArtifactStablePrefixMismatch.into());
        }
        for kind in [Some(output_item), opaque_output, previous_response]
            .into_iter()
            .flatten()
        {
            validate_replay_kind(kind)?;
        }
        if !ReplayKind::admits(Some(&self.replay.output), Some(output_item))
            || !ReplayKind::admits(self.replay.opaque_output.as_ref(), opaque_output)
        {
            return Err(ResponsesReplayError::IncompatibleEnvelope.into());
        }
        if self.target.cache_affinity != current.cache_affinity() {
            return Err(ResponsesReplayError::ArtifactBindingMismatch.into());
        }
        let replay = self.authorized_replay(request)?;
        // Continuation and local replay are exclusive; with neither, only the
        // cache coverage was checked.
        let (replay, continuation) = match &self.response_id {
            Some(response_id) => (Vec::new(), Some(response_id.as_str())),
            None if self.covered_items > self.producing_items => (replay, None),
            None => (Vec::new(), None),
        };
        ResponsesArtifactReplayBridge::from_reuse(
            request,
            authority,
            self.producing_items,
            self.covered_items,
            &replay,
            continuation,
            previous_response,
        )
    }

    /// Authorizes every replay envelope the request's canonical items carry:
    /// compatible ones anywhere in the covered prefix, exactly one output per
    /// item the producing response added, and none after it.
    fn authorized_replay<'a>(
        &self,
        request: &'a ModelRequest,
    ) -> Result<Vec<ResponsesAuthorizedReplay<'a>>, ResponsesReplayError> {
        let mismatch = ResponsesReplayError::ArtifactCanonicalMismatch;
        let count = |items: u32| usize::try_from(items).map_err(|_| mismatch);
        let input = request.input();
        let prefix = |items: usize| {
            input
                .canonical_item_prefix_identity(items)
                .map(plakous_model::CanonicalItemPrefixIdentity::identity)
                .map_err(|_| mismatch)
        };
        let producing = count(self.producing_items)?;
        let covered = count(self.covered_items)?;
        if input.items().len() < covered
            || prefix(producing)? != self.producing_prefix
            || prefix(covered)? != self.covered_prefix
        {
            return Err(mismatch);
        }
        if let Some((items, cached)) = self.cache
            && prefix(count(items)?)? != cached
        {
            return Err(mismatch);
        }
        let target = &self.target;
        let mut authorized = Vec::new();
        for (position, item) in input.items().iter().enumerate() {
            let mut outputs = 0_usize;
            for envelope in item.blocks().iter().filter_map(canonical_replay) {
                let Some(purpose) = self.replay.purpose_for_kind(envelope.kind()) else {
                    continue;
                };
                let compatible = envelope.is_compatible(
                    &target.dialect,
                    target.model_family.as_ref(),
                    &target.model,
                    Some(target.account),
                );
                // An incompatible envelope before the producing response
                // belongs to an earlier target; lowering applies its fallback.
                if position < producing && !compatible {
                    continue;
                }
                let classification = envelope.classification();
                if position >= covered
                    || !self
                        .replay
                        .for_purpose(purpose)
                        .is_some_and(|pin| pin.matches(envelope))
                    || !compatible
                    || classification == DataClassification::Secret
                    || (purpose == ResponsesReplayPurpose::EncryptedReasoning
                        && classification == DataClassification::Public)
                {
                    return Err(mismatch);
                }
                if purpose.is_output() {
                    outputs += 1;
                }
                authorized.push(ResponsesAuthorizedReplay::new(purpose, position, envelope));
            }
            let model_output =
                item.actor() == Actor::Assistant && item.provenance() == Provenance::ModelOutput;
            if outputs > 1
                || (outputs == 1 && !model_output)
                || ((producing..covered).contains(&position) && outputs != 1)
            {
                return Err(mismatch);
            }
        }
        Ok(authorized)
    }

    fn valid(&self) -> bool {
        let target = &self.target;
        let required = [
            (target.account, DigestDomain::ModelBinding),
            (target.semantic_model, DigestDomain::ModelBinding),
            (target.tool_plan, DigestDomain::ResolvedHarnessPlan),
            (target.stable_prefix, DigestDomain::StableRequestPrefix),
            (self.producing_prefix, DigestDomain::CanonicalItemPrefix),
            (self.covered_prefix, DigestDomain::CanonicalItemPrefix),
        ];
        let optional = [
            target
                .cache_affinity
                .map(|digest| (digest, DigestDomain::CacheAffinity)),
            self.cache
                .map(|(_, digest)| (digest, DigestDomain::CanonicalItemPrefix)),
        ];
        let Some(output) = self.covered_items.checked_sub(self.producing_items) else {
            return false;
        };
        let response_id_valid = self.response_id.as_deref().is_none_or(|id| {
            !id.is_empty() && id.len() <= MAX_RESPONSE_ID_BYTES && !id.chars().any(char::is_control)
        });
        let storage_valid = match (self.storage, &self.response_id) {
            (ResponsesStorageMode::Stateless, response_id) => response_id.is_none(),
            (ResponsesStorageMode::ProviderStored, None) => output == 0,
            (ResponsesStorageMode::ProviderStored, Some(_)) => self.covered_items != 0,
        };
        let cache_valid = self.cache.is_none_or(|cache| {
            cache == (self.producing_items, self.producing_prefix)
                || cache == (self.covered_items, self.covered_prefix)
        });
        required
            .into_iter()
            .chain(optional.into_iter().flatten())
            .all(|(digest, domain)| {
                digest.algorithm() == DigestAlgorithm::Sha256
                    && digest.domain() == domain
                    && digest.version() != 0
            })
            && target.revisions.iter().all(|revision| *revision != 0)
            && self.replay.valid()
            && usize::try_from(output).is_ok_and(|output| output <= MAX_RESPONSES_REPLAY_ITEMS)
            && (output != 0 || self.response_id.is_some() || self.cache.is_some())
            && response_id_valid
            && storage_valid
            && cache_valid
    }
}

impl fmt::Debug for ResponsesState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponsesState")
            .field("target", &self.target)
            .field("storage", &self.storage)
            .field("replay", &self.replay)
            .field("producing_items", &self.producing_items)
            .field("covered_items", &self.covered_items)
            .field("cache", &self.cache.is_some())
            .field(
                "response_id",
                &self.response_id.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may use focused expect/unwrap assertions"
)]
mod tests;
