//! A permanently refused cut: a command operation crosses its accepted root.

use plakous::model::{CheckpointId, Digest, ModelOperationRoot, TurnId};
use plakous::sessions::SessionLocator;
use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{CommandRow, Commit, RowDelta, RowStore};
use plakous_agent::internal::{CommandId, DriverState, FeedHeadKind};
use std::{error::Error, path::Path};
use uuid::Uuid;

/// A command receipt in the store's encoding and field order.
#[derive(serde::Serialize)]
struct Receipt {
    command_id: &'static str,
    sequence: u64,
    turn_id: TurnId,
    binding: Digest,
    kind: &'static str,
    input: serde_json::Value,
    effect: &'static str,
    rejection: Option<()>,
}

/// Seeds a command operation whose turn does not match its accepted root
/// command.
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
    // A root receipt for a new turn, reusing the last receipt's binding and
    // input.
    let input = serde_json::to_value(accepted)?["input"].clone();
    let receipt = Receipt {
        command_id: "crossed-root-fixture",
        sequence: accepted.sequence() + 1,
        turn_id,
        binding: accepted.binding(),
        kind: "Start",
        input,
        effect: "Root",
        rejection: None,
    };
    // Deliberately bypass the driver's pairing check, not the store's CAS:
    // the admitted operation names another turn than its receipt. The body
    // is written in the record's field order so only the crossing is wrong.
    let id = CommandId::new(receipt.command_id)?;
    let receipt = serde_json::to_string(&receipt)?;
    let crossed_turn = serde_json::to_string(&TurnId::try_from(Uuid::new_v4())?)?;
    let record = format!(
        r#"{{"Command":{{"receipt":{receipt},"operation":{{"op":{operation_id},"turn":{crossed_turn},"phases":["Prepared","Dispatched"]}},"retired_attempts":0}}}}"#
    )
    .into_bytes();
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
