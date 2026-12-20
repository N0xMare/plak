//! Read-only completed root evidence, independent of scripted answer markers.

use plakous::sessions::SessionLocator;
use plakous_agent::internal::{DurableCommandDisposition, DurableOperationKind};
use serde_json::Value;
use std::path::Path;

/// Reads accepted command bindings, their operation states and the working root.
///
/// # Errors
/// Returns read-only store lookup or integrity failures.
pub fn inspect_root_lifecycles(
    database: &Path,
    head: SessionLocator,
) -> Result<(Option<String>, Vec<Value>), plakous_agent::internal::SessionStoreError> {
    use plakous_agent::internal::{RuntimeLifecycle, RuntimeWorkingRoot};
    let state = super::inspect_branch_checkpoint(database, head)?;
    let head_turn = match state.lifecycle() {
        RuntimeLifecycle::Working {
            root: RuntimeWorkingRoot::Turn { turn_id, .. },
            ..
        } => Some(turn_id.to_string()),
        _ => None,
    };
    let ledger = state.ledger();
    let operations = ledger.operations();
    let mut roots = Vec::new();
    for command in ledger.commands() {
        if command.disposition() != DurableCommandDisposition::Accepted {
            continue;
        }
        let Some(turn) = command.turn_id() else {
            continue;
        };
        let Some(operation) = operations.iter().find(|operation| {
            matches!(operation.kind(), DurableOperationKind::Command { turn_id: Some(id) } if *id == turn)
        }) else { continue };
        let state = match operation.newest_phase_name() {
            "dispatched" => {
                let provider = operations.iter().filter(|operation| {
                    matches!(operation.kind(), DurableOperationKind::Provider { root: plakous_model::ModelOperationRoot::Turn(id), .. } if *id == turn)
                }).max_by_key(|operation| operation.operation_id());
                let terminal =
                    match provider.and_then(|provider| provider.newest_evidence_decision()) {
                        Some(decision) => recorded_terminal_decision(decision)?,
                        None => false,
                    };
                if terminal {
                    "saved_terminal"
                } else {
                    "running"
                }
            }
            "prepared" => "running",
            "settled" => "completed",
            "folded" => "finalized",
            _ => "unsupported",
        };
        roots.push(serde_json::json!({"command": command.command_id(), "turn": turn.to_string(), "sequence": command.sequence(), "state": state}));
    }
    Ok((head_turn, roots))
}

/// Whether an attempt's evidence records a decision that ends the turn. Only
/// a round's outcome record carries a decision.
fn recorded_terminal_decision(
    decision: Option<&str>,
) -> Result<bool, plakous_agent::internal::SessionStoreError> {
    match decision {
        Some("Terminal" | "FailTurn") => Ok(true),
        Some(
            "Continue" | "ToolBatch" | "RetryOutputLimit" | "RetryContentFilter" | "OverflowFold",
        ) => Ok(false),
        _ => Err(plakous_agent::internal::SessionStoreError::corrupt()),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn saved_provider_decision_distinguishes_terminal_from_running_rounds()
    -> Result<(), Box<dyn std::error::Error>> {
        for decision in ["Terminal", "FailTurn"] {
            assert!(super::recorded_terminal_decision(Some(decision))?);
        }
        for decision in [
            "Continue",
            "ToolBatch",
            "RetryOutputLimit",
            "RetryContentFilter",
            "OverflowFold",
        ] {
            assert!(!super::recorded_terminal_decision(Some(decision))?);
        }
        // Evidence that is not a round's outcome record names no decision.
        assert!(super::recorded_terminal_decision(None).is_err());
        assert!(super::recorded_terminal_decision(Some("unknown")).is_err());
        Ok(())
    }
}
