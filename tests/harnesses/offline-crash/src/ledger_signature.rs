//! Content-free, read-only ledger facts and scripted provider responses for the real-binary crash sweep.
use futures_util::FutureExt;
use plakous::sessions::SessionLocator;
use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{OpenedRows, RowStore};
use plakous_agent::internal::{DriverState, DurableOperationKind as Kind, SessionStoreError};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;

#[path = "root_terminal_answers.rs"]
mod root_terminal_answers;

pub use root_terminal_answers::inspect_root_lifecycles;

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
                Kind::ProcessSession { .. } => "process_session",
                Kind::Compaction { .. } => "compaction",
            };
            let state = op.newest_phase_name();
            let answer_marker = matches!(state, "settled" | "folded")
                && op.settled_response().is_some_and(|response| {
                    serde_json::to_vec(response)
                        .is_ok_and(|bytes| root_answer_marker(op.kind(), &bytes, answer))
                });
            LedgerFact {
                operation: op.operation_id(),
                kind,
                state,
                answer_marker,
            }
        })
        .collect()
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
