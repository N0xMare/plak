//! One long turn appends history parts instead of copying every prior round.

use super::*;
use crate::faux::{self, FauxModel, FauxReply};
use plakous_agent::AgentConfig;

const ROUNDS: usize = 200;

/// A session runtime whose model calls `probe` for `ROUNDS` rounds, then answers.
fn tool_loop_binding(
    workspace: Arc<WorkspacePolicy>,
    model: &FauxModel,
) -> TestResult<SessionRuntimeBinding> {
    let definition = one_tool_registry()?.definitions()[0].clone();
    let mut registry = ToolRegistryBuilder::default();
    registry.register(ToolRegistration::new(
        RegisteredToolId::new("probe.registration")?,
        ToolExecutorId::new("probe.executor")?,
        plakous_tools::ToolExecutorBindingIdentity::new(1, &[b"probe.executor"])?,
        definition,
        Arc::new(plakous_test_support::ScriptedTool::new((0..ROUNDS).map(
            |round| ToolOutcome::success_text(format!("{round:04} {}", "r".repeat(2_000))),
        ))),
    ))?;
    Ok(SessionRuntimeBinding::new(
        model
            .agent_builder(registry.freeze(), workspace)?
            .config(AgentConfig::default().with_max_model_rounds(ROUNDS + 1))
            .identity_sources(
                Arc::new(FixedClock::new(timestamp()?)),
                Arc::new(SystemIdGenerator),
            )
            .with_scheduled_compaction_enabled(false),
    ))
}

#[tokio::test]
async fn a_long_working_turn_retains_linear_item_rows() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let model = FauxModel::new(
        (0..ROUNDS)
            .map(|_| FauxReply::from(faux::tool_call("probe", &json!({}))))
            .chain([FauxReply::from(faux::text("done"))]),
    )?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("long-turn:create")?,
            tool_loop_binding(Arc::clone(&workspace), &model)?,
        ))
        .await?;
    let result = session
        .agent()
        .prompt("probe until done")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.model_rounds(), ROUNDS + 1);
    assert_eq!(model.requests().len(), ROUNDS + 1);
    let head = session.release().await?;
    let rows = store.open(head.session_id()).await?;
    assert!(rows.open_root.is_none());
    assert_eq!(
        sessions.export_history(head).await?.segments(),
        rows.history
    );
    let parts = store.usage().await?.bounds()[1].used();
    assert!(parts >= u64::try_from(ROUNDS)?);
    assert!(
        parts <= u64::try_from(ROUNDS * 8)?,
        "{parts} parts for {ROUNDS} rounds"
    );
    Ok(())
}
