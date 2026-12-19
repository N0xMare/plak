//! Typed views of runtime-private record encodings for the change feed's
//! fact function (`crate::feed::facts`). Nothing here decides a fact; it only
//! reads what a record already says.

use std::sync::Arc;

use plakous_model::{
    CallId, CheckpointId, FinishReason, ToolCallBlock, ToolCallerLineage, ToolName, TurnId,
};

use super::LedgerOperation;
use super::compaction::DurableCompactionIdentity;
use super::durable::DurableSessionAddress;
use super::durable::effect_recovery::decode_effect_call;
use super::observation::history_tool_call_observation;
use super::operation_record::typed::{
    CallPhase, CallReport, CommandPhase, CommandReport, CompactionClose, CompactionRequest, Fold,
    NotApplied, Publication,
};
use super::terminal::{
    DurableTerminalOutcome, DurableTerminalResultRecord, read_terminal_result_record,
    terminal_turn_result,
};
use super::{DurableActorCommandEffect, DurableCommandKind};
use crate::feed::{
    FeedCallerLineage, FeedCancelCause, FeedCommandKind, FeedCompactPass, FeedContextLimit,
    FeedTurnOutcome,
};
use crate::internal::JobRow;
use crate::{
    AgentError, AgentErrorKind, CommandId, ContextOverflowRemedy, ControlErrorKind, DriverState,
    DurableCommandDisposition, DurableCommandRecord, TurnUsage,
};

/// What one command record says about itself.
pub(crate) struct CommandView {
    pub(crate) kind: FeedCommandKind,
    pub(crate) rejection: Option<ControlErrorKind>,
}

pub(crate) fn command_view(record: &DurableCommandRecord) -> CommandView {
    let kind = match record.kind() {
        DurableCommandKind::StartInstruction => FeedCommandKind::Root {
            origin: plakous_model::TurnOrigin::HostWake,
        },
        DurableCommandKind::Start | DurableCommandKind::FollowUp => FeedCommandKind::Root {
            origin: plakous_model::TurnOrigin::UserPrompt,
        },
        DurableCommandKind::Steer => FeedCommandKind::Steer,
        DurableCommandKind::ResolveDecision => FeedCommandKind::EffectDecision,
        DurableCommandKind::Cancel => FeedCommandKind::Cancel,
    };
    let rejection = record.rejection().map(super::DurableControlRejection::kind);
    CommandView { kind, rejection }
}

fn command_frame<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, tail) = rest.split_first_chunk::<8>()?;
    let length = usize::try_from(u64::from_be_bytes(*length)).ok()?;
    let (frame, tail) = tail.split_at_checked(length)?;
    *rest = tail;
    Some(frame)
}

/// What an effect's committed call block says about the call.
pub(crate) struct EffectView {
    pub(crate) exposed_name: ToolName,
    pub(crate) lineage: FeedCallerLineage,
    pub(crate) subject: Option<String>,
}

/// The exposed tool name, caller lineage and presentation subject of a direct
/// effect, from its committed call block.
pub(crate) fn effect_view(record: &LedgerOperation) -> Result<EffectView, AgentError> {
    Ok(call_view(decode_effect_call(record)?.call()))
}

fn call_view(call: &ToolCallBlock) -> EffectView {
    let lineage = match call.correlation().caller_lineage() {
        ToolCallerLineage::Direct => FeedCallerLineage::Direct,
        ToolCallerLineage::ProviderProgrammatic { kind, execution_id } => {
            FeedCallerLineage::ProviderProgrammatic {
                kind: kind.clone(),
                execution_id: execution_id.clone(),
            }
        }
        &ToolCallerLineage::LocalProgrammatic {
            evaluation_operation_id,
            ref cell_id,
            request_sequence,
            depth,
            ..
        } => FeedCallerLineage::LocalProgrammatic {
            evaluation_operation_id,
            parent_call_id: None,
            cell_id: cell_id.clone(),
            request_sequence,
            depth,
        },
    };
    EffectView {
        exposed_name: call.exposed_name().clone(),
        lineage,
        subject: history_tool_call_observation(call)
            .subject()
            .map(str::to_owned),
    }
}

/// The command operation the ledger recorded for an accepted command.
pub(crate) fn command_operation_id(
    successor: &DriverState,
    command: &DurableCommandRecord,
) -> Option<u64> {
    successor
        .ledger()
        .command_operation(command)
        .map(LedgerOperation::operation_id)
}

