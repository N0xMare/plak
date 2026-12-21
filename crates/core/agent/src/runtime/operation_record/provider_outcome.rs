//! The provider outcome record (spec 01 §5.5): what one round's provider
//! attempt returned and what the driver decided on it, written as that
//! attempt's terminal evidence.

use crate::runtime::observation::budget::ObservationBudget;
use crate::runtime::terminal::DurableAgentError;
use crate::runtime::{ContextOverflowRemedy, OperationId};
use plakous_model::{
    ConversationItem, Digest, EntryId, ModelOperationRoot, ModelResponse, ModelResponseMetadata,
    Usage,
};

use super::typed::{LedgerOperation, Operation};

/// Per-root-turn guard state; the only authority for each guard, live and
/// restored. Frames carry the same value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each per-turn guard is spent independently and persists separately"
)]
pub(in crate::runtime) struct TurnBudgets {
    pub(in crate::runtime) output_limit_retry_taken: bool,
    pub(in crate::runtime) content_filter_retry_spent: bool,
    pub(in crate::runtime) overflow_recovery_taken: bool,
    pub(in crate::runtime) paid_fold_spent: bool,
    pub(in crate::runtime) pressure_fold_spent: bool,
    /// Rounds admitted so far, the wrap-up round included.
    pub(in crate::runtime) model_rounds: u64,
}

impl TurnBudgets {
    pub(in crate::runtime) fn over_round_cap(&self, max_model_rounds: usize) -> bool {
        u64::try_from(max_model_rounds).is_ok_and(|max| self.model_rounds > max)
    }
}

/// What the attempt itself returned.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[allow(
    clippy::large_enum_variant,
    reason = "the canonical record keeps the complete typed response without an indirection"
)]
pub(in crate::runtime) enum ProviderAttemptResult {
    Response(ModelResponse),
    Failure(DurableAgentError),
}

/// The closed set of decisions a round's provider attempt can carry.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime) enum RoundDecision {
    Terminal,
    FailTurn(FailTurnShape),
    Continue,
    #[serde(rename = "ToolBatchWithBudget")]
    ToolBatch(ObservationBudget),
    #[serde(rename = "ToolBatch")]
    Epoch43ToolBatch,
    RetryOutputLimit,
    RetryContentFilter,
    OverflowFold,
}

impl RoundDecision {
    pub(in crate::runtime) fn tool_batch_budget(&self) -> Option<ObservationBudget> {
        match self {
            Self::ToolBatch(budget) => Some(*budget),
            // Epoch 43 recorded no starting allowance. Only those batches
            // retain the previous recovery rule until the next format cut.
            Self::Epoch43ToolBatch => Some(ObservationBudget::default()),
            _ => None,
        }
    }

    /// The decision's stored variant name.
    pub(in crate::runtime) const fn name(&self) -> &'static str {
        match self {
            Self::Terminal => "Terminal",
            Self::FailTurn(_) => "FailTurn",
            Self::Continue => "Continue",
            Self::ToolBatch(_) | Self::Epoch43ToolBatch => "ToolBatch",
            Self::RetryOutputLimit => "RetryOutputLimit",
            Self::RetryContentFilter => "RetryContentFilter",
            Self::OverflowFold => "OverflowFold",
        }
    }
}

/// The terminal a `FailTurn` decision committed the turn to, so the
/// consequence needs no measurement or classification of its own.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct FailTurnShape {
    pub(in crate::runtime) failure: DurableAgentError,
    /// The turn's own prompt is replaced by the withheld-prompt note.
    pub(in crate::runtime) prompt_withheld: bool,
    pub(in crate::runtime) remedy: Option<DecidedRemedy>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime) enum DecidedRemedy {
    ResendShorter,
    Compact,
    ClearOrFork,
}

impl From<ContextOverflowRemedy> for DecidedRemedy {
    fn from(value: ContextOverflowRemedy) -> Self {
        match value {
            ContextOverflowRemedy::ResendShorter => Self::ResendShorter,
            ContextOverflowRemedy::Compact => Self::Compact,
            ContextOverflowRemedy::ClearOrFork => Self::ClearOrFork,
        }
    }
}

