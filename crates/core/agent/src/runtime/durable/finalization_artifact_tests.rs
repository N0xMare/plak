//! A recovered finish promotes the same family artifact the live finish did.

use super::*;
use crate::runtime::durable::turn_recovery::local_terminal_recovery_fold;
use crate::runtime::terminal::{
    PendingTerminalResultRecord, checkpoint_root_terminal_result, decode_pending_terminal_record,
};

/// The pending terminal record the live driver committed for a root, as the
/// bytes recovery synthesizes: the consequence commit finalizes the root in
/// the commit that records it, so it is read back from the finalized record.
fn live_pending_terminal(record: &DurableOperationRecord) -> Option<Vec<u8>> {
    if !matches!(record.kind(), DurableOperationKind::Command { .. }) {
        return None;
    }
    match record.state() {
        DurableOperationState::Completed(evidence) => {
            decode_pending_terminal_record(evidence.bytes()).map(|_| evidence.bytes().to_vec())
        }
        DurableOperationState::Finalized(evidence) => {
            let terminal = read_terminal_result_record(evidence.bytes()).ok()?;
            encode_pending_terminal_record(PendingTerminalResultRecord {
                remedy: terminal.remedy,
                version: terminal.version,
                command_id: terminal.command_id,
                turn_id: terminal.turn_id,
                operation_id: terminal.operation_id,
                outcome: terminal.outcome,
                usage: terminal.usage,
            })
            .ok()
        }
        _ => None,
    }
}

struct ArtifactFixture {
    _directory: tempfile::TempDir,
    workspace: Arc<WorkspacePolicy>,
    model: Arc<ArtifactModel>,
    store: Arc<TestCreateStore>,
    sessions: DurableSessionRuntime,
    result: Arc<TurnResult>,
    saved: CreateStoreState,
}

impl ArtifactFixture {
    fn builder_parts(
        workspace: &Arc<WorkspacePolicy>,
        model: &Arc<ArtifactModel>,
    ) -> TestResult<AgentBuilder> {
        let (registry, _) = session_update_registry(SessionUpdateFixtureMode::Active)?;
        session_update_builder(workspace.clone(), model.clone(), registry)
    }
    fn cuts(&self) -> Vec<StoredCheckpoint> {
        self.saved
            .stored_commits
            .values()
            .filter(|stored| {
                local_terminal_recovery_fold(stored.checkpoint())
                    .is_ok_and(|fold| !fold.output.is_empty())
            })
            .cloned()
            .collect()
    }
    async fn new(candidate_calls: usize) -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let descriptor = durable_test_descriptor("test.route")?;
        let mut model = ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            candidate_calls,
            0xE8C_000,
            false,
        )
        .with_tool_first()
        .with_report_usage();
        model.response_provenance = true;
        let model = Arc::new(model);
        let store = Arc::new(TestCreateStore::default());
        let sessions = DurableSessionRuntime::current(
            store.clone(),
            RuntimeDurability::Required,
            NonZeroU64::new(30).ok_or("lease")?,
        )?;
        let agent = sessions
            .create(
                "create:artifact-finalization",
                Self::builder_parts(&workspace, &model)?,
            )
            .await?;
        let command = CommandId::new("start:artifact-finalization")?;
        let result = agent
            .start(command.clone(), "complete with native thinking")
            .await?
            .into_result()
            .ok_or("result")?
            .result()
            .await?;
        agent.shutdown().await?;
        let saved = lock_mutex(&store.state).clone();
        Ok(Self {
            _directory: directory,
            workspace,
            model,
            store,
            sessions,
            result,
            saved,
        })
    }
}

