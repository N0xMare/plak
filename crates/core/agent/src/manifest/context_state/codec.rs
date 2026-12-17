use super::*;
use serde::Deserialize;
use serde_json::value::RawValue;

// Context identities have a fixed-width byte representation independent of
// the model's public JSON representation of a digest.
pub(super) mod digest {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use plakous_model::{Digest, DigestDomain};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

    pub(crate) fn serialize<S: Serializer>(
        value: &Digest,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        (
            value.domain(),
            value.version(),
            STANDARD.encode(value.bytes()),
        )
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Digest, D::Error> {
        let (domain, version, data) = <(DigestDomain, u32, &str)>::deserialize(decoder)?;
        let bytes = STANDARD
            .decode(data)
            .map_err(D::Error::custom)?
            .try_into()
            .map_err(|_| D::Error::custom("invalid SHA-256 length"))?;
        Digest::from_sha256_bytes(domain, version, bytes).map_err(D::Error::custom)
    }
}

fn identity(
    tag: &[u8],
    revision: u32,
    fields: &impl serde::Serialize,
) -> Result<Digest, StateError> {
    Digest::sha256(
        DigestDomain::ContextBudget,
        revision,
        &[tag, &json(fields)?],
    )
    .map_err(|_| StateError::InvalidDigest)
}

pub(super) fn runtime_context_transition_identity(
    t: &RuntimeContextTransition,
) -> Result<Digest, StateError> {
    identity(
        b"plakous-agent/runtime-context-transition-v3",
        3,
        &(
            t.kind,
            t.source_session,
            t.source_branch,
            t.source_checkpoint,
            t.source_context,
            t.source_affinity,
            t.source_epoch,
            t.target_session,
            t.target_branch,
            t.target_affinity,
            t.target_epoch,
        ),
    )
}

pub(in crate::manifest) fn compaction_provenance_identity(
    p: &CompactionProvenance,
) -> Result<Digest, StateError> {
    identity(
        b"plakous-agent/runtime-compaction-provenance-v3",
        3,
        &(
            (
                p.source_checkpoint,
                p.source_history,
                p.operation,
                p.route_binding,
                p.model_binding,
                p.harness_plan,
                p.selection_plan,
                p.strategy,
                p.strategy_revision,
                p.source_projection,
            ),
            (
                p.selected_start,
                p.selected_end,
                p.selected_group_count,
                p.selected_segment_count,
                p.selected_identity,
                p.retained_segment_count,
                p.trailing_segment_count,
                p.retained_tail_identity,
            ),
            (
                p.target_history,
                p.target_segment_count,
                p.target_projection,
                p.before,
                p.after,
                p.summary_segment,
                p.usage,
                &p.invalidation,
            ),
        ),
    )
}

pub(super) fn runtime_context_state_identity(
    state: &RuntimeContextState,
) -> Result<Digest, StateError> {
    identity(
        b"plakous-agent/runtime-context-state-v5",
        5,
        &(
            &state.affinity,
            state.occupancy_anchor,
            &state.request_anchor,
            state.transition.as_ref().map(|t| t.identity),
            state.compaction.as_ref().map(|p| p.identity),
            &state.imported_compaction,
        ),
    )
}

pub(super) fn encode_runtime_context_state(
    state: &RuntimeContextState,
) -> Result<Vec<u8>, StateError> {
    state.validate_shape()?;
    let body = json(state)?;
    let bytes = json(&(
        CONTEXT_STATE_MAGIC,
        RUNTIME_CONTEXT_STATE_CODEC_REVISION,
        state,
        root_integrity(b"runtime-context-state", &body)?,
    ))?;
    if bytes.len() > MAX_RUNTIME_CONTEXT_STATE_BYTES {
        return Err(StateError::EnvelopeSize);
    }
    Ok(bytes)
}

pub(super) fn decode_runtime_context_state(
    bytes: &[u8],
) -> Result<RuntimeContextState, StateError> {
    if bytes.len() > MAX_RUNTIME_CONTEXT_STATE_BYTES {
        return Err(StateError::EnvelopeSize);
    }
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let (marker, found, raw, integrity): ([u8; 8], u32, &RawValue, Digest) =
        Deserialize::deserialize(&mut decoder).map_err(|_| StateError::Malformed)?;
    decoder.end().map_err(|_| StateError::TrailingBytes)?;
    if marker != CONTEXT_STATE_MAGIC {
        return Err(StateError::InvalidMagic);
    }
    if found != RUNTIME_CONTEXT_STATE_CODEC_REVISION {
        return Err(StateError::UnsupportedVersion { found });
    }
    let body = raw.get().as_bytes();
    if root_integrity(b"runtime-context-state", body)? != integrity {
        return Err(StateError::IntegrityMismatch);
    }
    let state = parse(body).map_err(|_| StateError::IntegrityMismatch)?;
    if json(&(marker, found, &state, integrity))? != bytes {
        return Err(StateError::InvalidContextState);
    }
    Ok(state)
}
