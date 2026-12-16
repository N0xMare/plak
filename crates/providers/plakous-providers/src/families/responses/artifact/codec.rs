//! A fixed, bounded revision header and integrity witness frame one canonical
//! serde body. The body contains no maps, floats, or embedded replay payloads.

use super::{
    AttemptId, Digest, DigestDomain, ENVELOPE_OVERHEAD, INTEGRITY_DOMAIN, MAGIC, MAX_BODY_BYTES,
    MAX_ID_BYTES, MAX_RESPONSES_ARTIFACT_BYTES, ModelAdapterProfileId, ModelFamilyId, ModelId,
    ModelOperationRoot, ProtocolId, RESPONSES_ARTIFACT_CODEC_REVISION as CODEC,
    RESPONSES_ARTIFACT_SCHEMA_REVISION as SCHEMA, ReplayKindId, ResponsesArtifact as Artifact,
    ResponsesArtifactBinding as Binding, ResponsesArtifactError as Error,
    ResponsesArtifactProduction as Production, ResponsesArtifactProductionParts,
    ResponsesArtifactReplayKind as Kind, ResponsesCacheFact, ResponsesContinuation,
    ResponsesReplayContract, ResponsesSemanticRevisions, ResponsesStorageMode, RouteId, RunId,
    Timestamp,
};
use serde::{Deserialize, Serialize};

/// The only deserializable representation. Rebuild the validated types rather
/// than deriving Deserialize on values that can authorize subsequent replay.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    schema: u32,
    dialect: ProtocolId,
    route: RouteId,
    account: Digest,
    model: ModelId,
    model_family: Option<ModelFamilyId>,
    adapter: ModelAdapterProfileId,
    semantic_model: Digest,
    revisions: [u32; 3],
    cache_affinity: Option<Digest>,
    stable_prefix: Digest,
    projection: Digest,
    item_prefix: Digest,
    tool_plan: Digest,
    request: Digest,
    model_input: Digest,
    validated_plan: Digest,
    run: RunId,
    root: ModelOperationRoot,
    attempt: AttemptId,
    physical_request: Digest,
    terminal_response: Digest,
    producing_items: u32,
    output_items: u32,
    covered_projection: Digest,
    output: (ReplayKindId, u32),
    opaque: Option<(ReplayKindId, u32)>,
    reasoning: Option<(ReplayKindId, u32)>,
    continuation: Option<String>,
    cache: Option<(String, u32, Digest)>,
    storage: ResponsesStorageMode,
    expires_at: Option<Timestamp>,
}

impl Body {
    fn canonical(&self) -> Result<Vec<u8>, Error> {
        for label in [
            self.dialect.as_str(),
            self.route.as_str(),
            self.model.as_str(),
            self.adapter.as_str(),
            self.model_family.as_ref().map_or("", ModelFamilyId::as_str),
        ] {
            if label.len() > MAX_ID_BYTES {
                return Err(Error::Malformed);
            }
        }
        serde_json::to_vec(self).map_err(|_| Error::Malformed)
    }

    fn reconstruct(self, body: &[u8], integrity: [u8; 32]) -> Result<Artifact, Error> {
        if self.schema != SCHEMA {
            return Err(Error::UnsupportedSchemaRevision { found: self.schema });
        }
        if self.canonical()? != body {
            return Err(Error::NonCanonicalReplay);
        }
        let [kernel, dialect, adapter] = self.revisions;
        let binding = Binding::from_parts(
            self.dialect,
            self.route,
            self.account,
            self.model,
            self.model_family,
            self.adapter,
            self.semantic_model,
            ResponsesSemanticRevisions::new(kernel, dialect, adapter)?,
            self.cache_affinity,
            self.stable_prefix,
            self.projection,
            self.item_prefix,
            self.tool_plan,
            self.request,
            self.model_input,
            self.validated_plan,
            self.run,
            self.root,
            self.attempt,
        )?;
        let covered = self
            .producing_items
            .checked_add(self.output_items)
            .ok_or(Error::InvalidCoordinates)?;
        let production = Production::validated(ResponsesArtifactProductionParts {
            producer_request: self.request,
            producing_projection: self.item_prefix,
            validated_plan: self.validated_plan,
            physical_request: self.physical_request,
            terminal_response: self.terminal_response,
            producing_projection_items: self.producing_items,
            output_items: self.output_items,
            covered_projection_items: covered,
            covered_projection: self.covered_projection,
        })?;
        let mut contract = ResponsesReplayContract::new(Kind::new(self.output.0, self.output.1)?);
        if let Some((kind, version)) = self.opaque {
            contract = contract.with_opaque_output(Kind::new(kind, version)?)?;
        }
        if let Some((kind, version)) = self.reasoning {
            contract = contract.with_encrypted_reasoning(Kind::new(kind, version)?)?;
        }
        let artifact = Artifact {
            binding,
            production,
            replay_contract: contract,
            continuation: self
                .continuation
                .map(|id| {
                    ResponsesContinuation::new(
                        id,
                        covered,
                        self.covered_projection,
                        self.terminal_response,
                    )
                })
                .transpose()?,
            cache: self
                .cache
                .map(|(key, count, prefix)| {
                    ResponsesCacheFact::new(key, self.stable_prefix, count, prefix)
                })
                .transpose()?,
            storage: self.storage,
            expires_at: self.expires_at,
            integrity,
            encoded_len: envelope_len(body.len())?,
            canonical_body: body.into(),
        };
        artifact.validate_structure()?;
        Ok(artifact)
    }
}

