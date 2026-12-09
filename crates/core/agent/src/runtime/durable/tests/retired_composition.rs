//! A session the retired local-composition stack of v0.0.5 wrote stays
//! readable, and its reopen returns `IncompatibleSession`; a Direct session
//! reopens from the exact stored bytes.

use super::*;
use plakous_tools::{
    FrozenToolRegistryDescriptor, PRODUCT_JAVASCRIPT_DRIVER_MARKER_EXECUTOR_ID_V1,
    TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION, ToolExecutorBindingIdentity,
};

const JOB_LIMITS_TAG: &[u8] = b"\0plakous-agent/job-limits-v1\0";
const COMPOSITION_TAG: &[u8] = b"\0plakous-agent/local-composition-attachment-v2\0";

fn builder(
    workspace: Arc<WorkspacePolicy>,
    tool_mode: ToolPresentationMode,
) -> TestResult<AgentBuilder> {
    let registry = ToolRegistryBuilder::default().freeze();
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = RuntimeModelAuthority::new(
        &descriptor,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"account", b"alpha"])?,
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[b"credential-authority", b"alpha"],
        )?,
        1,
        Timestamp::new(9, 0)?,
        Some(Timestamp::new(20, 0)?),
    )?;
    let model: Arc<dyn LanguageModel> = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority.clone())
            .with_context_observation(CountObservation::new(
                "agent-scripted-counter",
                "agent-scripted-exact-v1",
                64,
            )?),
    );
    let configured = configured_test_model_for_operation_with_tools(
        model,
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
        ContextAdmissionRequirement::AnyBounded,
        1,
        ReasoningEffortDisposition::Disabled,
        None,
        tool_mode,
        true,
    )?;
    Ok(AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::default(),
        ))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        ))
}

/// Creates a session under `tool_mode` and returns the create outcome with
/// the genesis checkpoint the store holds afterwards.
async fn genesis(
    workspace: &Arc<WorkspacePolicy>,
    tool_mode: ToolPresentationMode,
) -> TestResult<(Result<(), AgentError>, RuntimeCheckpoint)> {
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(
        store.clone(),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let created = sessions
        .create(
            "create:retired-composition",
            builder(Arc::clone(workspace), tool_mode)?,
        )
        .await;
    let created = match created {
        Ok(agent) => agent.shutdown().await,
        Err(error) => Err(error),
    };
    let stored = lock_mutex(&store.state)
        .stored
        .clone()
        .ok_or("the create published no genesis")?;
    Ok((
        created,
        RuntimeCheckpointCodec::materialize(stored.bundle())?,
    ))
}

/// The same checkpoint with other tool-runtime components, as v0.0.5 wrote
/// them for a composition session. The commit identity does not cover them.
fn with_tools(
    checkpoint: &RuntimeCheckpoint,
    registry: Option<ReconstructiveComponent>,
    environment: Option<ReconstructiveComponent>,
) -> TestResult<RuntimeCheckpoint> {
    let prior = checkpoint.manifest();
    let tools = prior.tools();
    let tools = crate::manifest::ToolRuntimeManifest::new(
        registry.unwrap_or_else(|| tools.registry().clone()),
        tools.exposure().clone(),
        environment.unwrap_or_else(|| tools.environment().clone()),
        tools.effect_policy().clone(),
        tools.policy().clone(),
    )?;
    Ok(RuntimeCheckpoint::new(RuntimeManifest::new(
        prior.provenance().clone(),
        prior.topology(),
        prior.lifecycle().clone(),
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        prior.canonical().clone(),
        prior.binding().clone(),
        tools,
        prior.ledger().clone(),
        prior.family_artifact().cloned(),
        prior.interpreter_observation().cloned(),
        prior.jobs().clone(),
        prior.named_state().clone(),
        prior.durability(),
    )?)?)
}

/// The environment with the attachment suffix v0.0.5 placed between the
/// workspace facts and the job limits.
fn composition_environment(checkpoint: &RuntimeCheckpoint) -> TestResult<ReconstructiveComponent> {
    let environment = checkpoint.manifest().tools().environment();
    let bytes = environment.bytes();
    let split = bytes
        .windows(JOB_LIMITS_TAG.len())
        .position(|window| window == JOB_LIMITS_TAG)
        .ok_or("the environment ends with its job limits")?;
    let mut composed = bytes[..split].to_vec();
    composed.extend_from_slice(COMPOSITION_TAG);
    composed.extend_from_slice(
        &Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"attachment"])?.identity_bytes(),
    );
    composed.extend_from_slice(&bytes[split..]);
    Ok(ReconstructiveComponent::new(
        RuntimeComponentKind::ExecutionEnvironment,
        environment.codec_revision(),
        composed,
    )?)
}

