//! No model call is made, so the operation is durably recorded as a single
//! atomic `Finalized` transition in one lease-fenced CAS: there is never an
//! ambiguous paid outcome to recover, and no checkpoint is named that the
//! branch does not publish. The successor carries the same provenance,
//! measurements as a summarised compaction, preserves cache affinity, and the
//! exact source checkpoint remains immutable and loadable.
//!
//! The pass is repeatable. A canonical history admits exactly one compaction
//! segment, so the notice merges into the segment the source already has
//! rather than adding one beside it; see `compaction::placeholder`.

use crate::runtime::PromptCommand;
use crate::runtime::compaction::continuation::with_post_compaction_note;
use crate::runtime::compaction::placeholder::{
    PlaceholderCandidate, PlaceholderPass, PlaceholderSuccessor, collect_observation_candidates,
    observation_mask_target,
};
use crate::runtime::compaction::record::compaction_attempt_id;
use crate::runtime::compaction::request::{
    compact_runtime_endpoint_error, tool_group_fence_occupied_tokens,
};
use crate::runtime::compaction::{
    DurableCompactionIdentity, DurablePlaceholderEvidence, DurablePlaceholderRequestRecord,
    ExactCompactionRuntime,
};
use crate::runtime::context::pending_user_segment;
use crate::runtime::driver::Driver;
use crate::runtime::observation::committed_compaction_summary;
use crate::{
    AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentError, AgentEventKind,
    AgentSessionEndpointError, ContextEvaluationAudit, EventContext, StoreAdmission,
};
use plakous_model::{
    CanonicalHistory, ContextStatus, ContextStatusKind, ConversationView, Digest, ModelError,
    ModelErrorKind, ModelErrorPhase, ModelRequest, RequestMetadata, WorkingProjection,
};

/// One accepted placeholders depth with the measurement that justified it.
struct AcceptedPlaceholders {
    successor: PlaceholderSuccessor,
    input: Digest,
    after: ContextEvaluationAudit,
    occupancy_after: Option<u64>,
}

impl Driver {
    pub(super) async fn clip_oversized_result(
        &mut self,
        active: Option<&PromptCommand>,
        origin: super::super::compaction::CompactOrigin,
        runtime: &ExactCompactionRuntime,
        identity: DurableCompactionIdentity,
        operation_id: &str,
        source_harness_plan: Digest,
        no_eligible_detail: &mut Option<&'static str>,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        // Placeholders keep every segment, so they never relieve segment pressure.
        if origin.segment_pressure_only() {
            return Ok(AgentCompactSessionOutcome::NotNeeded);
        }
        let source_history = self
            .authority
            .checkpoint()
            .manifest()
            .canonical()
            .history()
            .clone();
        // A single outsized result may prevent even the summary from fitting.
        // Never search progressively deeper into the hot tail.
        let pass = PlaceholderPass::OverflowClip;
        let candidates = pass.candidates(&source_history);
        if candidates.is_empty() {
            *no_eligible_detail = Some("no oversized consumed tool result");
            return Ok(AgentCompactSessionOutcome::NoEligibleRange);
        }
        let (status, before, _) = match self
            .measure_placeholder_successor_with_wire_digest(runtime, identity, 0, &source_history)
            .await
        {
            Ok(measured) => measured,
            Err(error) if error.kind() == crate::AgentErrorKind::InvalidInput => {
                *no_eligible_detail = Some("history cannot be lowered for overflow clipping");
                return Ok(AgentCompactSessionOutcome::NoEligibleRange);
            }
            Err(error) => return Err(compact_runtime_endpoint_error(&error)),
        };
        let occupancy_before = status.unanchored_occupancy_tokens();
        let accepted = match self
            .probe_placeholder_depth(runtime, identity, &source_history, &candidates, 1, pass)
            .await
        {
            Ok(accepted) => accepted,
            Err(error) if error.kind() == crate::AgentErrorKind::InvalidInput => {
                *no_eligible_detail =
                    Some("overflow clip cannot merge into a native compaction item");
                return Ok(AgentCompactSessionOutcome::NoEligibleRange);
            }
            Err(error) => return Err(compact_runtime_endpoint_error(&error)),
        };
        let Some(accepted) = accepted.filter(|candidate| {
            u128::from(candidate.after.input_tokens()) * 100
                < u128::from(before.input_tokens()) * 95
        }) else {
            *no_eligible_detail = Some("clipping the largest result cannot free 5% and fit");
            return Ok(AgentCompactSessionOutcome::NoEligibleRange);
        };
        self.publish_placeholders(
            active,
            origin,
            identity,
            operation_id,
            accepted,
            source_harness_plan,
            before,
            occupancy_before,
        )
        .await
        .map_err(|error| compact_runtime_endpoint_error(&error))
    }

