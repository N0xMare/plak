use super::*;
use crate::composition::PythonHarnessSdkV1;
use crate::local_composition::{
    LocalCompositionAttachment, LocalCompositionEngineArtifact, LocalCompositionProfile,
    ProductExtensionEvidence,
};
use plakous_model::{CallId, ToolCallBlock, ToolCallState, ToolCorrelation, ToolExecutionOwner};

struct SdkModel {
    cells: &'static [(&'static str, &'static str)],
    scripted: Arc<plakous_test_support::ScriptedModel>,
    calls: AtomicUsize,
}
const CELLS: &[(&str, &str)] = &[
    (
        r"try:
    await ctx.read(typo='seed')
except TypeError as error:
    assert 'read' in str(error) and 'typo' in str(error) and '_sdk_' not in str(error), str(error)
else:
    raise AssertionError('unexpected keyword was accepted')
files = await asyncio.gather(ctx.read(target='ref_seed'), ctx.read({'target': 'seed'}), ctx.read(target='seed'), ctx.read(target='seed'))
await fs.apply([fs.Write('result', files[0].text, expect='absent')])
await state.put('answer', {'n': 42})
import sys
sys.setrecursionlimit(200)
assert sys.getrecursionlimit() == 200
print('saved', len(files))",
        "saved 4",
    ),
    (
        r"assert 'files' not in globals()
import sys
assert sys.getrecursionlimit() == 1000
print((await state.get('answer'))['n'])
try:
    await state.put('large', [None] * 100000)
except OverflowError:
    print('quota refused')
print(await state.get('large', 'not stored'))
try:
    await state.put('float_large', [1e16] * 35000)
except ValueError:
    print('inexact float refused')
print(await state.get('float_large', 'float not stored'))
await state.put('float_near', [1e15] * 26000)
assert len(await state.get('float_near')) == 26000
await state.drop('float_near')
print('canonical round trip')
try:
    await state.put('bad key', 1)
except ValueError:
    print('invalid key')",
        "quota refused",
    ),
    (
        "await state.put('answer', {'n': 99})\nraise MemoryError('memory limit exceeded')",
        "MemoryError",
    ),
    (
        "await fs.apply([fs.Write('ran-before-error', 'committed')])\nawait fs.apply(42)",
        "invalid arguments for fs.apply",
    ),
    (
        "print((await state.get('answer'))['n'])\nprint((await proc.run(['/bin/echo', 'literal ; argv'])).output)\nprint((await proc.run(['/bin/cat'], stdin='stdin round trip')).output)\njob = await proc.start(['/bin/echo', 'fast job'])\nprint((await proc.join(job, timeout_s=2)).status)",
        "literal ; argv",
    ),
    ("print('x' * 20000)", "output bytes omitted"),
    (
        "print((await ctx.read(Ref('__REF__'), lines=(1, 1))).text.startswith('x'))",
        "True",
    ),
    (
        "listing = await ctx.list('.')\nhits = await ctx.grep('hello', path='seed')\nrevision = (await ctx.read('seed')).revision\nawait fs.apply([fs.Replace('seed', 'hello SDK', 'updated SDK\\n', expect=revision)])\nprint(len(listing.entries), len(hits.hits))\nprint(await plan.update([plan.Step('exercise SDK', 'completed')]))\nprint((await proc.shell('printf shell-ok')).output)",
        "shell-ok",
    ),
    (
        "job = await proc.start('read a; read b; printf \"%s/%s\" \"$a\" \"$b\"', stdin=True)\nawait proc.stdin(job, 'first\\n')\nprint((await proc.poll(job)).status)\nawait proc.stdin(job, 'second\\n', close=True)\nprint((await proc.join(job, timeout_s=2)).output)\njob = await proc.start(['/bin/cat'], stdin=True)\nprint((await proc.cancel(job)).status)",
        "first/second",
    ),
    (
        // The first 35 jobs cannot complete until the SDK sends stdin. The
        // delay after that write also exercises its completion poll.
        r#"for i in range(66):
    if i < 35:
        result = await proc.run(['/bin/sh', '-c', 'read line && sleep 0.05 && echo "$line"'], stdin='complete\n')
    else:
        result = await proc.run(['/bin/echo', 'complete'])
    assert result.exit_code == 0
    assert len(result.omitted) == 0
print('66 complete jobs')
result = await proc.shell("head -c 60000 /dev/zero | tr '\\0' q")
assert len(result.omitted) > 0
full = result.omitted[0].full
assert full is not None
print((await ctx.read(full)).text.startswith('q'))"#,
        "66 complete jobs",
    ),
    ("print('x' * 1100000)", "output bytes omitted"),
    (
        "try:\n    await ctx.read(Ref('__REF__'), lines=(1, 1))\nexcept OverflowError:\n    print('oversized read refused')",
        "oversized read refused",
    ),
    (
        "try:\n    for i in range(17):\n        await state.get('missing', 'x' * 1000000)\nexcept OverflowError:\n    print('cell quota refused')",
        "cell quota refused",
    ),
];

