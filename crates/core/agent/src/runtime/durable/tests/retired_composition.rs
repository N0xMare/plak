//! A session whose provider configuration names a retired local-composition
//! tool mode stays readable, and its create and reopen return
//! `IncompatibleSession`; a Direct session reopens from the exact stored bytes.

use super::*;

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
) -> TestResult<(Result<(), AgentError>, DriverState)> {
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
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
        .live
        .clone()
        .ok_or("the create published no genesis")?;
    Ok((created, DriverState::from_rows(&stored)?))
}

/// Writes `checkpoint` as the head of a fresh store, reads it back, and opens
/// it with this build's Direct builder.
async fn store_and_open(
    workspace: &Arc<WorkspacePolicy>,
    checkpoint: &DriverState,
) -> TestResult<(DriverState, Result<DurableRuntimeOpen, AgentError>)> {
    let topology = checkpoint.topology();
    let address =
        DurableSessionAddress::new(topology.session_id, topology.branch_id, checkpoint.id());
    let store = Arc::new(TestCreateStore::default());
    store
        .create(crate::session::row_store::NewSession {
            session: topology.session_id,
            branch: topology.branch_id,
            genesis: checkpoint.id(),
            durability: checkpoint.durability(),
            created_at: Timestamp::new(10, 0)?,
            origin: crate::session::LineOrigin::Created,
            binding: checkpoint.binding_bytes()?,
            context: checkpoint.context_bytes()?,
            items: Vec::new(),
            rows: checkpoint.auxiliary_rows(None)?,
            facts: crate::feed::facts::genesis_facts("create:retired-composition", checkpoint),
        })
        .await?;
    let loaded = store.open(topology.session_id).await?;
    let read = DriverState::from_rows(&loaded)?;
    assert_eq!(read.binding_bytes()?, loaded.session.binding);
    assert_eq!(read.context_bytes()?, loaded.session.context);
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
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
        agent.checkpoint().tools(),
        direct.tools(),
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