/// A registry whose one registration binds the retired JavaScript marker, in
/// the codec of `checkpoint`'s registry.
fn marker_registry(checkpoint: &RuntimeCheckpoint) -> TestResult<ReconstructiveComponent> {
    let mut marker = ToolRegistryBuilder::default();
    marker.register(ToolRegistration::new(
        RegisteredToolId::new("plakous.product-javascript-composition.run-marker.v1")?,
        ToolExecutorId::new(PRODUCT_JAVASCRIPT_DRIVER_MARKER_EXECUTOR_ID_V1)?,
        ToolExecutorBindingIdentity::new(1, &[b"marker-binding"])?,
        ToolDefinition::new(
            ToolName::new("exec_js")?,
            "1.0.0",
            "Retired composition marker.",
            ToolInputContract::structured(json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }))?,
            ToolOutputContract::model_content(128, 1_048_576)?,
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )?,
        Arc::new(plakous_test_support::ScriptedTool::new([])),
    ))?;
    let descriptor = FrozenToolRegistryDescriptor::capture(&marker.freeze())?;
    let revision = checkpoint.manifest().tools().registry().codec_revision();
    let bytes = if revision == TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION {
        descriptor.encode_v2()?
    } else {
        descriptor.encode_v1()?
    };
    Ok(ReconstructiveComponent::new(
        RuntimeComponentKind::ToolRegistry,
        revision,
        bytes,
    )?)
}

/// Writes `checkpoint` as the head of a fresh store, reads it back, and opens
/// it with this build's Direct builder.
async fn store_and_open(
    workspace: &Arc<WorkspacePolicy>,
    checkpoint: &RuntimeCheckpoint,
) -> TestResult<(RuntimeCheckpoint, Result<DurableRuntimeOpen, AgentError>)> {
    let bundle = RuntimeCheckpointCodec::bundle(checkpoint, None)?;
    let topology = checkpoint.manifest().topology();
    let address =
        DurableSessionAddress::new(topology.session_id, topology.branch_id, checkpoint.id());
    let store = Arc::new(TestCreateStore::default());
    let created = store
        .create(CreateSession::new(
            address.session(),
            Timestamp::new(10, 0)?,
            RunId::try_from(uuid::Uuid::from_u128(41_001))?,
            NonZeroU64::new(30).ok_or("lease")?,
            bundle.clone(),
        ))
        .await?;
    store.release(created.lease().clone()).await?;
    let loaded = store.load_branch(address.session(), "read").await?;
    let read = RuntimeCheckpointCodec::materialize(loaded.checkpoint().bundle())?;
    assert_eq!(
        RuntimeCheckpointCodec::bundle(&read, None)?,
        bundle,
        "the stored session reads back byte for byte"
    );
    let sessions = DurableSessionRuntime::current(
        store,
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let opened = sessions
        .open(
            "open:retired-composition",
            address,
            builder(Arc::clone(workspace), ToolPresentationMode::Direct)?,
        )
        .await;
    Ok((read, opened))
}

#[tokio::test]
async fn retired_composition_sessions_read_but_reopen_as_incompatible() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (created, direct) = genesis(&workspace, ToolPresentationMode::Direct).await?;
    created?;

    let (read, opened) = store_and_open(&workspace, &direct).await?;
    assert_eq!(read, direct);
    let DurableRuntimeOpen::Opened(agent) = opened? else {
        return Err("a quiescent Direct session reopened as recovery".into());
    };
    assert_eq!(
        agent.checkpoint().manifest().tools(),
        direct.manifest().tools(),
        "a Direct reopen keeps the frozen tool-runtime bytes"
    );
    agent.shutdown().await?;

    // This build creates no session it would refuse to reopen.
    let mut retired = Vec::new();
    for (case, mode) in [
        (
            "LocalComposition tool mode",
            ToolPresentationMode::LocalComposition,
        ),
        (
            "LocalCompositionOnly tool mode",
            ToolPresentationMode::LocalCompositionOnly,
        ),
    ] {
        let (created, checkpoint) = genesis(&workspace, mode).await?;
        assert_eq!(
            created.err().map(|error| error.kind()),
            Some(AgentErrorKind::IncompatibleSession),
            "{case}"
        );
        retired.push((case, checkpoint));
    }
    retired.extend([
        (
            "attachment environment suffix",
            with_tools(&direct, None, Some(composition_environment(&direct)?))?,
        ),
        (
            "composition marker registry",
            with_tools(&direct, Some(marker_registry(&direct)?), None)?,
        ),
    ]);
    for (case, checkpoint) in retired {
        let (read, opened) = store_and_open(&workspace, &checkpoint).await?;
        assert_eq!(read, checkpoint, "{case}: the session stays readable");
        let error = opened
            .err()
            .ok_or_else(|| format!("{case}: a retired session reopened"))?;
        assert_eq!(error.kind(), AgentErrorKind::IncompatibleSession, "{case}");
    }
    Ok(())
}