pub(super) fn encode_body(artifact: &Artifact) -> Result<Vec<u8>, Error> {
    let b = &artifact.binding;
    let p = &artifact.production;
    let contract = &artifact.replay_contract;
    let kind = |k: &Kind| (k.kind.clone(), k.version);
    Body {
        schema: SCHEMA,
        dialect: b.dialect.clone(),
        route: b.route.clone(),
        account: b.account,
        model: b.model.clone(),
        model_family: b.model_family.clone(),
        adapter: b.adapter.clone(),
        semantic_model: b.semantic_model,
        revisions: [
            b.revisions.family_kernel,
            b.revisions.dialect,
            b.revisions.adapter,
        ],
        cache_affinity: b.cache_affinity,
        stable_prefix: b.stable_prefix,
        projection: b.projection,
        item_prefix: b.item_prefix,
        tool_plan: b.tool_plan,
        request: b.request,
        model_input: b.model_input,
        validated_plan: b.validated_plan,
        run: b.run,
        root: b.root,
        attempt: b.attempt,
        physical_request: p.physical_request,
        terminal_response: p.terminal_response,
        producing_items: p.producing_projection_items,
        output_items: p.output_items,
        covered_projection: p.covered_projection,
        output: kind(&contract.output),
        opaque: contract.opaque_output.as_ref().map(kind),
        reasoning: contract.encrypted_reasoning.as_ref().map(kind),
        continuation: artifact
            .continuation
            .as_ref()
            .map(|c| c.response_id.clone()),
        cache: artifact.cache.as_ref().map(|c| {
            (
                c.key.clone(),
                c.covered_projection_items,
                c.covered_projection,
            )
        }),
        storage: artifact.storage,
        expires_at: artifact.expires_at,
    }
    .canonical()
}

/// Closed family-local codec for canonical Responses artifact bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResponsesArtifactCodec;

impl ResponsesArtifactCodec {
    /// Encodes the immutable body without rebuilding the native replay history.
    pub fn encode(artifact: &Artifact) -> Result<Vec<u8>, Error> {
        let body = &artifact.canonical_body;
        let mut bytes = Vec::with_capacity(envelope_len(body.len())?);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&CODEC.to_be_bytes());
        bytes.extend_from_slice(
            &u32::try_from(body.len())
                .map_err(|_| Error::Malformed)?
                .to_be_bytes(),
        );
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(&artifact.integrity);
        Ok(bytes)
    }

    /// Revalidates the original producer and its expiry.
    pub fn decode(
        bytes: &[u8],
        expected: &Binding,
        production: &Production,
        now: Timestamp,
    ) -> Result<Artifact, Error> {
        let artifact = Self::decode_inert(bytes)?;
        artifact.validate_for(expected, production, now)?;
        Ok(artifact)
    }

    /// Checks structural integrity only. Reuse still requires target, prefix and expiry checks.
    pub fn decode_inert(bytes: &[u8]) -> Result<Artifact, Error> {
        if bytes.len() > MAX_RESPONSES_ARTIFACT_BYTES {
            return Err(TOO_LARGE);
        }
        let rest = bytes.strip_prefix(MAGIC).ok_or(Error::InvalidMagic)?;
        let (revision, rest) = rest.split_first_chunk::<4>().ok_or(Error::Malformed)?;
        let found = u32::from_be_bytes(*revision);
        if found != CODEC {
            return Err(Error::UnsupportedCodecRevision { found });
        }
        let (len, rest) = rest.split_first_chunk::<4>().ok_or(Error::Malformed)?;
        let len = usize::try_from(u32::from_be_bytes(*len)).map_err(|_| Error::Malformed)?;
        let (body, witness) = rest.split_at_checked(len).ok_or(Error::Malformed)?;
        if witness.len() > 32 {
            return Err(Error::TrailingBytes);
        }
        let witness = witness.try_into().map_err(|_| Error::Malformed)?;
        if integrity(body)? != witness {
            return Err(Error::IntegrityMismatch);
        }
        serde_json::from_slice::<Body>(body)
            .map_err(|_| Error::Malformed)?
            .reconstruct(body, witness)
    }
}

pub(super) fn integrity(body: &[u8]) -> Result<[u8; 32], Error> {
    Digest::sha256(
        DigestDomain::Blob,
        CODEC,
        &[INTEGRITY_DOMAIN, &SCHEMA.to_be_bytes(), body],
    )
    .map(|digest| *digest.bytes())
    .map_err(|_| Error::IntegrityConstruction)
}

const TOO_LARGE: Error = Error::ArtifactTooLarge {
    maximum: MAX_RESPONSES_ARTIFACT_BYTES,
};

pub(super) fn envelope_len(len: usize) -> Result<usize, Error> {
    if len > MAX_BODY_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(ENVELOPE_OVERHEAD + len)
}
