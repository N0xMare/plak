use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use plakous_agent::{AgentEventKind, NormalizedModelEventKind, TurnResultOutcome};
use plakous_model::{
    ContentBlock, ModelErrorKind, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract,
    ToolName, ToolOutputContract, Usage,
};
use plakous_tools::{
    FrozenToolRegistry, RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity,
    ToolExecutorId, ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRegistryBuilder,
    WorkspacePolicy,
};
use serde_json::{Value, json};

use super::{FauxModel, FauxReply, text, thinking, tool_call_raw};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn workspace() -> Result<(tempfile::TempDir, Arc<WorkspacePolicy>), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = std::fs::canonicalize(directory.path())?;
    let policy = Arc::new(WorkspacePolicy::host(&root, ".")?);
    Ok((directory, policy))
}

/// Records the validated arguments of every call.
#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl ToolExecutor for Recorder {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, _context: ToolContext) -> ToolFuture {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(invocation.arguments().value().as_ref().clone());
        Box::pin(async { ToolOutcome::success_text("seven") })
    }
}

fn registry(recorder: Arc<Recorder>) -> Result<FrozenToolRegistry, Box<dyn std::error::Error>> {
    let mut registry = ToolRegistryBuilder::default();
    registry.register(ToolRegistration::new(
        RegisteredToolId::new("faux.count")?,
        ToolExecutorId::new("faux.count.v1")?,
        ToolExecutorBindingIdentity::new(1, &[b"faux.count.v1"])?,
        ToolDefinition::new(
            ToolName::new("count")?,
            "1.0.0",
            "Count to n.",
            ToolInputContract::structured(json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {"n": {"type": "integer"}},
                "required": ["n"],
                "additionalProperties": false
            }))?,
            ToolOutputContract::utf8(64)?,
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )?,
        recorder,
    ))?;
    Ok(registry.freeze())
}

#[tokio::test(flavor = "multi_thread")]
async fn chunked_reasoning_text_and_usage_stream_through_a_real_turn() -> TestResult {
    let (_directory, workspace) = workspace()?;
    let usage = Usage::new(11, 7, 3, 0, 0);
    // Three-byte chunks split both multi-byte characters.
    let model = FauxModel::new(
        [FauxReply::new([thinking("pondering"), text("héllo wörld")])
            .chunked(NonZeroUsize::new(3).ok_or("nonzero")?)
            .usage(usage)],
    )?;
    let agent = model
        .agent_builder(ToolRegistryBuilder::default().freeze(), workspace)?
        .build()?;
    let mut turn = agent.prompt("say hello").await?;
    let mut events = turn.take_events()?;
    let observed = tokio::spawn(async move {
        let (mut text, mut reasoning) = (0, 0);
        while let Ok(event) = events.recv().await {
            match event.kind() {
                AgentEventKind::Model {
                    kind: NormalizedModelEventKind::TextDelta,
                    ..
                } => text += 1,
                AgentEventKind::Model {
                    kind: NormalizedModelEventKind::ReasoningDelta,
                    ..
                } => reasoning += 1,
                _ => {}
            }
        }
        (text, reasoning)
    });
    let result = turn.result().await?;
    agent.shutdown().await?;
    assert_eq!(
        result.text().as_deref(),
        Some("héllo wörld"),
        "{:?}",
        result.outcome()
    );
    let response = result.response().ok_or("completed response")?;
    assert_eq!(response.usage(), Some(usage));
    let blocks = response.output()[0].blocks();
    assert!(matches!(
        &blocks[0],
        ContentBlock::Reasoning(block) if block.text() == Some("pondering")
    ));
    // "héllo wörld" is 13 bytes and "pondering" 9: five and three deltas.
    assert_eq!(observed.await?, (5, 3));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_runs_and_its_result_reaches_the_next_request() -> TestResult {
    let (_directory, workspace) = workspace()?;
    let recorder = Arc::new(Recorder::default());
    // The model stringifies the integer, which argument coercion accepts.
    let model = FauxModel::new([tool_call_raw("count", r#"{"n":"7"}"#), text("counted")])?;
    let agent = model
        .agent_builder(registry(Arc::clone(&recorder))?, workspace)?
        .build()?;
    let result = agent.prompt("count to seven").await?.result().await?;
    agent.shutdown().await?;
    assert_eq!(
        result.text().as_deref(),
        Some("counted"),
        "{:?}",
        result.outcome()
    );
    assert_eq!(
        *recorder.0.lock().map_err(|_| "poisoned")?,
        [json!({"n": 7})]
    );

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0].input().items().to_vec();
    assert!(first.iter().any(|item| item.blocks().iter().any(
        |block| matches!(block, ContentBlock::Text(text) if text.text() == "count to seven")
    )));
    // The second request carries the call and its result after the prompt.
    let second = requests[1].input().items().to_vec();
    assert!(second.len() > first.len());
    assert!(second.iter().any(|item| {
        item.blocks()
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall(_)))
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn scripted_errors_fail_one_turn_and_an_empty_script_fails_every_later_one() -> TestResult {
    let (_directory, workspace) = workspace()?;
    let model = FauxModel::new([FauxReply::error(
        ModelErrorKind::Authentication,
        "scripted rejection",
    )])?;
    model.push(text("recovered"));
    let agent = model
        .agent_builder(ToolRegistryBuilder::default().freeze(), workspace)?
        .build()?;
    let failed = agent.prompt("first").await?.result().await?;
    let TurnResultOutcome::Failed(error) = failed.outcome() else {
        return Err(format!("expected a failed turn, got {:?}", failed.outcome()).into());
    };
    assert_eq!(error.model_kind(), Some(ModelErrorKind::Authentication));
    let recovered = agent.prompt("second").await?.result().await?;
    assert_eq!(recovered.text().as_deref(), Some("recovered"));
    let exhausted = agent.prompt("third").await?.result().await?;
    assert_eq!(
        exhausted
            .error()
            .and_then(plakous_agent::AgentError::model_kind),
        Some(ModelErrorKind::ScriptExhausted)
    );
    agent.shutdown().await?;
    assert_eq!(model.requests().len(), 3);
    Ok(())
}
