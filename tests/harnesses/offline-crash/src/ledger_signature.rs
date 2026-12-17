//! Content-free, read-only ledger facts and scripted provider responses for the real-binary crash sweep.
use futures_util::FutureExt;
use plakous::sessions::SessionLocator;
use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{OpenedRows, RowStore};
use plakous_agent::internal::{
    DriverState, DurableOperationKind as Kind, DurableOperationState as State, SessionStoreError,
};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;

#[path = "root_terminal_answers.rs"]
mod root_terminal_answers;
pub use root_terminal_answers::{inspect_completed_root_answers, inspect_root_lifecycles};

// Opening a row store takes the writer lock and advances its generation. Read
// a single SQLite snapshot (including committed WAL frames), then run the real
// row decoder on that private copy, never on the fixture owner's store.
fn inspect_rows(database: &Path, branch: SessionLocator) -> Result<OpenedRows, SessionStoreError> {
    let dir = tempfile::tempdir().map_err(|_| SessionStoreError::BackendUnavailable)?;
    // VACUUM INTO otherwise creates the file with the process umask.
    let snapshot = tempfile::NamedTempFile::new_in(dir.path())
        .map_err(|_| SessionStoreError::BackendUnavailable)?;
    let copy = snapshot.path();
    let reader = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| SessionStoreError::BackendUnavailable)?;
    reader
        .execute(
            "VACUUM INTO ?1",
            [copy.to_str().ok_or(SessionStoreError::BackendUnavailable)?],
        )
        .map_err(|_| SessionStoreError::BackendUnavailable)?;
    let store = SqliteRowStore::open(copy, MemoryStoreLimits::default())?;
    // The native backend performs this transaction synchronously.
    let rows = store
        .open(branch.session_id())
        .now_or_never()
        .ok_or(SessionStoreError::BackendUnavailable)??;
    if rows.session.branch != branch.branch_id() {
        return Err(SessionStoreError::NotFound);
    }
    Ok(rows)
}

/// Reads the current checkpoint of a fixture branch without claiming ownership.
///
/// # Errors
/// Returns read-only store lookup and integrity failures.
pub fn inspect_branch_checkpoint(
    database: &Path,
    branch: SessionLocator,
) -> Result<Arc<DriverState>, SessionStoreError> {
    let rows = inspect_rows(database, branch)?;
    DriverState::from_rows(&rows)
        .map(Arc::new)
        .map_err(|_| SessionStoreError::corrupt())
}

/// The committed compaction strategy and number of protected trailing segments.
///
/// # Errors
/// Returns read-only store lookup and integrity failures.
pub fn inspect_compaction_strategy(
    database: &Path,
    head: SessionLocator,
) -> Result<Option<(String, u32)>, SessionStoreError> {
    Ok(inspect_branch_checkpoint(database, head)?
        .canonical()
        .context()
        .compaction_provenance()
        .map(|provenance| {
            (
                format!("{:?}", provenance.strategy()),
                provenance.trailing_segment_count(),
            )
        }))
}

/// Reads only `UserInput` steering text from the canonical history of a fixture.
///
/// # Errors
/// Returns read-only store lookup and integrity failures.
pub fn inspect_steering_text(
    database: &Path,
    head: SessionLocator,
) -> Result<Vec<String>, SessionStoreError> {
    Ok(inspect_branch_checkpoint(database, head)?
        .canonical()
        .history()
        .segments()
        .iter()
        .filter(|segment| segment.kind() == plakous_model::HistorySegmentKind::Steering)
        .flat_map(plakous_model::HistorySegment::items)
        .filter(|item| {
            item.actor() == plakous_model::Actor::User
                && item.provenance() == plakous_model::Provenance::UserInput
        })
        .flat_map(plakous_model::ConversationItem::blocks)
        .filter_map(|block| match block {
            plakous_model::ContentBlock::Text(text) => Some(text.text().to_owned()),
            _ => None,
        })
        .collect())
}

