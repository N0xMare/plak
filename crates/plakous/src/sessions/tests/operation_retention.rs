//! Retention and retirement drop operations through the real commit path,
//! deleting only the progress rows a commit wrote.

use super::*;
use crate::faux::{self, FauxModel, FauxReply};
use crate::sessions::feed::{FeedFact, FeedOperationKind, FeedOperationState};
use plakous_agent::internal::rows::CommandRow;
use plakous_agent::{AgentConfig, CommandId, ControlErrorKind, TurnCommand};

/// Tool rounds the first, multi-round turn runs before it answers.
const FIRST_TURN_TOOL_ROUNDS: usize = 2;

/// A session whose model plays `replies` in order, calling `probe` when a
/// reply says so.
fn probe_binding(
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
        Arc::new(plakous_test_support::ScriptedTool::new(
            (0..64).map(|call| ToolOutcome::success_text(format!("probe {call}"))),
        )),
    ))?;
    Ok(SessionRuntimeBinding::new(
        model
            .agent_builder(registry.freeze(), workspace)?
            .config(AgentConfig::default().with_max_model_rounds(32))
            .identity_sources(
                Arc::new(FixedClock::new(timestamp()?)),
                Arc::new(SystemIdGenerator),
            )
            .with_scheduled_compaction_enabled(false),
    ))
}

fn tool_rounds(rounds: usize, answer: &str) -> impl Iterator<Item = FauxReply> {
    (0..rounds)
        .map(|_| FauxReply::from(faux::tool_call("probe", &json!({}))))
        .chain([FauxReply::from(faux::text(answer))])
}

async fn completed(session: &OpenedSession, prompt: &str) -> TestResult {
    let result = session.agent().prompt(prompt).await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{prompt}: {:?}",
        result.outcome()
    );
    Ok(())
}

/// The operations whose progress rows the store holds now.
async fn progress_rows(store: &SqliteRowStore, session: SessionId) -> TestResult<Vec<String>> {
    Ok(store
        .open(session)
        .await?
        .commands
        .into_iter()
        .map(|row| row.command)
        .filter(|key| key.starts_with('@'))
        .collect())
}

/// A turn of several rounds closes keeping only the rounds a later turn
/// reads. Once the ledger reaches its high-water mark, quiescent retention
/// drops the rest, which have no progress row, and every turn across that
/// commit still completes.
#[tokio::test]
async fn quiescent_retention_after_a_multi_round_turn_keeps_every_turn_completing() -> TestResult {
    const REJECTIONS: usize = 2_040;
    const LATER_TURNS: usize = 8;
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let model = FauxModel::new(
        tool_rounds(FIRST_TURN_TOOL_ROUNDS, "first")
            .chain((0..LATER_TURNS).map(|turn| FauxReply::from(faux::text(format!("t{turn}"))))),
    )?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("operation-retention:quiescent")?,
            probe_binding(Arc::clone(&workspace), &model)?,
        ))
        .await?;
    completed(&session, "probe twice").await?;
    // Rejected receipts fill the ledger cheaply up to the high-water mark.
    for index in 0..REJECTIONS {
        let submission = session
            .agent()
            .command(TurnCommand::Start {
                command_id: CommandId::new(format!("fill:{index}"))?,
                input: String::new().into(),
            })
            .await?;
        assert_eq!(
            submission
                .acknowledgement()
                .rejection()
                .ok_or("an empty prompt was accepted")?
                .kind(),
            ControlErrorKind::InvalidInput
        );
    }
    for turn in 0..LATER_TURNS {
        completed(&session, &format!("turn {turn}")).await?;
    }
    let head = session.release().await?;
    let rows = store.open(head.session_id()).await?;
    assert!(
        rows.commands.len() < REJECTIONS,
        "retention never ran: {} command rows",
        rows.commands.len()
    );
    // The rows those commits left reopen, and the session goes on.
    let reopened_model = FauxModel::new([FauxReply::from(faux::text("reopened"))])?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("operation-retention:quiescent:reopen")?,
            head,
            probe_binding(workspace, &reopened_model)?,
        ))
        .await?
    else {
        return Err("the retained session did not reopen".into());
    };
    completed(&session, "after reopen").await?;
    session.release().await?;
    Ok(())
}