    /// Stage 1 of an automatic compaction: masks cold tool outputs, oldest
    /// first, with no model call.
    ///
    /// It runs only at the batched trigger: when anchored occupancy, with a
    /// prompt waiting to follow, has reached the scheduled trigger, which
    /// carries a route's pricing-cliff reference and the host's trigger
    /// percent. It lands when the successor and that prompt are at or below
    /// [`observation_mask_target`] of the trigger. The source is measured
    /// fresh, and each successor's reduction is scaled onto the anchored
    /// occupancy the trigger compares against: a fresh `bytes/4` estimate can
    /// be several times the provider's count. Masking more never grows a
    /// successor (each candidate is larger than its placeholder and the pass
    /// adds no per-result note), so the shallowest landing depth is bisected.
    /// Returns `None`, publishing nothing, when Stage 2 must run instead:
    /// nothing cold is eligible, the head is below the trigger, or masking
    /// every candidate still misses the target.
    pub(super) async fn mask_cold_observations(
        &mut self,
        active: Option<&PromptCommand>,
        origin: super::super::compaction::CompactOrigin,
        runtime: &ExactCompactionRuntime,
        identity: DurableCompactionIdentity,
        request: &AgentCompactSessionRequest,
    ) -> Result<Option<AgentCompactSessionOutcome>, AgentSessionEndpointError> {
        let checkpoint = self.authority.checkpoint();
        let canonical = checkpoint.manifest().canonical();
        let history = canonical.history().clone();
        let candidates = collect_observation_candidates(&history);
        let Some(source_harness_plan) = canonical.stable_prefix().resolved_harness_plan_identity()
        else {
            return Ok(None);
        };
        if candidates.is_empty() {
            return Ok(None);
        }
        let pending = request
            .pending_user_input
            .as_ref()
            .map(|input| pending_user_segment(&checkpoint, input))
            .transpose()?;
        let Ok((status, before, _)) = self
            .measure_placeholder_successor_with_wire_digest(runtime, identity, 0, &history)
            .await
        else {
            return Ok(None);
        };
        let fresh = |status: &ContextStatus, audit: &ContextEvaluationAudit| {
            status
                .unanchored_occupancy_tokens()
                .unwrap_or_else(|| audit.input_tokens())
                .max(1)
        };
        let fresh_before = fresh(&status, &before);
        let pending_fresh = match pending {
            None => 0,
            Some(pending) => {
                let mut segments = history.segments().to_vec();
                segments.push(pending);
                let Ok(with_pending) = CanonicalHistory::new(segments) else {
                    return Ok(None);
                };
                let Ok((status, audit, _)) = self
                    .measure_placeholder_successor_with_wire_digest(
                        runtime,
                        identity,
                        0,
                        &with_pending,
                    )
                    .await
                else {
                    return Ok(None);
                };
                fresh(&status, &audit).saturating_sub(fresh_before)
            }
        };
        let trigger_percent = self.read_compaction_trigger_percent().await;
        let Some(trigger) = self
            .with_compaction_schedule(status, trigger_percent)
            .compaction_trigger_tokens()
        else {
            return Ok(None);
        };
        // The fence compares the trigger with occupancy anchored on the
        // provider's last count; an unanchored head has only the estimate.
        let occupancy = tool_group_fence_occupied_tokens(Some(fresh_before), self.context_anchor)
            .unwrap_or(fresh_before);
        // The prompt's fresh estimate, on the same anchored scale.
        let pending_tokens = u64::try_from(
            u128::from(pending_fresh) * u128::from(occupancy) / u128::from(fresh_before),
        )
        .unwrap_or(u64::MAX);
        if occupancy.saturating_add(pending_tokens) < trigger {
            return Ok(None);
        }
        let Some(target) = observation_mask_target(trigger).checked_sub(pending_tokens) else {
            return Ok(None);
        };
        let mut landed = None;
        let (mut low, mut high) = (1, candidates.len());
        // The deepest pass first: when it misses, nothing shallower lands.
        let mut count = high;
        while low <= high {
            let Ok(probe) = self
                .probe_placeholder_depth(
                    runtime,
                    identity,
                    &history,
                    &candidates,
                    count,
                    PlaceholderPass::Observation,
                )
                .await
            else {
                // A probe failure keeps a depth that already landed.
                break;
            };
            let lands = probe.filter(|candidate| {
                let fresh_after = candidate
                    .occupancy_after
                    .unwrap_or_else(|| candidate.after.input_tokens());
                u128::from(occupancy) * u128::from(fresh_after)
                    <= u128::from(target) * u128::from(fresh_before)
            });
            match lands {
                Some(candidate) => {
                    landed = Some(candidate);
                    high = count - 1;
                }
                None if landed.is_none() => return Ok(None),
                None => low = count + 1,
            }
            count = low + (high.saturating_sub(low)) / 2;
        }
        let Some(accepted) = landed else {
            return Ok(None);
        };
        self.publish_placeholders(
            active,
            origin,
            identity,
            &request.operation_id,
            accepted,
            source_harness_plan,
            before,
            Some(fresh_before),
        )
        .await
        .map(Some)
        .map_err(|error| compact_runtime_endpoint_error(&error))
    }

