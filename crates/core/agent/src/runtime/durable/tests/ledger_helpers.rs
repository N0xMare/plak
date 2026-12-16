#[cfg(feature = "test-hooks")]
use super::AtomicUsize;
use super::{
    AtomicBool, ContentBlock, ConversationItem, DurableOperationState, FrozenToolRegistry,
    Ordering, TestResult, ToolRegistryBuilder, TurnResult,
};

pub(super) async fn wait_for_scheduler_fact(fact: &AtomicBool) {
    while !fact.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
}

#[cfg(feature = "test-hooks")]
pub(super) async fn wait_for_scheduler_count(count: &AtomicUsize, expected: usize) {
    while count.load(Ordering::Acquire) < expected {
        tokio::task::yield_now().await;
    }
}

pub(super) fn durable_state_name(state: &DurableOperationState) -> &'static str {
    match state {
        DurableOperationState::Prepared => "Prepared",
        DurableOperationState::DecisionRequired(_) => "DecisionRequired",
        DurableOperationState::ContinuationRequired(_) => "ContinuationRequired",
        DurableOperationState::Claimed(_) => "Claimed",
        DurableOperationState::Dispatched => "Dispatched",
        DurableOperationState::LocatorBound(_) => "LocatorBound",
        DurableOperationState::Completed(_) => "Completed",
        DurableOperationState::ProvenNotDispatched(_) => "ProvenNotDispatched",
        DurableOperationState::OutcomeUnknown(_) => "OutcomeUnknown",
        DurableOperationState::Finalized(_) => "Finalized",
    }
}

pub(super) fn describe_ledger(result: &TurnResult) -> String {
    result
        .checkpoint()
        .manifest()
        .ledger()
        .operations()
        .into_iter()
        .map(|record| {
            format!(
                "op {} {:?} -> {}",
                record.operation_id(),
                record.kind(),
                durable_state_name(record.state())
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn text_of(item: &ConversationItem) -> String {
    item.blocks()
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text()),
            _ => None,
        })
        .collect()
}

/// The four standard coding packs, registered over in-memory plan state.
pub(super) fn coding_registry() -> TestResult<FrozenToolRegistry> {
    let mut builder = ToolRegistryBuilder::default();
    plakous_tools::register_packs(
        &plakous::tools::standard_coding_packs_in_memory()?,
        &mut builder,
    )?;
    Ok(builder.freeze())
}
