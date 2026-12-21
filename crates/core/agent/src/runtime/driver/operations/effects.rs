use crate::DriverState;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::{
    CallPhase, CommandPhase, CommandReport, LedgerOperation, Operation, Request, claim_digest,
};

use super::{
    ActorCommandEffect, AgentError, AgentErrorKind, AuthorizedToolInvocation,
    ClaimedToolInvocation, CommandId, CommandInput, ControlError, Digest, Driver,
    DurableCommandRecord, DurableOperationKind, EffectDispatchIntent, HistorySegment, OperationId,
    Ordering, Phase, RuntimeLifecycle, RuntimeWorkingRoot, TurnId, durable_command_effect,
    durable_rejection, effect_intent_bytes, effect_operation_intent_digest, ledger_needs_retention,
    runtime_manifest_error, working_lifecycle,
};

impl Driver {
    pub(in crate::runtime::driver) async fn prepare_operation(
        &mut self,
        turn_id: TurnId,
        kind: DurableOperationKind,
        request: Result<Request, AgentError>,
        segment: Option<HistorySegment>,
    ) -> Result<OperationId, AgentError> {
        let operation_id = self.take_operation_id()?;
        self.prepare_operation_with_id(turn_id, operation_id, kind, request, segment)
            .await
    }

    pub(in crate::runtime::driver) async fn prepare_operation_with_id(
        &mut self,
        turn_id: TurnId,
        operation_id: OperationId,
        kind: DurableOperationKind,
        request: Result<Request, AgentError>,
        segment: Option<HistorySegment>,
    ) -> Result<OperationId, AgentError> {
        Box::pin(self.publish_prepared_operations(
            turn_id,
            [(operation_id, kind, request)],
            segment,
        ))
        .await?;
        Ok(operation_id)
    }

    pub(in crate::runtime::driver) async fn prepare_effect_operations(
        &mut self,
        turn_id: TurnId,
        requests: Vec<(DurableOperationKind, Result<Request, AgentError>)>,
    ) -> Result<Vec<OperationId>, AgentError> {
        let mut ids = Vec::with_capacity(requests.len());
        let mut records = Vec::with_capacity(requests.len());
        for (kind, request) in requests {
            let id = self.take_operation_id()?;
            ids.push(id);
            records.push((id, kind, request));
        }
        Box::pin(self.publish_prepared_operations(turn_id, records, None)).await?;
        Ok(ids)
    }