    /// Measures one candidate depth offline.
    async fn probe_placeholder_depth(
        &mut self,
        runtime: &ExactCompactionRuntime,
        identity: DurableCompactionIdentity,
        history: &CanonicalHistory,
        candidates: &[PlaceholderCandidate],
        count: usize,
        pass: PlaceholderPass,
    ) -> Result<Option<AcceptedPlaceholders>, AgentError> {
        let successor = pass.successor(history, candidates, count, identity.workflow_id)?;
        let (status, after, _) = self
            .measure_placeholder_successor_with_wire_digest(
                runtime,
                identity,
                count,
                &successor.history,
            )
            .await?;
        if !matches!(status.kind(), ContextStatusKind::Fits { .. }) {
            return Ok(None);
        }
        // Compaction records keep before and after on one unanchored basis.
        let occupancy = status.unanchored_occupancy_tokens();
        Ok(Some(AcceptedPlaceholders {
            input: history.identity(),
            successor,
            after,
            occupancy_after: occupancy,
        }))
    }

    pub(super) async fn measure_placeholder_successor_with_wire_digest(
        &mut self,
        runtime: &ExactCompactionRuntime,
        identity: DurableCompactionIdentity,
        depth: usize,
        successor: &CanonicalHistory,
    ) -> Result<(ContextStatus, ContextEvaluationAudit, Option<Digest>), AgentError> {
        let mut measurement_key = format!("placeholder-measurement-{depth}").into_bytes();
        measurement_key.extend_from_slice(&successor.identity().identity_bytes());
        let attempt_id = compaction_attempt_id(identity.workflow_id, &measurement_key)?;
        let prepared_at = runtime.clock.now();
        let request = ModelRequest::from_parts(
            self.authority
                .checkpoint()
                .manifest()
                .canonical()
                .stable_prefix()
                .clone(),
            ConversationView::from_shared(successor.clone(), WorkingProjection::default()),
            RequestMetadata::for_session_workflow(
                self.run_id,
                identity.workflow_id,
                attempt_id,
                prepared_at,
            ),
        )
        .map_err(|error| ModelError::new(ModelErrorKind::InvalidRequest, error.to_string()))
        .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))?;
        // Do not attach the live turn's family artifact: the successor's
        // coverage differs, and measuring against the live binding reports
        // Fits at depth 1 even when occupancy is still over the envelope.
        // Preserve the source session affinity, however: Claude OAuth needs
        // its logical session identity even for an offline measurement.
        let affinity = self
            .authority
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .affinity()
            .clone();
        self.measure_compaction_projection_with_wire_digest(
            runtime,
            request,
            Some(affinity),
            prepared_at,
        )
        .await
    }

    /// Publishes the placeholder pass in one lease-fenced CAS.
    async fn publish_placeholders(
        &mut self,
        active: Option<&PromptCommand>,
        origin: super::super::compaction::CompactOrigin,
        identity: DurableCompactionIdentity,
        operation_id: &str,
        accepted: AcceptedPlaceholders,
        source_harness_plan: Digest,
        before: ContextEvaluationAudit,
        occupancy_before: Option<u64>,
    ) -> Result<AgentCompactSessionOutcome, AgentError> {
        let source = identity.source;
        let checkpoint = self.authority.checkpoint();
        let canonical = checkpoint.manifest().canonical();
        let AcceptedPlaceholders {
            successor,
            input,
            after,
            occupancy_after,
        } = accepted;
        let (operation, context) = successor.publication(
            &checkpoint,
            identity,
            input,
            source_harness_plan,
            before,
            after,
        )?;
        let version = 1;
        let request = DurablePlaceholderRequestRecord {
            version,
            workflow_id: identity.workflow_id,
            turn_fence: origin.is_turn_fence(),
            operation_id: operation_id.to_owned(),
            source_session: source.session_id,
            source_branch: source.branch_id,
            source_checkpoint: source.checkpoint_id,
            source_history: canonical.history().identity(),
            source_projection: canonical.projection().identity(),
            source_harness_plan,
            selected_start: successor.selected_start,
            selected_end: successor.selected_end,
            replaced_results: successor.replaced_results,
            replaced_bytes: successor.replaced_bytes,
            before_measurement: before.measurement_identity(),
            before_status: before.status_identity(),
            before_input_tokens: before.input_tokens(),
            target_affinity_entropy: [0; 32],
        };
        let evidence = DurablePlaceholderEvidence {
            version,
            workflow_id: identity.workflow_id,
            source_checkpoint: source.checkpoint_id,
            operation,
            successor_history: successor.history.identity(),
            notice_segment: successor.notice.identity(),
            replaced_results: successor.replaced_results,
            replaced_bytes: successor.replaced_bytes,
            after_measurement: after.measurement_identity(),
            after_status: after.status_identity(),
            after_input_tokens: after.input_tokens(),
        };
        let ledger = self.offline_compaction_ledger(identity, &request, &evidence)?;
        let published_history = with_post_compaction_note(
            successor.history,
            canonical.history(),
            self.post_compaction_note.as_ref(),
            || self.entry_id(),
        )?;
        self.publish_compacted_history(
            StoreAdmission::Ordinary,
            identity,
            checkpoint.manifest().lifecycle().clone(),
            published_history,
            ledger,
            context,
        )
        .await?;
        let observation = AgentEventKind::ToolResultsReplaced {
            results: successor.replaced_results,
            bytes: successor.replaced_bytes,
            tokens_before: occupancy_before.unwrap_or_else(|| before.input_tokens()),
            tokens_after: occupancy_after.unwrap_or_else(|| after.input_tokens()),
        };
        // An idle `/compact` that lands on this rung has no turn to hang the
        // observation on, but the operator still needs to be told that tool
        // bodies stopped being quoted verbatim.
        match active {
            Some(command) => {
                let _ = command
                    .shared
                    .events
                    .publish(EventContext::turn(command.turn_id), observation);
            }
            None => {
                let _ = self.events.publish(EventContext::agent(), observation);
            }
        }
        Ok(AgentCompactSessionOutcome::Compacted {
            workflow_id: identity.workflow_id,
            source: source.checkpoint_id,
            target: identity.success_checkpoint,
            summary: committed_compaction_summary(&self.authority)
                .map(|summary| summary.with_occupancy(occupancy_before, occupancy_after)),
            feed_seq: self.authority.feed_seq_at(identity.success_checkpoint),
        })
    }
}
