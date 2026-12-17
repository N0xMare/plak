//! A permanently refused cut: operation request bytes cross the accepted root.

use plakous::model::{CheckpointId, Digest, DigestDomain, ModelOperationRoot, TurnId};
use plakous::sessions::SessionLocator;
use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{CommandRow, Commit, RowDelta, RowStore};
use plakous_agent::internal::{
    CommandId, DriverState, DurableCommandDisposition, DurableCommandRecord, DurableOperationKind,
    DurableOperationRecord, DurableOperationState, DurableOperationTransition, FeedHeadKind,
    ReconstructiveComponent, RuntimeComponentKind,
};
use std::{error::Error, path::Path};
use uuid::Uuid;

/// Seeds an operation whose request does not match its accepted root command.
///
/// # Errors
/// Returns fixture construction or durable commit failures.
pub async fn seed_crossed_root(
    database: &Path,
    source: SessionLocator,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let store = SqliteRowStore::open(database, MemoryStoreLimits::default())?;
    let loaded = store.open(source.session_id()).await?;
    if loaded.session.branch != source.branch_id()
        || loaded.session.head.checkpoint != source.checkpoint_id()
    {
        return Err("stale crossed-root source".into());
    }
    let prior = DriverState::from_rows(&loaded)?;
    let accepted = prior
        .ledger()
        .commands()
        .into_iter()
        .last()
        .ok_or("accepted command")?;
    let turn_id = TurnId::try_from(Uuid::new_v4())?;
    let operation_id = prior.ledger().next_op();
    let command = DurableCommandRecord::new(
        "crossed-root-fixture",
        accepted.sequence() + 1,
        Some(turn_id),
        Digest::sha256(DigestDomain::Blob, 1, &[b"crossed-root-input"])?,
        ReconstructiveComponent::new(
            RuntimeComponentKind::Command,
            1,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "canonical_input": b"crossed-root-input".as_slice(),
                "effect": "Root",
                "rejection": null,
            }))?,
        )?,
        DurableCommandDisposition::Accepted,
        None,
    )?;
    let crossed = DurableOperationRecord::new(
        operation_id,
        DurableOperationKind::Command {
            turn_id: Some(turn_id),
        },
        ReconstructiveComponent::new(
            RuntimeComponentKind::Operation,
            1,
            b"crossed accepted root request".as_slice(),
        )?,
        vec![
            DurableOperationTransition::new(
                source.checkpoint_id(),
                DurableOperationState::Prepared,
            ),
            DurableOperationTransition::new(
                CheckpointId::try_from(Uuid::new_v4())?,
                DurableOperationState::Dispatched,
            ),
        ],
    )?;
    // Deliberately bypass the driver's pairing check, not the store's CAS.
    let id = CommandId::new(command.command_id())?;
    let record = serde_json::to_vec(&serde_json::json!({
        "Command": { "receipt": command, "operation": crossed, "retired": 0 }
    }))?;
    store
        .commit(Commit {
            session: source.session_id(),
            expected: loaded.session.head,
            id: CheckpointId::try_from(Uuid::new_v4())?,
            head_kind: FeedHeadKind::Working,
            next_op: operation_id
                .checked_add(1)
                .ok_or("operation id exhausted")?,
            rows: vec![
                RowDelta::AdmitRoot {
                    root: ModelOperationRoot::Turn(turn_id),
                    command: id.clone(),
                },
                RowDelta::Command(CommandRow {
                    command: id.as_str().to_owned(),
                    op: Some(operation_id),
                    record,
                }),
            ],
            facts: Vec::new(),
        })
        .await?;
    Ok(())
}