/// Reads fixture process-notice identities from canonical instruction history.
/// Host job snapshots are observational and are not notice receipts.
///
/// # Errors
/// Returns the store's typed schema, integrity or lookup error.
pub fn inspect_process_notices(
    database: &Path,
    head: SessionLocator,
) -> Result<Vec<u32>, SessionStoreError> {
    Ok(inspect_branch_checkpoint(database, head)?
        .canonical()
        .history()
        .segments()
        .iter()
        .flat_map(plakous_model::HistorySegment::items)
        .filter(|item| {
            item.actor() == plakous::model::Actor::User
                && item.provenance() == plakous::model::Provenance::Instruction
        })
        .flat_map(plakous::model::ConversationItem::blocks)
        .filter_map(|block| match block {
            plakous::model::ContentBlock::Text(text) => Some(text.text()),
            _ => None,
        })
        .flat_map(|text| text.split("<process_notice id=\"p").skip(1))
        .filter_map(|text| text.split_once('"')?.0.parse().ok())
        .collect())
}

/// Content-free durable process rows, without commands, output or process ids.
#[derive(Debug, Serialize)]
pub struct JobFact {
    /// Session-local job number.
    pub number: u32,
    /// Allocation-local generation of the process service that promoted it.
    pub owner_generation: u64,
    /// Exact terminal evidence is present, rather than an unknown live process.
    pub terminal: bool,
    /// Exact terminal evidence attributes the stop to the user.
    pub user_stop: bool,
}

/// Reads durable unconsumed job notices without opening a writable store.
///
/// # Errors
/// Returns the store's typed schema, integrity or lookup error.
pub fn inspect_jobs(
    database: &Path,
    head: SessionLocator,
) -> Result<Vec<JobFact>, SessionStoreError> {
    Ok(inspect_branch_checkpoint(database, head)?
        .jobs()
        .rows()
        .iter()
        .map(|job| JobFact {
            number: job.number,
            owner_generation: job.owner_generation.get(),
            terminal: job.terminal.is_some(),
            user_stop: job.terminal.as_ref().is_some_and(|terminal| {
                terminal.stopper == Some(plakous::tools::JobStopReason::User)
            }),
        })
        .collect())
}

/// Reads the exact promoted provider state without opening a writable store.
///
/// # Errors
/// Returns the store's typed schema, integrity or lookup error.
pub fn inspect_family_artifact(
    database: &Path,
    head: SessionLocator,
) -> Result<Option<plakous_model::ProviderState>, SessionStoreError> {
    Ok(inspect_branch_checkpoint(database, head)?
        .provider_state()
        .cloned())
}

/// One decoded operation's identity, class and latest durable state.
#[derive(Debug, PartialEq, Serialize)]
pub struct LedgerFact {
    /// Stable operation ordinal within the ledger.
    pub operation: u64,
    /// Closed operation kind, without request contents or private identities.
    pub kind: &'static str,
    /// Closed latest transition, without evidence contents.
    pub state: &'static str,
    /// The fixture answer marker occurs in this settled operation's evidence.
    pub answer_marker: bool,
}

/// Reads retirement twins' operation facts and tagged retired-attempt count.
/// Decoding the command receipt checks its root binding before we normalize
/// the independently minted turn id to zero for comparison.
///
/// # Errors
/// Returns typed store/schema errors or malformed operation rows.
pub fn inspect_retirement_twin(
    database: &Path,
    head: SessionLocator,
) -> Result<(Vec<LedgerFact>, Vec<u8>), SessionStoreError> {
    let rows = inspect_rows(database, head)?;
    let state = DriverState::from_rows(&rows).map_err(|_| SessionStoreError::corrupt())?;
    let mut counter = vec![0];
    for row in rows.commands {
        let record: serde_json::Value =
            serde_json::from_slice(&row.record).map_err(|_| SessionStoreError::corrupt())?;
        let Some(command) = record.get("Command") else {
            continue;
        };
        let count = command["retired"]
            .as_u64()
            .ok_or_else(SessionStoreError::corrupt)?;
        if count != 0 {
            counter[0] = 1;
            counter.extend_from_slice(&[0; 16]);
            counter.extend_from_slice(&count.to_be_bytes());
        }
    }
    Ok((ledger_facts(state.ledger(), ""), counter))
}