/// What a compaction operation's request and evidence record about it.
pub(crate) struct CompactionView {
    pub(crate) turn_fence: bool,
    pub(crate) operation_id: String,
    pub(crate) pass: FeedCompactPass,
    pub(crate) tokens_before: u64,
    /// Present once a successor was published.
    pub(crate) tokens_after: Option<u64>,
}

pub(crate) fn compaction_view(record: &LedgerOperation) -> Result<CompactionView, AgentError> {
    let invalid = || integrity("compaction operation request could not be reconstructed");
    let Some(workflow) = record
        .operation()
        .as_workflow()
        .filter(|workflow| workflow.request.admits(workflow.workflow))
    else {
        return Err(invalid());
    };
    let (operation_id, source, pass, tokens_before, turn_fence) = match &workflow.request {
        CompactionRequest::Placeholders(offline) => {
            let pass = match offline.version {
                1 => FeedCompactPass::Placeholders,
                2 => FeedCompactPass::ReplayOmission,
                _ => return Err(invalid()),
            };
            let source = DurableSessionAddress::new(
                offline.source_session,
                offline.source_branch,
                offline.source_checkpoint,
            );
            (
                offline.operation_id.clone(),
                source,
                pass,
                offline.before_input_tokens,
                offline.turn_fence,
            )
        }
        CompactionRequest::Residency(offline) => {
            let source = DurableSessionAddress::new(
                offline.source_session,
                offline.source_branch,
                offline.source_checkpoint,
            );
            (
                offline.operation_id.clone(),
                source,
                FeedCompactPass::Residency,
                offline.before_input_tokens,
                true,
            )
        }
        CompactionRequest::Paid(paid) => {
            let pass = match paid.version {
                2 => FeedCompactPass::Summary,
                3 => FeedCompactPass::Native,
                _ => return Err(invalid()),
            };
            let source = paid.source();
            (
                paid.operation_id.clone(),
                source,
                pass,
                paid.before_input_tokens,
                paid.turn_fence,
            )
        }
    };
    let identity = DurableCompactionIdentity::new(&operation_id, source)?;
    // Only a publication of the request's own pass reports its tokens.
    let close = workflow.close().filter(|close| match close {
        CompactionClose::Published(publication) => publication.admits(identity.workflow_id),
        _ => true,
    });
    let tokens_after = match (pass, close) {
        (
            FeedCompactPass::Placeholders | FeedCompactPass::ReplayOmission,
            Some(CompactionClose::Published(Publication::Placeholders(offline))),
        ) => Some(offline.after_input_tokens),
        (
            FeedCompactPass::Residency,
            Some(CompactionClose::Published(Publication::Residency(residency))),
        ) => Some(residency.after_input_tokens),
        (
            FeedCompactPass::Summary | FeedCompactPass::Native,
            Some(CompactionClose::Published(Publication::Summary(publication))),
        ) => Some(publication.after_input_tokens()),
        _ => None,
    };
    Ok(CompactionView {
        turn_fence,
        operation_id,
        pass,
        tokens_before,
        tokens_after,
    })
}

/// The failure a compaction finalized without a successor recorded.
pub(crate) fn compaction_failure(record: &LedgerOperation) -> Result<AgentError, AgentError> {
    match record
        .operation()
        .as_workflow()
        .and_then(|workflow| workflow.close())
    {
        Some(CompactionClose::Failed(error)) => compaction_failure_error(error),
        Some(_) => Err(integrity(
            "compaction failure evidence is not reconstructive",
        )),
        None => Err(integrity("compaction failure is not finalized")),
    }
}