impl From<DecidedRemedy> for ContextOverflowRemedy {
    fn from(value: DecidedRemedy) -> Self {
        match value {
            DecidedRemedy::ResendShorter => Self::ResendShorter,
            DecidedRemedy::Compact => Self::Compact,
            DecidedRemedy::ClearOrFork => Self::ClearOrFork,
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct ProviderOutcome {
    pub(in crate::runtime) result: ProviderAttemptResult,
    /// Exactly what the attempt observed: a failed attempt keeps the partial
    /// usage its stream reported; `None` is never filled in.
    pub(in crate::runtime) usage: Option<Usage>,
    pub(in crate::runtime) decision: RoundDecision,
    /// The budgets in force after `decision`.
    pub(in crate::runtime) budgets: TurnBudgets,
    /// Accepted steers pending when the decision was taken, in acceptance order.
    pub(in crate::runtime) steering: Vec<OperationId>,
}

impl ProviderOutcome {
    /// Whether the decision is one the driver can take on this result: a
    /// terminal answer, continuation or tool batch on a response, and a retry
    /// or fold on a failure. `Terminal` requires no pending steering; a
    /// `FailTurn` (a round cap or wrap-up failure) may settle steers unapplied.
    pub(super) fn coherent(&self) -> bool {
        let response = matches!(self.result, ProviderAttemptResult::Response(_));
        match self.decision {
            RoundDecision::Terminal => response && self.steering.is_empty(),
            RoundDecision::Continue
            | RoundDecision::ToolBatch(_)
            | RoundDecision::Epoch43ToolBatch => response,
            RoundDecision::RetryOutputLimit
            | RoundDecision::RetryContentFilter
            | RoundDecision::OverflowFold => !response,
            RoundDecision::FailTurn(_) => true,
        }
    }

    pub(in crate::runtime) const fn response(&self) -> Option<&ModelResponse> {
        match &self.result {
            ProviderAttemptResult::Response(response) => Some(response),
            ProviderAttemptResult::Failure(_) => None,
        }
    }

    #[cfg(test)]
    pub(in crate::runtime) const fn failure(&self) -> Option<&DurableAgentError> {
        match &self.result {
            ProviderAttemptResult::Response(_) => None,
            ProviderAttemptResult::Failure(error) => Some(error),
        }
    }
}

/// The outcome record a round provider operation's current phase carries,
/// if any. Compaction attempts are compaction records and carry none, and
/// an abandonment hides an earlier reported outcome.
pub(in crate::runtime) fn provider_outcome(record: &LedgerOperation) -> Option<ProviderOutcome> {
    record
        .operation()
        .as_attempt()
        .filter(|attempt| matches!(attempt.root, ModelOperationRoot::Turn(_)))
        .and_then(super::typed::AttemptOp::outcome)
        .cloned()
}

/// The commit-valid response a round provider operation's current state
/// records, for readers that only ask whether there is one.
pub(in crate::runtime) fn recorded_provider_response(
    record: &LedgerOperation,
) -> Option<&ModelResponse> {
    record
        .operation()
        .as_attempt()
        .filter(|attempt| matches!(attempt.root, ModelOperationRoot::Turn(_)))
        .and_then(super::typed::AttemptOp::outcome)
        .and_then(ProviderOutcome::response)
}

/// What continuation provenance reads from a recorded response, kept
/// without the response's content.
pub(crate) struct ResponseProvenance {
    pub(in crate::runtime) output_ids: Vec<EntryId>,
    pub(in crate::runtime) plan_digest: Digest,
    pub(in crate::runtime) metadata: ModelResponseMetadata,
    pub(in crate::runtime) response_id: Option<String>,
}

impl ResponseProvenance {
    /// The provenance of [`recorded_provider_response`].
    pub(in crate::runtime) fn of_operation(operation: &Operation) -> Option<Self> {
        let response = operation
            .as_attempt()
            .filter(|attempt| matches!(attempt.root, ModelOperationRoot::Turn(_)))
            .and_then(super::typed::AttemptOp::outcome)
            .and_then(ProviderOutcome::response)?;
        Some(Self {
            output_ids: response.output().iter().map(ConversationItem::id).collect(),
            plan_digest: response.plan_digest(),
            metadata: response.metadata().clone(),
            response_id: response.response_id().map(str::to_owned),
        })
    }
}

/// Synthetic outcome records for ledgers built by tests.
#[cfg(test)]
pub(in crate::runtime) mod test_support {
    use super::{
        FailTurnShape, ProviderAttemptResult, ProviderOutcome, RoundDecision, TurnBudgets,
    };
    use crate::AgentError;
    use crate::runtime::terminal::DurableAgentError;
    use plakous_model::ModelResponse;

    /// The record the live driver writes for a final answer or a failure
    /// that ends the turn, with no usage, budgets or steering.
    pub(in crate::runtime) fn outcome_record(
        attempt: Result<&ModelResponse, &AgentError>,
    ) -> Result<ProviderOutcome, AgentError> {
        // What the live driver records for such a fixture round: a round
        // that asks the harness for tools is a tool batch, any other answer
        // is terminal.
        let asks_for_tools = |response: &ModelResponse| {
            response
                .output()
                .iter()
                .flat_map(plakous_model::ConversationItem::blocks)
                .any(|block| {
                    matches!(block, plakous_model::ContentBlock::ToolCall(call)
                        if matches!(call.owner(), plakous_model::ToolExecutionOwner::Local
                            | plakous_model::ToolExecutionOwner::Mcp { .. })
                        && matches!(call.state(), plakous_model::ToolCallState::Requested
                            | plakous_model::ToolCallState::Pending))
                })
        };
        let usage = attempt.as_ref().ok().and_then(|response| response.usage());
        let (result, decision) = match attempt {
            Ok(response) => (
                ProviderAttemptResult::Response(response.clone()),
                if asks_for_tools(response) {
                    RoundDecision::ToolBatch(super::ObservationBudget::new(8192, None))
                } else {
                    RoundDecision::Terminal
                },
            ),
            Err(error) => (
                ProviderAttemptResult::Failure(DurableAgentError::from_error(error)?),
                RoundDecision::FailTurn(FailTurnShape {
                    failure: DurableAgentError::from_error(error)?,
                    prompt_withheld: false,
                    remedy: None,
                }),
            ),
        };
        Ok(ProviderOutcome {
            result,
            usage,
            decision,
            budgets: TurnBudgets::default(),
            steering: Vec::new(),
        })
    }

    /// `outcome` recording `response` instead.
    pub(in crate::runtime) fn with_response(
        mut outcome: ProviderOutcome,
        response: ModelResponse,
    ) -> ProviderOutcome {
        outcome.usage = response.usage();
        outcome.result = ProviderAttemptResult::Response(response);
        outcome
    }
}

#[cfg(test)]
mod tests;
