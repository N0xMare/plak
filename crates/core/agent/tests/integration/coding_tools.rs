//! Disposable-workspace conformance for the provider-neutral coding pack.

#![cfg(target_os = "linux")]

use std::error::Error;
use std::fs;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use plakous_agent::internal::{EffectAuthorization, ToolExecutionControl, ToolRuntime};
use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, Digest, DigestDomain, FixedClock, RunId,
    Timestamp, ToolCorrelation, ToolName, ToolResultPart, TurnId,
};
use plakous_tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, ProgressSink,
    ReadOnlyToolPolicy, ToolExposure, ToolExposureMap, ToolInvocation, ToolInvocationRequest,
    ToolOutcome, ToolOutcomeKind, ToolPolicy, ToolPolicyDecision, ToolPolicyFuture,
    ToolPolicyRevision, ToolRegistryBuilder,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[derive(Clone, Copy)]
struct TestIds {
    run: RunId,
    turn: TurnId,
    attempt: AttemptId,
    call: CallId,
}

fn ids() -> TestResult<TestIds> {
    Ok(TestIds {
        run: RunId::from_str("00000000-0000-0000-0000-000000000061")?,
        turn: TurnId::from_str("00000000-0000-0000-0000-000000000062")?,
        attempt: AttemptId::from_str("00000000-0000-0000-0000-000000000063")?,
        call: CallId::from_str("00000000-0000-0000-0000-000000000064")?,
    })
}

fn with_call(ids: TestIds, suffix: u8) -> TestResult<TestIds> {
    Ok(TestIds {
        call: CallId::from_str(&format!("00000000-0000-0000-0000-{suffix:012x}"))?,
        ..ids
    })
}

fn registry() -> TestResult<plakous_tools::FrozenToolRegistry> {
    let packs: Vec<Arc<dyn plakous_tools::ToolPack>> =
        vec![Arc::new(plakous::tools::FilesToolPack::default())];
    let mut builder = ToolRegistryBuilder::default();
    plakous_tools::register_packs(&packs, &mut builder)?;
    Ok(builder.freeze())
}

fn runtime(
    registry: plakous_tools::FrozenToolRegistry,
    workspace: &tempfile::TempDir,
    run: RunId,
) -> TestResult<ToolRuntime> {
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(run),
        workspace.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    Ok(ToolRuntime::new(
        registry,
        Arc::new(environment),
        Arc::new(ReadOnlyToolPolicy),
    ))
}

fn request(ids: TestIds, tool: &str, arguments: &str) -> TestResult<ToolInvocationRequest> {
    Ok(ToolInvocationRequest::new(
        ids.run,
        ids.turn,
        ids.attempt,
        ids.call,
        ToolName::new(tool)?,
        ToolCorrelation::new(None, None, plakous_model::ToolCallerLineage::Direct)?,
        Arc::<str>::from(arguments),
    ))
}

fn control(ids: TestIds, cancellation: CancellationToken) -> TestResult<ToolExecutionControl> {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(Timestamp::new(71, 0)?));
    let (progress, _receiver) = ProgressSink::channel(32, ids.call, Arc::clone(&clock))?;
    Ok(ToolExecutionControl::new(
        cancellation,
        None,
        clock,
        progress,
    ))
}

async fn execute_prepared_read_only(
    runtime: &ToolRuntime,
    invocation: ToolInvocation,
    control: ToolExecutionControl,
) -> TestResult<ToolOutcome> {
    let EffectAuthorization::Allowed(authorized) = runtime.authorize(invocation).await? else {
        return Err("standard read-only tool was not authorized".into());
    };
    Ok(runtime.execute(authorized, control).await?)
}

#[derive(Clone)]
struct AllowPolicy;

impl ToolPolicy for AllowPolicy {
    fn revision(&self) -> ToolPolicyRevision {
        match ToolPolicyRevision::new("test.standard-coding", 1) {
            Ok(revision) => revision,
            Err(error) => panic!("static policy revision failed: {error}"),
        }
    }

    fn evaluate(&self, _request: plakous_tools::ToolPolicyRequest) -> ToolPolicyFuture {
        Box::pin(std::future::ready(Ok(ToolPolicyDecision::Allowed)))
    }
}

fn claim_evidence() -> TestResult<Digest> {
    Ok(Digest::sha256(
        DigestDomain::Snapshot,
        1,
        &[b"test/durable-effect-claim"],
    )?)
}

fn execute_effect<'a>(
    runtime: &'a ToolRuntime,
    request: ToolInvocationRequest,
    control: ToolExecutionControl,
) -> Pin<Box<dyn Future<Output = TestResult<ToolOutcome>> + 'a>> {
    Box::pin(async move {
        let invocation = runtime.prepare(request)?;
        let EffectAuthorization::Allowed(authorized) = runtime.authorize(invocation).await? else {
            return Err("standard effectful tool was not authorized".into());
        };
        let intent = runtime.effect_dispatch_intent(&authorized)?;
        let claimed = runtime.claim_effect(authorized, intent, claim_evidence()?)?;
        Ok(Box::pin(runtime.execute_claimed(claimed, control))
            .await
            .into_result()?)
    })
}

