use super::*;
use crate::runtime::ToolPresentation;
use plakous_model::{
    CallId, CancellationToken, DigestDomain, IntegrationClass, RunId, ToolCallState,
    ToolCorrelation, ToolExecutionOwner, ToolName, TurnId,
};
use plakous_tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, JobConfig,
    ProviderModelProjectionIdentityV2, ToolInvocationRequest, ToolOutcome, ToolPack,
    ToolRegistryBuilder,
};
use uuid::Uuid;

#[tokio::test]
async fn malformed_effect_success_is_unresolved_only_after_dispatch()
-> Result<(), Box<dyn std::error::Error>> {
    let mut registry = ToolRegistryBuilder::default();
    for registration in
        Arc::new(plakous::tools::ProcessSessionTools::posix_sh()?).registrations()?
    {
        registry.register(registration)?;
    }
    let packs: Vec<Arc<dyn ToolPack>> = vec![Arc::new(plakous::tools::ProcessToolPack::menu_only(
        JobConfig::default(),
    ))];
    let target = ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        "test.responses",
        "test.route",
        "test.profile.r1",
        "responses-family",
        "exact-model",
        "exact-model",
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"effect-presentation"],
        )?)?)?,
        2,
    )?;
    let projection =
        plakous_tools::compile_over(&packs, registry.freeze(), target)?.into_projection();
    let presentation = ToolPresentation::V2(Arc::new(projection));
    let run = RunId::try_from(Uuid::from_u128(1))?;
    let workspace = tempfile::tempdir()?;
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(run),
        workspace.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    let id = CallId::try_from(Uuid::from_u128(2))?;
    let name = ToolName::new("bash")?;
    let input = r#"{"command":"printf ok"}"#;
    let call = ToolCallBlock::new(
        id,
        name.clone(),
        ToolExecutionOwner::Local,
        ToolCallState::Requested,
        ToolCorrelation::default(),
        input,
    )?;
    let prepared = presentation.prepare(
        ToolInvocationRequest::new(
            run,
            TurnId::try_from(Uuid::from_u128(3))?,
            AttemptId::try_from(Uuid::from_u128(4))?,
            id,
            name,
            ToolCorrelation::default(),
            input,
        ),
        &environment,
    )?;
    let entry = EntryId::try_from(Uuid::from_u128(5))?;
    for dispatched in [true, false] {
        let mut outcome = Ok(ToolOutcome::success_text("malformed process result")?);
        let result = present_effect_result(
            &mut outcome,
            &presentation,
            prepared.projection_receipt.as_ref(),
            &prepared.invocation,
            &call,
            dispatched,
            (&environment, &CancellationToken::new()),
        )
        .await;
        let Err(error) = &result else {
            return Err("accepted malformed projection".into());
        };
        assert_eq!(error.kind() == AgentErrorKind::OutcomeUnknown, dispatched);
        let phase = tool_operation_terminal_phase(&result, dispatched, entry)?;
        assert_eq!(
            matches!(
                phase,
                Phase::Call(CallPhase::Unresolved(CallUnobserved::Reported {
                    result: Err(_),
                    ..
                }))
            ),
            dispatched
        );
    }
    Ok(())
}