    async fn publish_prepared_operations(
        &mut self,
        turn_id: TurnId,
        records: impl IntoIterator<
            Item = (
                OperationId,
                DurableOperationKind,
                Result<Request, AgentError>,
            ),
        > + Send,
        segment: Option<HistorySegment>,
    ) -> Result<(), AgentError> {
        let checkpoint_id = self.checkpoint_id()?;
        let (mut history, mut ledger, context, family) = {
            let manifest = self.authority.checkpoint();
            (
                manifest.canonical().history().clone(),
                manifest.ledger().clone(),
                manifest.canonical().context().retained_for_exact_resume(),
                manifest.provider_state().cloned(),
            )
        };
        if let Some(segment) = segment {
            history = history.append(segment).map_err(|_| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "canonical history rejected an atomic semantic group",
                )
            })?;
        }
        for (operation_id, kind, request) in records {
            // The request's size bound is checked here, after its id is
            // taken and the segment appended, as it always was.
            let operation = Operation::prepared(operation_id.0, &kind, request?)
                .map_err(runtime_manifest_error)?;
            ledger = ledger
                .push_operation(LedgerOperation::new(operation))
                .map_err(runtime_manifest_error)?;
        }
        let lifecycle = working_lifecycle(turn_id, &ledger)?;
        self.publish_checkpoint(checkpoint_id, lifecycle, history, ledger, context, family)
            .await?;
        Ok(())
    }

    pub(in crate::runtime::driver) async fn claim_mutating_effect(
        &mut self,
        turn_id: TurnId,
        effect_operation: OperationId,
        intent: EffectDispatchIntent,
        authorized: AuthorizedToolInvocation,
    ) -> Result<ClaimedToolInvocation, AgentError> {
        self.certify_mutating_effect_recovery()?;
        let claims = self
            .persist_effect_claims(turn_id, [(effect_operation, &intent)])
            .await?;
        self.mint_claimed_effect(authorized, intent, claims[0])
    }

    pub(in crate::runtime::driver) fn mint_claimed_effect(
        &self,
        authorized: AuthorizedToolInvocation,
        intent: EffectDispatchIntent,
        claim_evidence_digest: Digest,
    ) -> Result<ClaimedToolInvocation, AgentError> {
        self.tools
            .claim_effect(authorized, intent, claim_evidence_digest)
            .map_err(|error| {
                self.accepting.store(false, Ordering::Release);
                AgentError::from_tool(&error)
            })
    }

    pub(in crate::runtime::driver) async fn persist_effect_claims<'a>(
        &mut self,
        turn_id: TurnId,
        operations: impl IntoIterator<Item = (OperationId, &'a EffectDispatchIntent)> + Send,
    ) -> Result<Vec<Digest>, AgentError> {
        let checkpoint = self.authority.checkpoint();
        let mut transitions = Vec::new();
        let mut digests = Vec::new();
        for (operation, intent) in operations {
            let claim = Self::effect_claim_evidence(&checkpoint, turn_id, operation, intent)?;
            let digest = claim_digest(&claim).map_err(runtime_manifest_error)?;
            digests.push(digest);
            transitions.push((operation, Phase::Call(CallPhase::Claimed { digest })));
        }
        self.transition_operations(turn_id, transitions).await?;
        Ok(digests)
    }

    fn effect_claim_evidence(
        checkpoint: &DriverState,
        turn_id: TurnId,
        effect_operation: OperationId,
        intent: &EffectDispatchIntent,
    ) -> Result<Vec<u8>, AgentError> {
        if intent.digest() != effect_operation_intent_digest(checkpoint, effect_operation)? {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "effect claim disagrees with the prepared durable intent",
            ));
        }
        let effect = checkpoint
            .ledger()
            .operation(effect_operation.0)
            .ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "effect claim referenced an unknown prepared operation",
                )
            })?;
        if !matches!(effect.kind(), DurableOperationKind::Effect { .. })
            || effect.class() != OperationClass::Prepared
        {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "effect claim is not bound to a prepared effect",
            ));
        }
        if effect.kind().turn_id() != Some(turn_id) {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "effect claim targets another turn",
            ));
        }
        effect_intent_bytes(intent)
    }

    pub(in crate::runtime::driver) async fn persist_command_classification(
        &mut self,
        command_id: &CommandId,
        sequence: u64,
        turn_id: Option<TurnId>,
        binding: Digest,
        canonical_input: CommandInput,
        effect: ActorCommandEffect,
        rejection: Option<&ControlError>,
    ) -> Result<Option<OperationId>, AgentError> {
        let checkpoint_id = self.checkpoint_id()?;
        let durable_effect = durable_command_effect(effect)?;
        let accepted = rejection.is_none();
        let operation_id = accepted.then(|| self.take_operation_id()).transpose()?;
        let (history, ledger, context, family, prior_lifecycle) = {
            let manifest = self.authority.checkpoint();
            let operation_turn_id = if matches!(effect, ActorCommandEffect::Root) {
                turn_id
            } else {
                match manifest.lifecycle() {
                    RuntimeLifecycle::Working {
                        root: RuntimeWorkingRoot::Turn { turn_id, .. },
                        ..
                    } => Some(*turn_id),
                    RuntimeLifecycle::Working {
                        root: RuntimeWorkingRoot::SessionWorkflow(_),
                        ..
                    } => {
                        return Err(AgentError::new(
                            AgentErrorKind::Internal,
                            "turn command cannot join an active session workflow",
                        ));
                    }
                    RuntimeLifecycle::Quiescent => turn_id,
                }
            };
            let record = DurableCommandRecord::new(
                command_id.as_str(),
                sequence,
                turn_id,
                binding,
                canonical_input.kind,
                canonical_input.bytes,
                durable_effect,
                rejection.map(durable_rejection),
            )
            .and_then(|record| match operation_id {
                Some(operation_id) => record.with_op(operation_id.0),
                None => Ok(record),
            })
            .map_err(|error| match error {
                // The receipt stores the command's canonical input: an input
                // too large for it is refused before anything is stored. Text
                // is held as base64, so the 4 MiB bound admits about 3 MiB of
                // text.
                crate::StateError::ComponentSize => AgentError::new(
                    AgentErrorKind::InvalidInput,
                    "command input exceeds the 4 MiB bound of its stored receipt",
                ),
                other => runtime_manifest_error(other),
            })?;
            let mut ledger = manifest
                .ledger()
                .append_command(record)
                .map_err(runtime_manifest_error)?;
            if matches!(effect, ActorCommandEffect::Root)
                && manifest.lifecycle() == &RuntimeLifecycle::Quiescent
            {
                ledger = ledger
                    .with_retired_attempts(None)
                    .map_err(runtime_manifest_error)?;
            }
            let pending_operation = operation_id
                .map(|operation_id| {
                    Operation::prepared(
                        operation_id.0,
                        &DurableOperationKind::Command {
                            turn_id: operation_turn_id,
                        },
                        Request::Command,
                    )
                    .map(LedgerOperation::new)
                    .map_err(runtime_manifest_error)
                })
                .transpose()?;
            // The new receipt makes the previous root eligible for retention.
            // Prune before appending its operation: a recovered, finalized
            // latest turn can occupy every operation slot (spec 01 §3).
            if matches!(effect, ActorCommandEffect::Root)
                && manifest.lifecycle() == &RuntimeLifecycle::Quiescent
                && ledger_needs_retention(&ledger)
            {
                let owned_turns = self
                    .active_root
                    .iter()
                    .chain(self.roots.iter())
                    .map(|root| root.turn_id)
                    .collect();
                let anchor = pending_operation.ok_or_else(|| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "root admission retention requires its pending operation",
                    )
                })?;
                ledger = crate::runtime::operation_record::retain_quiescent_ledger_with_anchor(
                    &ledger,
                    &owned_turns,
                    crate::manifest::RetentionAnchor::NewRecord(Box::new(anchor)),
                )?;
            } else if let Some(record) = pending_operation {
                ledger = ledger
                    .append_operation(record)
                    .map_err(runtime_manifest_error)?;
            }
            (
                manifest.canonical().history().clone(),
                ledger,
                manifest.canonical().context().retained_for_exact_resume(),
                manifest.provider_state().cloned(),
                manifest.lifecycle().clone(),
            )
        };
        let lifecycle = if accepted {
            let lifecycle_turn = match prior_lifecycle {
                RuntimeLifecycle::Working {
                    root: RuntimeWorkingRoot::Turn { turn_id, .. },
                    ..
                } => turn_id,
                RuntimeLifecycle::Working {
                    root: RuntimeWorkingRoot::SessionWorkflow(_),
                    ..
                } => {
                    return Err(AgentError::new(
                        AgentErrorKind::Internal,
                        "turn command cannot join an active session workflow",
                    ));
                }
                RuntimeLifecycle::Quiescent => turn_id.unwrap_or(
                    TurnId::try_from(self.run_id.as_uuid())
                        .map_err(|error| AgentError::from_identity(&error))?,
                ),
            };
            working_lifecycle(lifecycle_turn, &ledger)?
        } else {
            prior_lifecycle
        };
        let published = self
            .publish_checkpoint(checkpoint_id, lifecycle, history, ledger, context, family)
            .await?;
        // The caller inserts this new receipt into the actor index next.
        // Mirror admission-time retention only after its CAS has succeeded.
        if published.ledger().command_count() < self.command_ledger.len().saturating_add(1) {
            self.retain_command_index(&published);
        }
        Ok(operation_id)
    }

    pub(in crate::runtime::driver) async fn complete_command_operation(
        &mut self,
        turn_id: TurnId,
        operation_id: OperationId,
        effect: ActorCommandEffect,
    ) -> Result<(), AgentError> {
        let mut plan = self.commit_plan()?;
        if self.operation_class(operation_id)? == OperationClass::Prepared {
            plan.transitions.push((operation_id, Phase::Dispatched));
        }
        let report = CommandReport::Control(durable_command_effect(effect)?);
        plan.transitions.push((
            operation_id,
            Phase::Command(CommandPhase::Settled {
                not_dispatched: false,
                report,
            }),
        ));
        plan.finalize.insert(operation_id);
        self.publish_commit_plan(turn_id, plan).await?;
        Ok(())
    }
}
