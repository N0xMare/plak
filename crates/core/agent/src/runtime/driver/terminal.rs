//! Driver terminal publication and queued-root settlement.

use crate::runtime::cleanup::{combine_cleanup_results, contain_cleanup_panic};
use crate::runtime::continuation::{terminal_record_at_checkpoint, terminal_record_for_command};
use crate::runtime::driver::Driver;
use crate::runtime::driver::operations::TurnConsequence;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::terminal::{
    DurableTerminalResultRecord, actor_panic_error, cancelled_error, recovery_gate_error,
    remove_known_turn, terminal_turn_result, valid_terminal_enrichment,
};
use crate::runtime::{
    CommandTerminal, LiveTerminalFacts, PromptCommand, TerminalProposal, TurnResult,
    TurnResultOutcome,
};
use crate::{
    AgentError, AgentErrorKind, AgentEventKind, EventContext, TelemetryObservationKind,
    TelemetryTerminalStatus,
};

/// Minimum feed distance between automatic sweeps of superseded rows.
pub(in crate::runtime) const AUTOMATIC_PRUNE_MINIMUM_CHECKPOINTS: u64 = 64;
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
impl Driver {
    pub(super) async fn settle_roots(
        &mut self,
        run_result: &mut Result<(), AgentError>,
    ) -> Result<(), AgentError> {
        if let Some(command) = self.active_root.clone() {
            let owner_error = run_result.clone().err().unwrap_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "runtime owner retained an active root after its loop ended",
                )
            });
            let settlement = Box::pin(contain_cleanup_panic(async {
                let proposal = self.owner_loss_proposal(&command, &owner_error);
                self.commit_and_publish_terminal(&command, proposal).await
            }))
            .await;
            match settlement {
                Ok(()) => {
                    self.active_root = None;
                    self.active_model_root_scope = None;
                    remove_known_turn(&self.known_turns, command.turn_id);
                }
                Err(error) => {
                    command.shared.publish_terminal_failure(error.clone());
                    *run_result = combine_cleanup_results([run_result.clone(), Err(error)]);
                }
            }
        }
        // PromptCommand no longer owns a Drop-time result escape hatch. The
        // driver must therefore terminalize every still-admitted queued root
        // before releasing session ownership, including recovery-gated exits.
        // In a recovery gate this publishes RecoveryRequired from the last
        // authoritative checkpoint without attempting another store write.
        if !self.roots.is_empty() {
            let drain = AssertUnwindSafe(self.cancel_queued()).catch_unwind().await;
            match drain {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    *run_result = combine_cleanup_results([run_result.clone(), Err(error.clone())]);
                    let recovery = self.recover_queued_after_drain_failure(&error).await;
                    *run_result = combine_cleanup_results([run_result.clone(), recovery]);
                }
                Err(_) => {
                    let error = actor_panic_error();
                    *run_result = combine_cleanup_results([run_result.clone(), Err(error.clone())]);
                    let recovery = self.recover_queued_after_drain_failure(&error).await;
                    *run_result = combine_cleanup_results([run_result.clone(), recovery]);
                }
            }
        }
        Ok(())
    }

    pub(super) fn begin_turn(&mut self, command: &PromptCommand) {
        command.shared.events.observe(
            EventContext::turn(command.turn_id),
            AgentEventKind::TurnStarted,
        );
        // Once, on the first turn of a reopened session whose output budget
        // moved. It rides a turn because that is the only subscription the
        // product has; agent-scoped, it would reach nothing.
        if let Some(rederived) = self.pending_output_bound_rederived.take() {
            command.shared.events.observe(
                EventContext::turn(command.turn_id),
                AgentEventKind::OutputBoundRederived {
                    previous: rederived.previous(),
                    current: rederived.current(),
                },
            );
        }
        let started = crate::executor::now();
        command.shared.mark_telemetry_started(started);
        self.emit_telemetry(
            self.telemetry_context.with_turn(command.turn_id),
            &TelemetryObservationKind::TurnStarted {
                origin: if command.instruction {
                    plakous_model::TurnOrigin::HostWake
                } else {
                    plakous_model::TurnOrigin::UserPrompt
                },
                queue_time: started.saturating_duration_since(command.admitted_at),
            },
        );
        self.steering.clear();
        self.set_tool_preempt(plakous_tools::ToolPreempt::None);
        self.turn_budgets = crate::runtime::operation_record::TurnBudgets::default();
        self.pressure_folds_committed = 0;
        self.reserved_top_level_operations = 0;
        self.last_compaction_diagnostic = None;
    }

    pub(super) async fn cancel_queued(&mut self) -> Result<(), AgentError> {
        while let Some(command) = self.roots.front().cloned() {
            let proposal = if self.recovery_gated {
                TerminalProposal::RecoveryRequired(Box::new(recovery_gate_error()))
            } else {
                TerminalProposal::Cancelled(Box::new(cancelled_error()))
            };
            self.commit_and_publish_terminal(&command, proposal).await?;
            let removed = self.roots.pop_front().ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "published queued root disappeared before driver release",
                )
            })?;
            if removed.turn_id != command.turn_id {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "published queued root release selected a foreign command",
                ));
            }
            remove_known_turn(&self.known_turns, command.turn_id);
        }
        Ok(())
    }

    async fn recover_queued_after_drain_failure(
        &mut self,
        cause: &AgentError,
    ) -> Result<(), AgentError> {
        let mut results = Vec::new();
        while let Some(command) = self.roots.pop_front() {
            let result =
                contain_cleanup_panic(self.publish_terminal_fallback(&command, cause)).await;
            // A turn whose terminal could not be published stays known, so a
            // cancel queued for it is refused `Shutdown`, not `Stale`.
            match &result {
                Ok(()) => remove_known_turn(&self.known_turns, command.turn_id),
                Err(error) => command.shared.publish_terminal_failure(error.clone()),
            }
            results.push(result);
        }
        combine_cleanup_results(results)
    }

    pub(super) async fn commit_and_publish_terminal(
        &mut self,
        command: &PromptCommand,
        mut proposal: TerminalProposal,
    ) -> Result<(), AgentError> {
        if !matches!(proposal, TerminalProposal::Completed(_))
            && !self
                .authority
                .checkpoint()
                .ledger()
                .operation(command.operation_id.0)
                .is_some_and(|record| record.class() == OperationClass::Prepared)
            && let Err(error) = self.cleanup_process_sessions(command.turn_id).await
        {
            proposal = proposal.with_cleanup_failure(error);
        }
        let attempted = AssertUnwindSafe(async {
            let (mut result, terminal) = self.commit_terminal_proposal(command, proposal).await?;
            result.feed_seq = self.authority.feed_seq_at(result.checkpoint.id());
            self.publish_terminal_reply(command, result, Some(terminal))
        })
        .catch_unwind()
        .await;
        match attempted {
            Ok(Ok(())) => {
                self.retention_due = Some(command.turn_id);
                return Ok(());
            }
            Ok(Err(_)) if command.shared.has_published_result() => return Ok(()),
            // The panic came before the event that ends the turn's events.
            Err(_) if command.shared.has_published_result() => {
                return command.shared.announce_terminal().map(drop);
            }
            Ok(Err(error)) => {
                return self.publish_terminal_fallback(command, &error).await;
            }
            Err(_) => {}
        }
        self.publish_terminal_fallback(command, &actor_panic_error())
            .await
    }

    fn publish_terminal_reply(
        &mut self,
        command: &PromptCommand,
        result: TurnResult,
        terminal: Option<DurableTerminalResultRecord>,
    ) -> Result<(), AgentError> {
        let receipt = terminal
            .filter(|_| self.authority.has_store())
            .map(|terminal| CommandTerminal {
                record: terminal,
                live: Some(LiveTerminalFacts {
                    refusal: match &result.outcome {
                        TurnResultOutcome::Completed(_) => None,
                        TurnResultOutcome::Cancelled(error)
                        | TurnResultOutcome::Failed(error)
                        | TurnResultOutcome::RecoveryRequired(error) => {
                            error.reresolution_error().cloned()
                        }
                    },
                    feed_seq: result.feed_seq,
                }),
            });
        command.shared.publish_terminal(result)?;
        if let Some(receipt) = receipt
            && let Some(entry) = self.command_ledger.get_mut(&command.command_id)
        {
            // Once the slot published, the fenced receipt can answer a
            // duplicate without this entry pinning the checkpoint.
            entry.terminal = Some(receipt);
            entry.result = None;
        }
        Ok(())
    }

    /// Idle-only maintenance; failures leave history for the next terminal's retry.
    /// A shutdown with no active root runs it too (see `run_loop`).
    pub(super) async fn retain_due_history_when_idle(&mut self) {
        if let Some(turn_id) = self.retention_due.take() {
            self.retain_history(turn_id, AUTOMATIC_PRUNE_MINIMUM_CHECKPOINTS)
                .await;
        }
    }

    /// Between two rounds of a Working turn, so a long turn's superseded
    /// checkpoints stay bounded by about one prune's minimum plus the recency
    /// margin. Best effort like the idle sweep: a failure leaves history for
    /// the next round.
    pub(super) async fn retain_history_mid_turn(&self, turn_id: plakous_model::TurnId) {
        #[cfg(test)]
        {
            let provider_rounds = self
                .authority
                .checkpoint()
                .ledger()
                .operations()
                .into_iter()
                .filter(|operation| {
                    matches!(
                        operation.kind(),
                        crate::DurableOperationKind::Provider { .. }
                    )
                })
                .count();
            if provider_rounds == 0 {
                crate::test_hooks::note_working_prune_before_provider();
            }
        }
        self.retain_history(
            turn_id,
            crate::test_hooks::working_prune_minimum(AUTOMATIC_PRUNE_MINIMUM_CHECKPOINTS),
        )
        .await;
    }

    async fn retain_history(&self, turn_id: plakous_model::TurnId, minimum: u64) {
        let started = crate::executor::now();
        let pruned = AssertUnwindSafe(self.authority.prune_superseded(minimum))
            .catch_unwind()
            .await;
        let (status, pruned_rows) = match pruned {
            Ok(Ok(None)) => return,
            Ok(Ok(Some(receipt))) => {
                let count = receipt
                    .items
                    .saturating_add(receipt.calls)
                    .saturating_add(receipt.attempts);
                if count == 0 {
                    return;
                }
                (TelemetryTerminalStatus::Completed, count)
            }
            Ok(Err(_)) | Err(_) => (TelemetryTerminalStatus::Failed, 0),
        };
        self.emit_telemetry(
            self.telemetry_context.with_turn(turn_id),
            &TelemetryObservationKind::RetentionFinished {
                elapsed: started.elapsed(),
                status,
                pruned_checkpoints: pruned_rows,
            },
        );
    }

    async fn publish_terminal_fallback(
        &mut self,
        command: &PromptCommand,
        cause: &AgentError,
    ) -> Result<(), AgentError> {
        let checkpoint = self.authority.checkpoint();
        let recovered = match terminal_record_at_checkpoint(&checkpoint, &command.command_id) {
            Ok(terminal) => self
                .rehydrate_terminal_result(&terminal)
                .await
                .ok()
                .map(|result| (result, terminal)),
            Err(_) => None,
        };
        let (result, terminal) = if let Some((result, terminal)) = recovered {
            (result, Some(terminal))
        } else {
            self.gate_recovery();
            let error = AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                format!(
                    "authoritative terminal publication requires exact recovery: {}",
                    cause.message()
                ),
            );
            (
                TurnResult {
                    context_overflow_remedy: None,
                    turn_id: command.turn_id,
                    outcome: TurnResultOutcome::RecoveryRequired(error),
                    recovery_operation: Some(command.operation_id.into()),
                    conversation: checkpoint.canonical().projection(),
                    checkpoint,
                    usage: command.shared.usage(),
                    feed_seq: None,
                },
                None,
            )
        };
        match std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.publish_terminal_reply(command, result, terminal)
        })) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) if command.shared.has_published_result() => Ok(()),
            Err(_) if command.shared.has_published_result() => {
                command.shared.announce_terminal().map(drop)
            }
            Ok(Err(error)) => {
                command.shared.publish_terminal_failure(error.clone());
                Err(error)
            }
            Err(_) => {
                let error = actor_panic_error();
                command.shared.publish_terminal_failure(error.clone());
                Err(error)
            }
        }
    }

    fn owner_loss_proposal(&self, command: &PromptCommand, error: &AgentError) -> TerminalProposal {
        match self
            .root_operation_for_command(command)
            .and_then(|operation| {
                self.operation_class(operation)
                    .map(|class| class == OperationClass::Prepared)
            }) {
            Ok(true) => TerminalProposal::Failed(Box::new(error.clone())),
            Ok(false) | Err(_) => TerminalProposal::RecoveryRequired(Box::new(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                format!(
                    "admitted turn owner ended before terminal checkpoint publication: {}",
                    error.message()
                ),
            ))),
        }
    }

    async fn commit_terminal_proposal(
        &mut self,
        command: &PromptCommand,
        proposal: TerminalProposal,
    ) -> Result<(TurnResult, DurableTerminalResultRecord), AgentError> {
        if let TerminalProposal::Completed(result) = proposal {
            let terminal = terminal_record_at_checkpoint(result.checkpoint(), &command.command_id)?;
            let result = self.rehydrate_terminal_result(&terminal).await?;
            return Ok((result, terminal));
        }
        let committed = {
            let authority = self.authority.checkpoint();
            terminal_record_at_checkpoint(&authority, &command.command_id).ok()
        };
        if let Some(terminal) = committed {
            let result = self.rehydrate_terminal_result(&terminal).await?;
            return Ok((result, terminal));
        }
        let operation_id = match self.root_operation_for_command(command) {
            Ok(operation_id) => operation_id,
            Err(error) => {
                self.gate_recovery();
                return Err(error);
            }
        };
        if self.recovery_gated {
            return Err(recovery_gate_error());
        }
        // The canonical record has no refusal field. Keep the one this
        // publication is committing, and only on the result it returns.
        let live_refusal = proposal_reresolution(&proposal);
        let persistence = match proposal {
            TerminalProposal::Cancelled(error) | TerminalProposal::Failed(error) => {
                self.commit_turn_terminal(
                    &command.command_id,
                    command.turn_id,
                    operation_id,
                    TurnConsequence::Ended(error.as_ref()),
                    command.shared.usage(),
                )
                .await
            }
            TerminalProposal::RecoveryRequired(error) => {
                self.persist_recovery_required(
                    &command.command_id,
                    command.turn_id,
                    operation_id,
                    error.as_ref(),
                    command.shared.usage(),
                )
                .await
            }
            TerminalProposal::Completed(_) => unreachable!("completed proposal handled above"),
        };
        match persistence {
            Ok(checkpoint) => {
                let terminal = terminal_record_at_checkpoint(&checkpoint, &command.command_id)?;
                let mut result = self.rehydrate_terminal_result(&terminal).await?;
                attach_published_reresolution(&mut result, live_refusal);
                Ok((result, terminal))
            }
            Err(error) => Err(self.required_terminal_publication_failure(&error)),
        }
    }

    pub(super) async fn rehydrate_terminal_result(
        &self,
        terminal: &DurableTerminalResultRecord,
    ) -> Result<TurnResult, AgentError> {
        let current = self.authority.checkpoint();
        let current_topology = current.topology();
        let checkpoint = if current.id() == terminal.checkpoint_id {
            Arc::clone(&current)
        } else {
            self.authority
                .load_checkpoint(terminal.checkpoint_id)
                .await?
        };
        let topology = checkpoint.topology();
        if topology.checkpoint_id != terminal.checkpoint_id
            || topology.session_id != current_topology.session_id
            || checkpoint.canonical().history().identity() != terminal.conversation_identity
        {
            return Err(AgentError::new(
                AgentErrorKind::Session,
                "historical terminal checkpoint facts disagree with the result record",
            ));
        }
        let command = checkpoint
            .ledger()
            .commands()
            .into_iter()
            .find(|command| command.command_id() == terminal.command_id)
            .ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Session,
                    "historical terminal checkpoint omitted its root command",
                )
            })?;
        let historical = terminal_record_for_command(checkpoint.ledger(), command)?;
        // Recovery adds one report to a RecoveryRequired root without moving
        // its result checkpoint. No other enrichment is admitted.
        if historical != *terminal
            && !valid_terminal_enrichment(terminal.turn_id, &historical, terminal)
        {
            return Err(AgentError::new(
                AgentErrorKind::Session,
                "historical terminal checkpoint carries a different result record",
            ));
        }
        terminal_turn_result(terminal, checkpoint)
    }
}

fn proposal_reresolution(
    proposal: &TerminalProposal,
) -> Option<crate::runtime::ModelReresolutionError> {
    let error = match proposal {
        TerminalProposal::Cancelled(error)
        | TerminalProposal::Failed(error)
        | TerminalProposal::RecoveryRequired(error) => error.as_ref(),
        TerminalProposal::Completed(_) => return None,
    };
    error.reresolution_error().cloned()
}

pub(super) fn attach_published_reresolution(
    result: &mut TurnResult,
    refusal: Option<crate::runtime::ModelReresolutionError>,
) {
    let Some(refusal) = refusal else {
        return;
    };
    let error = match &mut result.outcome {
        TurnResultOutcome::Failed(error)
        | TurnResultOutcome::Cancelled(error)
        | TurnResultOutcome::RecoveryRequired(error) => error,
        TurnResultOutcome::Completed(_) => return,
    };
    error.attach_reresolution_error(Some(refusal));
}