impl LanguageModel for SdkModel {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        self.scripted.clone().revalidate_runtime_authority(at)
    }
    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let failure = || {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                "SDK driver fixture is invalid",
            )
        };
        let ordinal = plan
            .request()
            .input()
            .items()
            .iter()
            .flat_map(ConversationItem::blocks)
            .filter(|block| matches!(block, ContentBlock::ToolResult(_)))
            .count();
        let mut last_output = String::new();
        if ordinal > 0 {
            let latest = plan
                .request()
                .input()
                .items()
                .iter()
                .flat_map(ConversationItem::blocks)
                .filter_map(|block| {
                    if let ContentBlock::ToolResult(result) = block {
                        Some(result)
                    } else {
                        None
                    }
                })
                .last()
                .ok_or_else(failure)?;
            let text = latest
                .parts()
                .iter()
                .filter_map(|part| {
                    if let plakous_model::ToolResultPart::Text(text) = part {
                        Some(text.text())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                text.contains(self.cells[ordinal - 1].1),
                "cell {}: {text}",
                ordinal - 1
            );
            if ordinal == 2 && self.cells.len() == CELLS.len() {
                assert!(
                    text.contains("42")
                        && text.contains("invalid key")
                        && text.contains("not stored")
                        && text.contains("inexact float refused")
                        && text.contains("canonical round trip")
                        && text.contains("float not stored"),
                    "{text}"
                );
            }
            if ordinal == 5 {
                assert!(
                    text.contains("42")
                        && text.contains("stdin round trip")
                        && text.contains("exited"),
                    "failed cells must not publish state: {text}"
                );
            }
            last_output = text;
        }
        let id = Uuid::from_bytes(
            plan.digest().bytes()[..16]
                .try_into()
                .map_err(|_| failure())?,
        );
        let block = if ordinal < self.cells.len() {
            let code = if self.cells[ordinal].0.contains("__REF__") {
                let reference = last_output
                    .split_once("Ref('")
                    .and_then(|(_, rest)| rest.split_once("')"))
                    .map(|(id, _)| id)
                    .ok_or_else(failure)?;
                self.cells[ordinal].0.replace("__REF__", reference)
            } else {
                self.cells[ordinal].0.to_owned()
            };
            ContentBlock::ToolCall(
                ToolCallBlock::new(
                    CallId::try_from(id).map_err(|_| failure())?,
                    ToolName::new("run_py").map_err(|_| failure())?,
                    ToolExecutionOwner::Local,
                    ToolCallState::Requested,
                    ToolCorrelation::new(
                        Some(format!("sdk-{ordinal}")),
                        None,
                        plakous_model::ToolCallerLineage::Direct,
                    )
                    .map_err(|_| failure())?,
                    serde_json::json!({"code":code}).to_string(),
                )
                .map_err(|_| failure())?,
            )
        } else {
            ContentBlock::Text(TextBlock::new("completed", None).map_err(|_| failure())?)
        };
        let output = ConversationItem::new(
            EntryId::try_from(id).map_err(|_| failure())?,
            Actor::Assistant,
            vec![block],
            Provenance::ModelOutput,
        )
        .map_err(|_| failure())?;
        self.scripted
            .clone()
            .prepare_with_start(plan, context, move |_, plan| {
                Box::pin(async move {
                    self.calls.fetch_add(1, Ordering::AcqRel);
                    let finish = if matches!(output.blocks()[0], ContentBlock::ToolCall(_)) {
                        FinishReason::ToolCalls
                    } else {
                        FinishReason::Stop
                    };
                    let response = ModelResponse::new(
                        vec![output],
                        FinishDetails::new(finish, None),
                        None,
                        None,
                        plan.digest(),
                    );
                    Ok(plakous_test_support::single_block_stream(response))
                })
            })
    }
}