/// Retirement witnesses read from one immutable checkpoint, even with a live owner.
pub struct LiveFrontierFacts {
    /// Content-free operations at that checkpoint.
    pub ledger: Vec<LedgerFact>,
    /// Whether the checkpoint has a working root.
    pub working: bool,
    /// Whether at least one promoted process has no terminal yet.
    pub live_process: bool,
}

/// Reads the live branch once without racing separate exact-head inspections.
///
/// # Errors
/// Returns the store's typed schema, integrity or lookup error.
pub fn inspect_live_frontier(
    database: &Path,
    head: SessionLocator,
) -> Result<LiveFrontierFacts, SessionStoreError> {
    let state = inspect_branch_checkpoint(database, head)?;
    Ok(LiveFrontierFacts {
        ledger: ledger_facts(state.ledger(), ""),
        working: state.open_root().is_some(),
        live_process: state.jobs().rows().iter().any(|job| job.terminal.is_none()),
    })
}

/// Decodes the authoritative head through agent internals without writable open.
///
/// # Errors
/// Returns the store's typed schema, integrity or lookup error.
pub fn inspect_ledger(
    database: &Path,
    head: SessionLocator,
    answer: &str,
) -> Result<Vec<LedgerFact>, SessionStoreError> {
    let state = inspect_branch_checkpoint(database, head)?;
    Ok(ledger_facts(state.ledger(), answer))
}

fn ledger_facts(
    ledger: &plakous_agent::internal::RuntimeOperationLedger,
    answer: &str,
) -> Vec<LedgerFact> {
    ledger
        .operations()
        .iter()
        .map(|op| {
            let kind = match op.kind() {
                Kind::Command { .. } => "command",
                Kind::Provider { .. } => "provider",
                Kind::EffectDecision { .. } => "effect_decision",
                Kind::Effect { .. } => "effect",
                Kind::ToolBatchContinuation { .. } => "tool_batch",
                Kind::ServerPauseContinuation { .. } => "server_pause",
                Kind::CompositionEvaluation { .. } => "composition_evaluation",
                Kind::CompositionContinuation { .. } => "composition_continuation",
                Kind::CompositionChild { .. } => "composition_child",
                Kind::ProcessSession { .. } => "process_session",
                Kind::Commit { .. } => "commit",
                Kind::Compaction { .. } => "compaction",
            };
            let state = match op.state() {
                State::Prepared => "prepared",
                State::DecisionRequired(_) => "decision_required",
                State::ContinuationRequired(_) => "continuation_required",
                State::Claimed(_) => "claimed",
                State::Dispatched => "dispatched",
                State::LocatorBound(_) => "locator_bound",
                State::Completed(_) => "completed",
                State::ProvenNotDispatched(_) => "proven_not_dispatched",
                State::OutcomeUnknown(_) => "outcome_unknown",
                State::Finalized(_) => "finalized",
            };
            let answer_marker = match op.state() {
                State::Completed(evidence) | State::Finalized(evidence) => {
                    root_answer_marker(op.kind(), evidence.bytes(), answer)
                }
                _ => false,
            };
            LedgerFact {
                operation: op.operation_id(),
                kind,
                state,
                answer_marker,
            }
        })
        .collect()
}

/// Content-free ownership evidence retained alongside a crash finding.
#[derive(Debug, PartialEq, Serialize)]
pub struct ProviderOwnerFact {
    /// Closed operation kind.
    pub kind: &'static str,
    /// Stable ledger ordinal.
    pub operation: u64,
    /// The provider's turn or session-workflow owner.
    pub owner: plakous::model::ModelOperationRoot,
    /// The answer marker occurs in this provider's committed evidence.
    pub text_marker: bool,
}

/// Reads every provider's owner and committed marker without opening a writer.
///
/// # Errors
/// Returns typed store lookup or integrity failures.
pub fn inspect_provider_owners(
    database: &Path,
    head: SessionLocator,
    answer: &str,
) -> Result<Vec<ProviderOwnerFact>, SessionStoreError> {
    Ok(inspect_branch_checkpoint(database, head)?
        .ledger()
        .operations()
        .iter()
        .filter_map(|op| {
            let Kind::Provider { root, .. } = op.kind() else {
                return None;
            };
            let text_marker = match op.state() {
                State::Completed(evidence) | State::Finalized(evidence) => evidence
                    .bytes()
                    .windows(answer.len())
                    .any(|window| window == answer.as_bytes()),
                _ => false,
            };
            Some(ProviderOwnerFact {
                kind: "provider",
                operation: op.operation_id(),
                owner: *root,
                text_marker,
            })
        })
        .collect())
}

