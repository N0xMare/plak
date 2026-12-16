//! One long Working turn keeps its superseded checkpoints bounded: the owner
//! prunes between rounds, not only after the turn's terminal.

use super::*;
use crate::faux::{self, FauxModel, FauxReply};
use plakous_agent::{AgentConfig, AgentEventKind};

const ROUNDS: usize = 200;
/// One automatic prune's minimum, the 64 checkpoints a Working-head prune
/// never removes, and what a few rounds commit before the next round boundary
/// reaches it.
const CHECKPOINT_BOUND: u64 = 160;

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
async fn a_long_working_turn_prunes_superseded_checkpoints_between_rounds() -> TestResult {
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
    let mut turn = session.agent().prompt("probe until done").await?;
    let mut events = turn.take_events()?;
    // Store occupancy sampled as each round starts streaming.
    let observed = store.clone();
    let occupancy = tokio::spawn(async move {
        let mut samples = Vec::new();
        while let Ok(event) = events.recv().await {
            if matches!(event.kind(), AgentEventKind::ModelDispatchStarted) {
                let stats = observed.stats().await.map_err(|error| error.to_string())?;
                samples.push(stats.checkpoints());
            }
        }
        Ok::<_, String>(samples)
    });
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.model_rounds(), ROUNDS + 1);
    assert_eq!(model.requests().len(), ROUNDS + 1);
    let samples = occupancy.await??;
    assert_eq!(samples.len(), ROUNDS + 1);
    let peak = samples.iter().copied().max().unwrap_or(0);
    assert!(
        peak <= CHECKPOINT_BOUND,
        "the Working turn let {peak} checkpoints accumulate over {ROUNDS} rounds"
    );
    session.release().await?;
    Ok(())
}