#[tokio::test]
async fn real_python_sdk_driver_values_edits_state_and_quotas() -> TestResult {
    Box::pin(sdk_driver(SdkScenario::Values)).await
}

#[tokio::test]
async fn real_python_sdk_driver_foreground_stop() -> TestResult {
    Box::pin(sdk_driver(SdkScenario::ForegroundStop)).await
}

#[tokio::test]
async fn real_python_sdk_pending_steer_stops_the_foreground_job() -> TestResult {
    Box::pin(sdk_driver(SdkScenario::Steer)).await
}

#[tokio::test]
async fn real_python_sdk_background_completion_does_not_stop_the_foreground_job() -> TestResult {
    Box::pin(sdk_driver(SdkScenario::BackgroundNotice)).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SdkScenario {
    Values,
    ForegroundStop,
    Steer,
    BackgroundNotice,
}

async fn sdk_driver(scenario: SdkScenario) -> TestResult {
    let worker = std::env::var_os("PLAK_PY_HOST")
        .map(PathBuf::from)
        .ok_or("real Python worker prerequisite is missing")?;
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("seed"), "hello SDK\n")?;
    std::fs::write(directory.path().join("ref_seed"), "hello SDK\n")?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let process = Arc::new(
        crate::packs::process::ProcessSessionTools::posix_sh()?.with_config(
            crate::packs::process::ProcessPackConfig {
                completion_notices: scenario == SdkScenario::BackgroundNotice,
            },
        ),
    );
    let mut registry = ToolRegistryBuilder::default();
    let packs = crate::composition::standard_coding_packs(
        Arc::new(crate::packs::files::InMemoryPlanState::default()),
        Arc::clone(&process),
    );
    plakous_tools::register_packs(&packs, &mut registry)?;
    PythonHarnessSdkV1::register_into(&mut registry, process)?;
    let registry = registry.freeze();
    let facts = descriptor()?;
    let authority = RuntimeModelAuthority::new(
        &facts,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"sdk-driver"])?,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"sdk-driver-credential"])?,
        1,
        timestamp()?,
        None,
    )?;
    let model = Arc::new(SdkModel {
        cells: match scenario {
            SdkScenario::Values => CELLS,
            SdkScenario::ForegroundStop => {
                &[("while True:\n    pass", "cell stopped: ForegroundBudget")]
            }
            SdkScenario::Steer => &[(
                "result = await proc.run(['/bin/sleep', '60'], timeout_s=300)\nassert result.status == 'terminated', result.status\nprint('foreground job stopped for steer')",
                "foreground job stopped for steer",
            )],
            SdkScenario::BackgroundNotice => &[
                (
                    "await proc.start(['/bin/sh', './wait-for-release', 'background-release'])\nprint('background job started')",
                    "background job started",
                ),
                (
                    "result = await proc.run(['/bin/sh', './wait-for-release', 'foreground-release'], timeout_s=60)\nassert result.exit_code == 0, result.status\nprint('foreground job survived the notice')",
                    "foreground job survived the notice",
                ),
            ],
        },
        scripted: Arc::new(
            plakous_test_support::ScriptedModel::new(facts.clone(), [])
                .with_runtime_authority(authority.clone())
                .with_context_observation(crate::test_model::context_observation()?),
        ),
        calls: AtomicUsize::new(0),
    });
    let definition = plakous_tools::standard_definition(
        "run_py",
        "SDK run",
        plakous_tools::object_schema(
            serde_json::json!({"code":{"type":"string","minLength":1,"maxLength":262_144}}),
            &["code"],
        ),
        ToolConcurrency::Serial,
        ToolEffect::ReadOnly,
    )?;
    let configured = crate::test_model::configured_model_for_operation(
        model.clone(),
        facts.clone(),
        authority,
        [definition],
        LocalDurabilityDisposition::DurableRequired,
        OutputBoundDisposition::Enforced(NonZeroU32::new(128).ok_or("bound")?),
        plakous_model::ToolPresentationMode::Direct,
    )?;
    let target = plakous_tools::ProviderModelProjectionIdentityV2::new(
        facts.integration_class(),
        facts.protocol().as_str(),
        facts.route().as_str(),
        facts.profile().as_str(),
        facts.model_family().ok_or("family")?.as_str(),
        facts.requested_model().as_str(),
        facts.requested_model().as_str(),
        configured.configuration().effective_identity(),
        plakous_tools::PROCESS_TOOL_PROJECTION_REVISION,
    )?;
    let exact = PythonHarnessSdkV1::compile(
        plakous_tools::JobConfig::default(),
        registry.clone(),
        target,
    )?;
    let profile = LocalCompositionProfile::cell(&(&exact).into())?;
    let artifact = LocalCompositionEngineArtifact::monty_worker_v1(&worker)?;
    let evidence = ProductExtensionEvidence::cell(
        &profile,
        &artifact,
        Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"sdk-issuer"])?,
        Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"sdk-receipt"])?,
        configured.configuration(),
    )?;
    let plan_model: Arc<dyn LanguageModel> = model.clone();
    let spec = plakous_agent::HarnessProfileSpecBuilder::new()
        .id(plakous_agent::HarnessProfileId::new("test.sdk-driver")?)
        .tool_exposure_strategy(plakous_agent::ToolExposureStrategy::None)
        .cache_strategy(plakous_agent::CachePreferenceStrategy::PreferStablePrefix)
        .build()?;
    let plan = plakous_agent::compile_explicit_runtime_profile(
        &spec,
        plan_model.as_ref(),
        configured.configuration(),
        &registry,
        &workspace,
        &plakous_tools::ExecutionBackendDescriptor::local_runner(),
        Vec::new(),
    )?;
    let attachment = LocalCompositionAttachment::builder(profile)
        .engine_artifact(artifact)
        .product_extension_evidence(evidence)
        .build()?;
    let attachment = if scenario == SdkScenario::ForegroundStop {
        attachment.with_sdk_foreground_budget(Duration::from_millis(20))
    } else {
        attachment
    };
    let promoted = (scenario == SdkScenario::Steer).then(|| Arc::new(tokio::sync::Notify::new()));
    let finished =
        (scenario == SdkScenario::BackgroundNotice).then(|| Arc::new(tokio::sync::Notify::new()));
    let builder = crate::local_composition::attach_local_composition(
        AgentBuilder::new(configured, registry, workspace)
            .job_host(Arc::new(SdkJobHost {
                outputs: plakous_tools::JobOutputRoot::open(&directory.path().join("jobs"))?,
                promoted: promoted.clone(),
                finished: finished.clone(),
            }))
            .tool_policy(Arc::new(AlwaysAllowPolicy))
            .harness_plan(plan)
            .request_policy(AgentRequestPolicy::new(
                GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
                ReasoningPolicy::default(),
            ))
            .identity_sources(
                Arc::new(FixedClock::new(timestamp()?)),
                Arc::new(SystemIdGenerator),
            ),
        Some(attachment),
    )?;
    let sessions = sqlite_test_sessions(&directory.path().join("session.sqlite"))?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:real-sdk-driver")?,
            SessionRuntimeBinding::new(builder),
        ))
        .await?;
    if finished.is_some() {
        install_release_fixture(directory.path())?;
        session.agent().set_notice_delivery_available(true);
    }
    let mut turn = session.agent().prompt("exercise the SDK").await?;
    if let Some(finished) = finished {
        release_background_then_foreground(directory.path(), &mut turn, &finished).await?;
    }
    let result =
        if let Some(promoted) = promoted {
            tokio::time::timeout(Duration::from_secs(20), promoted.notified()).await?;
            assert!(
                session.agent().jobs().iter().any(|job| {
                    job.number == 1 && job.status == plakous_tools::JobStatus::Running
                })
            );
            turn.control()
                .steer("stop waiting for the foreground job")
                .await?;
            let result = tokio::time::timeout(Duration::from_secs(20), turn.result()).await??;
            assert!(
                !session
                    .agent()
                    .jobs()
                    .iter()
                    .any(|job| { job.status == plakous_tools::JobStatus::Running })
            );
            result
        } else {
            turn.result().await?
        };
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    if scenario == SdkScenario::Values {
        assert_eq!(
            std::fs::read_to_string(directory.path().join("result"))?,
            "hello SDK\n"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("ran-before-error"))?,
            "committed"
        );
    }
    assert_eq!(model.calls.load(Ordering::Acquire), model.cells.len() + 1);
    let locator = session.locator();
    session.release().await?;
    let exported =
        AgentSessions::export_history_sqlite(directory.path().join("session.sqlite"), locator)?;
    let values = exported.named_state()?;
    if scenario == SdkScenario::Values {
        assert_eq!(
            values,
            BTreeMap::from([("answer".into(), serde_json::json!({"n":42}))])
        );
    } else {
        assert!(values.is_empty());
    }
    Ok(())
}

