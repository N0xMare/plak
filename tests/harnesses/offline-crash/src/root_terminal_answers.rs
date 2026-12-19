//! Read-only completed root evidence, independent of scripted answer markers.

use plakous::sessions::SessionLocator;
use plakous_agent::internal::{DurableCommandDisposition, DurableOperationKind};
use plakous_model::ModelResponse;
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

/// Reads completed root command identities and their final visible answer.
/// Intermediate provider rounds and compaction summaries are not terminals.
///
/// # Errors
/// Returns read-only store failures or malformed completed-terminal evidence.
pub fn inspect_completed_root_answers(
    database: &Path,
    head: SessionLocator,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    let state = super::inspect_branch_checkpoint(database, head)?;
    let ledger = state.ledger();
    let mut answers = Vec::new();
    for operation in ledger.operations() {
        let DurableOperationKind::Command {
            turn_id: Some(turn),
        } = operation.kind()
        else {
            continue;
        };
        let Some((command, operation_id, terminal_turn, response)) = operation.completed_terminal()
        else {
            continue;
        };
        if operation_id != operation.operation_id()
            || terminal_turn != *turn
            || !ledger.commands().into_iter().any(|record| {
                record.command_id() == command
                    && record.turn_id() == Some(*turn)
                    && record.disposition() == DurableCommandDisposition::Accepted
            })
        {
            return Err("completed terminal lost its exact root command binding".into());
        }
        answers.push((command.to_owned(), joined_assistant_text(response)));
    }
    Ok(answers)
}

fn joined_assistant_text(response: &ModelResponse) -> String {
    joined_text_blocks(
        response
            .output()
            .iter()
            .flat_map(plakous_model::ConversationItem::blocks)
            .filter_map(|block| {
                if let plakous_model::ContentBlock::Text(text) = block {
                    Some(text.text())
                } else {
                    None
                }
            }),
    )
}

fn joined_text_blocks<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for text in texts {
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str("\n\n");
        }
        out.push_str(text);
    }
    out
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

    #[test]
    fn a2_completed_root_answer_joins_nonempty_text_blocks_with_blank_lines()
    -> Result<(), Box<dyn std::error::Error>> {
        use plakous_model::{
            Actor, ContentBlock, ConversationItem, Digest, DigestDomain, EntryId, FinishDetails,
            FinishReason, Provenance, TextBlock,
        };
        let response = plakous_model::ModelResponse::new(
            vec![ConversationItem::new(
                EntryId::try_from(uuid::Uuid::from_u128(0xA2_333))?,
                Actor::Assistant,
                ["first", "second"]
                    .into_iter()
                    .map(|text| TextBlock::new(text, None).map(ContentBlock::Text))
                    .collect::<Result<Vec<_>, _>>()?,
                Provenance::ModelOutput,
            )?],
            FinishDetails::new(FinishReason::Stop, None),
            None,
            None,
            Digest::sha256(DigestDomain::RequestPlan, 1, &[b"test"])?,
        );
        assert_eq!(super::joined_assistant_text(&response), "first\n\nsecond");
        assert_eq!(
            super::joined_text_blocks(["first", "", "second", ""]),
            "first\n\nsecond"
        );
        Ok(())
    }
}
