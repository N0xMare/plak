use super::*;

fn identity(
    tag: &[u8],
    revision: u32,
    fields: &impl serde::Serialize,
) -> Result<Digest, RuntimeManifestError> {
    Digest::sha256(
        DigestDomain::ContextBudget,
        revision,
        &[tag, &json(fields)?],
    )
    .map_err(|_| RuntimeManifestError::InvalidDigest)
}

pub(super) fn runtime_context_transition_identity(
    t: &RuntimeContextTransition,
) -> Result<Digest, RuntimeManifestError> {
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
) -> Result<Digest, RuntimeManifestError> {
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
) -> Result<Digest, RuntimeManifestError> {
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
) -> Result<Vec<u8>, RuntimeManifestError> {
    state.validate_shape()?;
    let body = json(state)?;
    encode_envelope(
        CONTEXT_STATE_MAGIC,
        RUNTIME_CONTEXT_STATE_CODEC_REVISION,
        &body,
        root_integrity(b"runtime-context-state", &body)?,
        MAX_RUNTIME_CONTEXT_STATE_BYTES,
    )
}

pub(super) fn decode_runtime_context_state(
    bytes: &[u8],
) -> Result<RuntimeContextState, RuntimeManifestError> {
    let body = decode_envelope(
        bytes,
        CONTEXT_STATE_MAGIC,
        RUNTIME_CONTEXT_STATE_CODEC_REVISION,
        MAX_RUNTIME_CONTEXT_STATE_BYTES,
        b"runtime-context-state",
    )?;
    let state = parse(body).map_err(|_| RuntimeManifestError::IntegrityMismatch)?;
    if json(&state)? != body {
        return Err(RuntimeManifestError::InvalidContextState);
    }
    Ok(state)
}