struct SdkJobHost {
    outputs: plakous_tools::JobOutputRoot,
    promoted: Option<Arc<tokio::sync::Notify>>,
    finished: Option<Arc<tokio::sync::Notify>>,
}
impl plakous_tools::JobHost for SdkJobHost {
    fn service(&self, _: plakous_model::LineId) -> Option<plakous_tools::JoinedSessionsPort> {
        None
    }
    fn attach(
        &self,
        owner: plakous_tools::JobOwner,
        fresh: plakous_tools::JoinedSessionsPort,
    ) -> Result<plakous_tools::JoinedSessionsPort, plakous_tools::ExecutionBackendError> {
        fresh.bind_job_outputs(self.outputs.clone(), owner.session_id, owner.branch_id);
        if self.promoted.is_some() || self.finished.is_some() {
            let promoted = self.promoted.clone();
            let finished = self.finished.clone();
            fresh.observe_jobs(
                move |job| {
                    if let Some(promoted) = &promoted
                        && job.status == plakous_tools::JobStatus::Running
                    {
                        promoted.notify_one();
                    }
                    if let Some(finished) = &finished
                        && job.number == 1
                        && job.status == plakous_tools::JobStatus::Exited(Some(0))
                    {
                        finished.notify_one();
                    }
                    true
                },
                || true,
            );
        }
        Ok(fresh)
    }
}

fn install_release_fixture(directory: &Path) -> TestResult {
    std::fs::write(
        directory.join("wait-for-release"),
        "n=0\nuntil [ -f \"$1\" ]; do\n  n=$((n + 1))\n  [ \"$n\" -lt 6000 ] || exit 1\n  sleep 0.01\ndone\n",
    )?;
    Ok(())
}

async fn release_background_then_foreground(
    directory: &Path,
    turn: &mut plakous_agent::Turn,
    finished: &tokio::sync::Notify,
) -> TestResult {
    let mut events = turn.take_events()?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await?;
            if matches!(event.kind(), plakous_agent::AgentEventKind::ToolStarted { identity, .. }
                if identity.canonical_name().as_str() == "process_session_poll")
            {
                return Ok::<(), Box<dyn std::error::Error>>(());
            }
        }
    })
    .await??;
    std::fs::write(directory.join("background-release"), "")?;
    tokio::time::timeout(Duration::from_secs(20), finished.notified()).await?;
    // Synchronize with the same notice ingress as the real completion. The
    // foreground job cannot exit on its own while that notice is accepted.
    turn.control().notice().await?;
    std::fs::write(directory.join("foreground-release"), "")?;
    Ok(())
}