/// Reads durable provider decisions for live-fact pilot assertions.
///
/// # Errors
/// Returns typed store or evidence-integrity failures, without opening a writer.
pub fn inspect_provider_decisions(
    database: &Path,
    head: SessionLocator,
) -> Result<Vec<String>, SessionStoreError> {
    let state = inspect_branch_checkpoint(database, head)?;
    let mut decisions = Vec::new();
    for op in state.ledger().operations() {
        if !matches!(op.kind(), Kind::Provider { .. }) {
            continue;
        }
        let (State::Completed(evidence) | State::Finalized(evidence)) = op.state() else {
            continue;
        };
        let (tag, value): (String, serde_json::Value) =
            serde_json::from_slice(evidence.bytes()).map_err(|_| SessionStoreError::corrupt())?;
        if tag == "provider-outcome-v2" {
            decisions.push(
                value
                    .get("decision")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(SessionStoreError::corrupt)?
                    .to_owned(),
            );
        }
    }
    Ok(decisions)
}

/// Reads committed scripted provider responses for live-fact pilot assertions.
///
/// # Errors
/// Returns typed store or evidence-integrity failures without opening a writer.
pub fn inspect_provider_responses(
    database: &Path,
    head: SessionLocator,
) -> Result<Vec<plakous::model::ModelResponse>, SessionStoreError> {
    let state = inspect_branch_checkpoint(database, head)?;
    let mut responses = Vec::new();
    for op in state.ledger().operations() {
        if !matches!(op.kind(), Kind::Provider { .. }) {
            continue;
        }
        let (State::Completed(evidence) | State::Finalized(evidence)) = op.state() else {
            continue;
        };
        let (tag, mut value): (String, serde_json::Value) =
            serde_json::from_slice(evidence.bytes()).map_err(|_| SessionStoreError::corrupt())?;
        // A round attempt's provider-outcome-v2 record carries its response
        // under `result`; a compaction attempt keeps its own evidence.
        let response = match tag.as_str() {
            "provider-outcome-v2" => value
                .get_mut("result")
                .and_then(|result| result.get_mut("Response"))
                .map(serde_json::Value::take),
            "completed" => Some(value),
            _ => None,
        };
        if let Some(response) = response {
            responses
                .push(serde_json::from_value(response).map_err(|_| SessionStoreError::corrupt())?);
        }
    }
    Ok(responses)
}

fn root_answer_marker(kind: &Kind, evidence: &[u8], answer: &str) -> bool {
    matches!(
        kind,
        Kind::Provider {
            root: plakous::model::ModelOperationRoot::Turn(_),
            ..
        }
    ) && !answer.is_empty()
        && evidence
            .windows(answer.len())
            .any(|window| window == answer.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_workflow_markers_are_not_durable_root_answers()
    -> Result<(), Box<dyn std::error::Error>> {
        use plakous::model::{AttemptId, ModelOperationRoot, SessionWorkflowRootId, TurnId};
        let turn: TurnId = "00000000-0000-0000-0000-000000000001".parse()?;
        let attempt: AttemptId = "00000000-0000-0000-0000-000000000002".parse()?;
        let workflow = SessionWorkflowRootId::new([3; 32])?;
        let root = Kind::Provider {
            root: ModelOperationRoot::Turn(turn),
            attempt_id: attempt,
        };
        let summary = Kind::Provider {
            root: ModelOperationRoot::SessionWorkflow(workflow),
            attempt_id: attempt,
        };
        assert!(root_answer_marker(&root, b"fixture answer", "answer"));
        assert!(!root_answer_marker(&summary, b"fixture answer", "answer"));
        assert!(!root_answer_marker(
            &Kind::Command {
                turn_id: Some(turn)
            },
            b"fixture answer",
            "answer"
        ));
        assert!(!root_answer_marker(&root, b"fixture answer", ""));
        Ok(())
    }
}