async fn artifact_finalization_parity(candidate_calls: usize) -> TestResult {
    let fixture = ArtifactFixture::new(candidate_calls).await?;
    let ArtifactFixture {
        workspace,
        model,
        store,
        sessions,
        result,
        saved,
        ..
    } = &fixture;
    let command = CommandId::new("start:artifact-finalization")?;
    let builder = || ArtifactFixture::builder_parts(workspace, model);
    let response = result.response().ok_or("live response")?;
    let live = result.checkpoint();
    let live_artifact = live.manifest().family_artifact();
    assert!(super::super::turn_recovery::root_turn_closure_for_test(live)?.is_none());
    assert_eq!(live_artifact.is_some(), candidate_calls == 2);
    if let Some(artifact) = live_artifact {
        assert_eq!(artifact.family(), "responses");
    }
    let cuts = fixture.cuts();
    // The decision commit, and the two later heads a live process session
    // leaves before the consequence commit: every one is the finish row.
    assert_eq!(
        cuts.len(),
        3,
        "each cut between the decision and the consequence commit must close"
    );
    for stored in cuts {
        let checkpoint = stored.checkpoint();
        let closure = super::super::turn_recovery::root_turn_closure_for_test(checkpoint)?
            .ok_or("root closure")?;
        let fold = local_terminal_recovery_fold(checkpoint)?;
        assert_eq!(
            matches!(
                closure,
                super::super::turn_recovery::RootClosure::Complete(_)
            ),
            fold.synthesized.is_some()
        );
        assert_eq!(fold.family_artifact.as_ref(), live_artifact);
        if let Some((_, evidence)) = &fold.synthesized {
            let pending = decode_pending_terminal_record(evidence.bytes()).ok_or("terminal")?;
            assert_eq!(pending.usage, result.usage());
            assert!(
                matches!(pending.outcome, DurableTerminalOutcome::Completed(ref value) if value == response)
            );
            let live_pending = saved
                .stored_commits
                .values()
                .flat_map(|item| item.checkpoint().manifest().ledger().operations())
                .find_map(live_pending_terminal)
                .ok_or("live pending")?;
            assert_eq!(evidence.bytes(), live_pending.as_slice());
        }
        let topology = checkpoint.manifest().topology();
        let source =
            DurableSessionAddress::new(topology.session_id, topology.branch_id, checkpoint.id());
        let head = BranchHead::from_store(
            source.session(),
            BranchRevision::from_store(topology.branch_revision),
            stored.reference(),
        );
        {
            let mut state = lock_mutex(&store.state);
            *state = (*saved).clone();
            state.loaded = Some(crate::LoadedBranch::from_store(
                saved.loaded.as_ref().ok_or("saved branch")?.session(),
                head,
                stored.clone(),
            ));
            state.stored = Some(stored.clone());
            state.active_lease = None;
            state.released_lease = None;
        }
        let DurableRuntimeOpen::Opened(reopened) = sessions
            .open("open:artifact-finalization", source, builder()?)
            .await?
        else {
            return Err("artifact finalization refused".into());
        };
        let recovered = reopened.checkpoint();
        assert_eq!(
            recovered.manifest().lifecycle(),
            &RuntimeLifecycle::Quiescent
        );
        assert_eq!(
            recovered.manifest().canonical().history(),
            live.manifest().canonical().history()
        );
        assert_eq!(recovered.manifest().family_artifact(), live_artifact);
        assert_eq!(
            recovered
                .manifest()
                .family_artifact()
                .map(crate::FamilyArtifact::bytes),
            live_artifact.map(crate::FamilyArtifact::bytes)
        );
        let terminal =
            checkpoint_root_terminal_result(&recovered, &command)?.ok_or("recovered terminal")?;
        assert_eq!(terminal.response(), Some(response));
        assert_eq!(
            serde_json::to_vec(&terminal.response())?,
            serde_json::to_vec(&Some(response))?
        );
        assert_eq!(
            recovered
                .manifest()
                .family_artifact()
                .map(|value| value.binding_component().bytes()),
            live_artifact.map(|value| value.binding_component().bytes())
        );
        assert_eq!(terminal.usage(), result.usage());
        reopened.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovered_finish_promotes_the_live_family_artifact() -> TestResult {
    artifact_finalization_parity(2).await
}

#[tokio::test]
async fn recovered_finish_clears_a_sealed_prior_artifact_like_live() -> TestResult {
    artifact_finalization_parity(1).await
}