/// Whether the closure record names this operation among those it abandoned.
pub(crate) fn operation_abandoned_at(
    successor: &DriverState,
    operation_id: u64,
) -> Result<bool, AgentError> {
    for record in successor.ledger().operations() {
        let crate::DurableOperationKind::Command {
            turn_id: Some(turn_id),
        } = record.kind()
        else {
            continue;
        };
        let Some(terminal) = closed_terminal(record) else {
            continue;
        };
        if terminal.turn_id != *turn_id {
            return Err(integrity("root terminal record names a foreign turn"));
        }
        if terminal
            .abandonment
            .as_ref()
            .is_some_and(|report| report.operations().contains(&operation_id))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A root turn's terminal as its consequence commit recorded it.
pub(crate) struct RootTerminal {
    pub(crate) turn_id: TurnId,
    pub(crate) command_id: CommandId,
    pub(crate) outcome: FeedTurnOutcome,
    pub(crate) usage: TurnUsage,
}

/// What a command operation finalized at `successor` closed.
pub(crate) enum CommandOperation {
    RootTerminal(RootTerminal),
    /// A steer this commit settled with not-applied evidence.
    SteerNotApplied,
    Other,
}

pub(crate) use super::operation_record::typed::PhaseKind;

/// Whether a compaction workflow or its summary attempt closed as
/// abandoned.
pub(crate) fn compaction_abandoned(workflow: &LedgerOperation, summary: &LedgerOperation) -> bool {
    workflow
        .operation()
        .as_workflow()
        .is_some_and(super::operation_record::typed::WorkflowOp::abandoned)
        || summary.operation().as_attempt().is_some_and(|attempt| {
            attempt.fold() == Some(super::operation_record::typed::AttemptFold::Abandoned)
        })
}

/// The terminal a root command closed with.
fn closed_terminal(record: &LedgerOperation) -> Option<&DurableTerminalResultRecord> {
    match record.operation().as_command()?.phases.last()? {
        CommandPhase::Closed(CommandReport::Terminal(terminal)) => Some(terminal),
        _ => None,
    }
}

/// What a command operation that gained the phases from `start` on in the
/// commit to `successor` closed.
pub(crate) fn command_operation(
    successor: &Arc<DriverState>,
    record: &LedgerOperation,
    start: usize,
) -> Result<CommandOperation, AgentError> {
    let crate::DurableOperationKind::Command {
        turn_id: Some(turn_id),
    } = record.kind()
    else {
        return Ok(CommandOperation::Other);
    };
    let Some(command) = successor
        .ledger()
        .operation_command(record)
        .filter(|command| {
            command.turn_id() == Some(*turn_id)
                && command.disposition() == DurableCommandDisposition::Accepted
        })
    else {
        return Ok(CommandOperation::Other);
    };
    match command.effect() {
        DurableActorCommandEffect::Root => {}
        DurableActorCommandEffect::SteerQueued { .. } => {
            let not_applied = record.operation().as_command().is_some_and(|command| {
                command.phases.iter().skip(start).any(|phase| {
                    matches!(
                        phase,
                        CommandPhase::Settled {
                            report: CommandReport::NotApplied(
                                NotApplied::SteerUnapplied | NotApplied::ClosedByTerminal
                            ),
                            ..
                        } | CommandPhase::Closed(CommandReport::NotApplied(
                            NotApplied::SteerUnapplied | NotApplied::ClosedByTerminal
                        ))
                    )
                })
            });
            return Ok(if not_applied {
                CommandOperation::SteerNotApplied
            } else {
                CommandOperation::Other
            });
        }
        _ => return Ok(CommandOperation::Other),
    }
    if !record.is_folded() {
        return Ok(CommandOperation::Other);
    }
    let Some(terminal) = closed_terminal(record) else {
        return Err(integrity("root terminal record could not be read"));
    };
    let command_id = CommandId::new(terminal.command_id.as_str())
        .map_err(|_| integrity("root terminal command identity is invalid"))?;
    if terminal.turn_id != *turn_id || terminal.command_id != command.command_id() {
        return Err(integrity("root terminal record does not match its command"));
    }
    let terminal = terminal.clone();
    let outcome = match &terminal.outcome {
        DurableTerminalOutcome::Completed(response) => match response.finish().reason() {
            FinishReason::Refusal => FeedTurnOutcome::Refused,
            finish => FeedTurnOutcome::Completed { finish },
        },
        DurableTerminalOutcome::Failed(error) => {
            let result = terminal_turn_result(&terminal, Arc::clone(successor))?;
            let context = result
                .context_overflow_remedy()
                .map(|remedy| FeedContextLimit {
                    withheld: remedy == ContextOverflowRemedy::ResendShorter,
                    remedy,
                });
            let error = error.clone().into_error()?;
            FeedTurnOutcome::Failed {
                kind: error.kind(),
                model_kind: error.model_kind(),
                context,
            }
        }
        DurableTerminalOutcome::Cancelled(_) => {
            let report = terminal.abandonment.clone();
            FeedTurnOutcome::Cancelled {
                cause: report.map_or(FeedCancelCause::Requested, |report| {
                    FeedCancelCause::Abandoned {
                        claim: report.claim(),
                        cause: report.cause(),
                        model_round_completed: report.model_round_completed(),
                        tool_round_completed: report.tool_round_completed(),
                    }
                }),
            }
        }
        DurableTerminalOutcome::RecoveryRequired(_) => FeedTurnOutcome::RecoveryRequired,
    };
    Ok(CommandOperation::RootTerminal(RootTerminal {
        turn_id: terminal.turn_id,
        command_id,
        outcome,
        usage: terminal.usage,
    }))
}

fn integrity(message: &'static str) -> AgentError {
    AgentError::new(AgentErrorKind::Session, message)
}

/// What one operation names for a change-feed call read.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum FeedOperationCall {
    /// A call whose block and result canonical history holds.
    Call(CallId),
    /// A direct effect: its block and result once history holds them, else
    /// the block its operation record's request holds (from preparation
    /// until the result commits).
    Effect {
        /// The call identity.
        call_id: CallId,
        /// The block the request holds.
        requested: Box<ToolCallBlock>,
    },
    /// A process session and its job row, while the ledger retains it.
    Job(Option<JobRow>),
    /// A steer command's text.
    Steer(String),
}

/// Resolves one operation of `checkpoint` to the call it names, or `None`
/// when the ledger holds no such operation or it names no call.
///
/// # Errors
///
/// Returns an integrity failure for a record this build cannot read.
pub fn checkpoint_operation_call(
    checkpoint: &DriverState,
    operation_id: u64,
) -> Result<Option<FeedOperationCall>, AgentError> {
    let ledger = checkpoint.ledger();
    let Some(record) = ledger.operation(operation_id) else {
        return Ok(None);
    };
    operation_call(record, Some(checkpoint))
}

fn operation_call(
    record: &LedgerOperation,
    checkpoint: Option<&DriverState>,
) -> Result<Option<FeedOperationCall>, AgentError> {
    Ok(match record.kind() {
        crate::DurableOperationKind::Effect { call_id, .. } => match decode_effect_call(record) {
            Ok(requested) => Some(FeedOperationCall::Effect {
                call_id: *call_id,
                requested: Box::new(requested.into_call()),
            }),
            Err(_) => Some(FeedOperationCall::Call(*call_id)),
        },
        crate::DurableOperationKind::EffectDecision { call_id, .. } => {
            Some(FeedOperationCall::Call(*call_id))
        }
        crate::DurableOperationKind::ProcessSession { session_id, .. } => {
            Some(FeedOperationCall::Job(checkpoint.and_then(|state| {
                state
                    .jobs()
                    .rows()
                    .iter()
                    .find(|row| row.session_id == *session_id)
                    .cloned()
            })))
        }
        crate::DurableOperationKind::Command { turn_id: Some(_) } => checkpoint
            .and_then(|state| state.ledger().operation_command(record))
            .filter(|command| {
                matches!(
                    command.effect(),
                    DurableActorCommandEffect::SteerQueued { .. }
                )
            })
            .map(|command| steer_text(command.input()))
            .transpose()?
            .map(FeedOperationCall::Steer),
        _ => None,
    })
}

/// The text frame of a canonical steer command (tag, turn, text).
fn steer_text(mut rest: &[u8]) -> Result<String, AgentError> {
    let invalid = || integrity("durable steer command is malformed");
    if command_frame(&mut rest) != Some(b"steer") || command_frame(&mut rest).is_none() {
        return Err(invalid());
    }
    // Text parts are shown verbatim; an image part is named, never decoded.
    let mut shown = Vec::new();
    while !rest.is_empty() {
        let kind = command_frame(&mut rest).ok_or_else(invalid)?;
        let value = command_frame(&mut rest).ok_or_else(invalid)?;
        match kind {
            b"text" => shown.push(
                String::from_utf8(value.to_vec())
                    .map_err(|_| integrity("durable steer command text is not UTF-8"))?,
            ),
            b"image" => {
                command_frame(&mut rest).ok_or_else(invalid)?;
                shown.push(format!("[image: {}]", String::from_utf8_lossy(value)));
            }
            _ => return Err(invalid()),
        }
    }
    Ok(shown.join("\n\n"))
}

/// The authenticated publication checkpoint of a retained completed root.
/// Later history is not the completed turn's conversation authority.
///
/// # Errors
/// Returns an integrity error when the admitted command cannot be decoded.
pub fn checkpoint_completed_terminal_source(
    checkpoint: &DriverState,
    turn_id: TurnId,
) -> Result<Option<CheckpointId>, AgentError> {
    for command in checkpoint.ledger().commands() {
        if command.turn_id() != Some(turn_id)
            || command.disposition() != DurableCommandDisposition::Accepted
            || !matches!(command.effect(), DurableActorCommandEffect::Root)
        {
            continue;
        }
        let id = CommandId::new(command.command_id())
            .map_err(|_| integrity("root command identity is invalid"))?;
        let Ok(terminal) = super::continuation::terminal_record_at_checkpoint(checkpoint, &id)
        else {
            return Ok(None);
        };
        return Ok(
            matches!(terminal.outcome, DurableTerminalOutcome::Completed(_))
                .then_some(terminal.checkpoint_id),
        );
    }
    Ok(None)
}

/// The error a compaction recorded as its failure.
pub(in crate::runtime) fn compaction_failure_error(
    failure: &super::terminal::DurableAgentError,
) -> Result<AgentError, AgentError> {
    let error = failure.clone().into_error()?;
    if error.kind() == AgentErrorKind::OutcomeUnknown {
        return Err(integrity(
            "compaction failure evidence is ambiguous or non-canonical",
        ));
    }
    Ok(error)
}

/// Projects the call phases visible at the requested feed position.
///
/// # Errors
/// Returns an integrity error for inconsistent phase evidence.
pub fn row_operation_call(
    rows: &[crate::internal::rows::CallPhaseRow],
) -> Result<Option<FeedOperationCall>, AgentError> {
    if rows.is_empty() {
        return Ok(None);
    }
    let record = crate::RuntimeOperationLedger::call_from_rows(rows)?;
    operation_call(&record, None)
}

/// Reads an original effect result at a placeholder pass's source when the
/// superseded history has already been pruned.
///
/// # Errors
/// Returns an integrity error if the call and result disagree.
pub fn row_completed_effect(
    rows: &[crate::internal::rows::CallPhaseRow],
    id: CallId,
) -> Result<Option<(ToolCallBlock, plakous_model::ToolResultBlock)>, AgentError> {
    if rows.is_empty() {
        return Ok(None);
    }
    let record = crate::RuntimeOperationLedger::call_from_rows(rows)?;
    // The settlement, through the fold that kept it in history.
    let Some(CallPhase::Settled {
        not_dispatched: false,
        report: CallReport::Effect {
            result: Ok(execution),
            ..
        },
    }) = record.operation().as_call().and_then(|call| {
        call.phases
            .iter()
            .rev()
            .find(|phase| !matches!(phase, CallPhase::Folded(Fold::Kept)))
    })
    else {
        return Ok(None);
    };
    let call = decode_effect_call(&record)?.into_call();
    if call.call_id() != id || execution.result.call_id() != id {
        return Err(integrity("retained effect has a different call identity"));
    }
    Ok(Some((call, execution.result.clone())))
}

/// Projects a closed turn against its exact as-of history.
///
/// # Errors
/// Returns an integrity error for a malformed terminal or the wrong history.
#[allow(
    clippy::type_complexity,
    reason = "the result and its optional abandonment report travel together"
)]
pub fn row_turn_terminal(
    bytes: &[u8],
    state: &Arc<DriverState>,
) -> Result<Option<(crate::TurnResult, Option<crate::AbandonedTurnReport>)>, AgentError> {
    let terminal =
        read_terminal_result_record(bytes).map_err(|_| integrity("invalid turn terminal"))?;
    if matches!(terminal.outcome, DurableTerminalOutcome::Completed(_))
        && terminal.conversation_identity != state.canonical().history().identity()
    {
        return Err(integrity("terminal conversation identity is inconsistent"));
    }
    let result = terminal_turn_result(&terminal, Arc::clone(state))?;
    Ok(Some((result, terminal.abandonment)))
}