/// Mid-turn retirement over the ledger of a later turn drops an earlier
/// multi-round turn's rounds, including those its close did not retain, and
/// the turn still completes. Runs in a child with a low retirement mark.
#[tokio::test]
async fn ledger_retirement_preserves_attempts_and_feed_across_reopen() -> TestResult {
    const CHILD: &str = "PLAK_TEST_OPERATION_RETIREMENT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = concat!(
            module_path!(),
            "::ledger_retirement_preserves_attempts_and_feed_across_reopen"
        )
        .strip_prefix("plakous::")
        .ok_or("test name")?;
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .env("PLAK_TEST_LEDGER_RETIREMENT_HIGH_WATER", "16")
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("retirement.sqlite");
    let open_store = || SqliteRowStore::open(&database, MemoryStoreLimits::default()).map(Arc::new);
    let store = open_store()?;
    let model = FauxModel::new(
        tool_rounds(FIRST_TURN_TOOL_ROUNDS, "first")
            .chain(tool_rounds(16, "second"))
            .chain([FauxReply::from(faux::text("third"))]),
    )?
    .durable();
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("operation-retention:mid-turn")?,
            probe_binding(Arc::clone(&workspace), &model)?,
        ))
        .await?;
    let session_id = session.locator().session_id();
    completed(&session, "probe twice").await?;
    let first_turn_rows = progress_rows(&store, session_id).await?;
    assert_ne!(first_turn_rows, Vec::<String>::new());
    completed(&session, "probe until retired").await?;
    let remaining = progress_rows(&store, session_id).await?;
    // The first turn's retained round is its newest, so its row going
    // means retirement dropped every round of that turn.
    assert!(
        first_turn_rows.iter().all(|key| !remaining.contains(key)),
        "retirement kept the first turn's rounds: {remaining:?}"
    );
    completed(&session, "after retirement").await?;
    let retained_attempts = |session: &OpenedSession| {
        agent_checkpoint(session.agent())
            .ledger()
            .operations()
            .into_iter()
            .filter_map(|op| match op.kind() {
                plakous_agent::internal::DurableOperationKind::Provider { attempt_id, .. } => {
                    Some(*attempt_id)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let live = retained_attempts(&session);
    assert_ne!(live, Vec::new());
    let head = session.release().await?;
    let retained = progress_rows(&store, session_id).await?;
    let before = feed::read_all(&sessions, session_id).await?;
    drop(sessions);
    drop(store);
    let store = open_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let model = FauxModel::new([FauxReply::from(faux::text("reopened"))])?.durable();
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("operation-retention:mid-turn:reopen")?,
            head,
            probe_binding(workspace, &model)?,
        ))
        .await?
    else {
        return Err("the retired ledger did not reopen".into());
    };
    assert_eq!(retained_attempts(&session), live);
    completed(&session, "after reopen").await?;
    session.release().await?;
    let records = feed::read_all(&sessions, session_id).await?;
    assert!(records.starts_with(&before));
    let mut tools = Vec::new();
    let mut attempts = std::collections::BTreeSet::new();
    let mut rounds = Vec::new();
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.header().seq.get(), u64::try_from(index)? + 1);
        for fact in record.facts() {
            match fact {
                FeedFact::TurnTerminal { usage, .. } => tools.push(usage.local_tool_attempts()),
                FeedFact::OperationAdvanced {
                    operation_id,
                    kind: FeedOperationKind::ProviderAttempt { attempt_id },
                    state: FeedOperationState::Dispatched,
                    ..
                } => {
                    assert!(attempts.insert(*attempt_id));
                    rounds.push(CommandRow::progress_key(*operation_id));
                }
                _ => {}
            }
        }
    }
    assert_eq!(tools, [2, 16, 0, 0]);
    assert_eq!(rounds.len(), 22);
    // Each close retains its final provider attempt, even when older
    // immutable phase rows have already been pruned.
    assert_eq!(first_turn_rows, rounds[2..3]);
    assert_eq!(remaining, rounds[19..20]);
    assert!(retained.contains(&rounds[20]));
    assert!(
        progress_rows(&store, session_id)
            .await?
            .contains(&rounds[21])
    );
    Ok(())
}