fn text(outcome: &ToolOutcome) -> TestResult<&str> {
    match outcome.parts().first() {
        Some(ToolResultPart::Text(text)) => Ok(text.text()),
        _ => Err("standard tool outcome omitted its text part".into()),
    }
}

#[tokio::test]
async fn typed_reads_are_demand_driven_and_keep_exact_text() -> TestResult {
    use plakous_tools::{ExecutionValue, WorkspaceContentIdentity};

    let workspace = tempfile::tempdir()?;
    let content = b"alpha\nbeta\nalpha again\n";
    fs::write(workspace.path().join("source.txt"), content)?;
    let ids = ids()?;
    let runtime = runtime(registry()?, &workspace, ids.run)?;
    let args = r#"{"path":"source.txt","offset":2,"limit":1}"#;
    let plain_ids = with_call(ids, 0x70)?;
    let typed_ids = with_call(ids, 0x71)?;
    let invocation = runtime.prepare(request(plain_ids, "read", args)?)?;
    assert!(!invocation.want_value());
    let mut plain = Box::pin(execute_prepared_read_only(
        &runtime,
        invocation,
        control(plain_ids, CancellationToken::new())?,
    ))
    .await?;
    assert!(plain.take_value().is_none());
    let mut typed = Box::pin(execute_prepared_read_only(
        &runtime,
        runtime
            .prepare(request(typed_ids, "read", args)?)?
            .with_want_value(true),
        control(typed_ids, CancellationToken::new())?,
    ))
    .await?;
    assert_eq!(typed.parts(), plain.parts());
    assert_eq!(typed.retained_bytes(), plain.retained_bytes());
    let Some(ExecutionValue::FileRead(value)) = typed.take_value() else {
        return Err("demanded read value absent".into());
    };
    assert_eq!(value.path, "source.txt");
    assert_eq!(value.text, "beta\n");
    assert_eq!(value.first_line, 2);
    assert_eq!(value.lines, 1);
    assert!(!value.eof);
    assert_eq!(
        value.revision,
        Some(WorkspaceContentIdentity::from_bytes(content)?)
    );
    assert!(typed.take_value().is_none());
    Ok(())
}

#[tokio::test]
async fn an_exposure_map_dispatches_the_exact_standard_executor() -> TestResult {
    let workspace = tempfile::tempdir()?;
    fs::write(workspace.path().join("source.txt"), b"alpha\n")?;
    let ids = ids()?;
    let registry = registry()?;
    let read = registry
        .identity(&ToolName::new("read")?)
        .cloned()
        .ok_or("read identity missing")?;
    let exposed = ToolExposureMap::new(registry.clone(), [ToolExposure::new(read, "read")?])?;
    let runtime = runtime(registry, &workspace, ids.run)?;
    let invocation = exposed.prepare(request(ids, "read", r#"{"path":"source.txt"}"#)?)?;
    let read = Box::pin(execute_prepared_read_only(
        &runtime,
        invocation,
        control(ids, CancellationToken::new())?,
    ))
    .await?;
    assert!(text(&read)?.contains("alpha"));
    Ok(())
}
#[tokio::test]
async fn edit_and_write_use_durably_claimed_mutating_dispatch() -> TestResult {
    let workspace = tempfile::tempdir()?;
    fs::write(workspace.path().join("old.txt"), b"before\n")?;
    let ids = ids()?;
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(ids.run),
        workspace.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    let runtime = ToolRuntime::new(registry()?, Arc::new(environment), Arc::new(AllowPolicy));

    let edit = execute_effect(
        &runtime,
        request(
            ids,
            "edit",
            r#"{"path":"old.txt","old_text":"before","new_text":"after"}"#,
        )?,
        control(ids, CancellationToken::new())?,
    )
    .await?;
    assert_eq!(edit.kind(), ToolOutcomeKind::Success);
    assert_eq!(fs::read(workspace.path().join("old.txt"))?, b"after\n");

    let write_ids = with_call(ids, 0x66)?;
    let write = execute_effect(
        &runtime,
        request(
            write_ids,
            "write",
            r#"{"path":"nested/new.txt","content":"created\n"}"#,
        )?,
        control(write_ids, CancellationToken::new())?,
    )
    .await?;
    assert_eq!(write.kind(), ToolOutcomeKind::Success);
    assert_eq!(
        fs::read(workspace.path().join("nested/new.txt"))?,
        b"created\n"
    );

    let conflict_ids = with_call(ids, 0x65)?;
    let conflict = execute_effect(
        &runtime,
        request(
            conflict_ids,
            "edit",
            r#"{"path":"old.txt","old_text":"stale","new_text":"wrong"}"#,
        )?,
        control(conflict_ids, CancellationToken::new())?,
    )
    .await?;
    assert_eq!(conflict.kind(), ToolOutcomeKind::Failure);
    assert_eq!(fs::read(workspace.path().join("old.txt"))?, b"after\n");
    Ok(())
}
