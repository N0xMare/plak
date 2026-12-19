use super::*;

async fn round_limit_after_assistant_continuations(durable: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = Arc::new(
        ArtifactModel::new(descriptor, authority, 3, 9_800, false)
            .with_assistant_continuations([0, 1, 2]),
    );
    let config = AgentConfig::default().with_max_model_rounds(2);
    let agent = if durable {
        let sessions = DurableSessionRuntime::current(
            Arc::new(TestCreateStore::default()),
            RuntimeDurability::Required,
        )?;
        sessions
            .create(
                "create:round-limit-after-continuations",
                durable_artifact_test_builder(workspace, Arc::clone(&model)).config(config),
            )
            .await?
    } else {
        artifact_test_builder(workspace, Arc::clone(&model))
            .config(config)
            .build()?
    };
    let result = agent
        .prompt("bounded continuations")
        .await?
        .result()
        .await?;
    let TurnResultOutcome::Failed(error) = result.outcome() else {
        return Err(format!("expected RoundLimit, got {:?}", result.outcome()).into());
    };
    assert_eq!(error.kind(), AgentErrorKind::RoundLimit, "{error:?}");
    assert_eq!(error.store_error(), None);
    assert_eq!(model.calls.load(Ordering::Acquire), 3);
    let checkpoint = result.checkpoint();
    assert!(matches!(
        checkpoint.lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn round_classifier_driver_round_limit_after_continuations_memory() -> TestResult {
    round_limit_after_assistant_continuations(false).await
}

#[tokio::test]
async fn round_classifier_driver_round_limit_after_continuations_durable() -> TestResult {
    round_limit_after_assistant_continuations(true).await
}
