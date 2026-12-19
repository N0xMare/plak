use std::collections::BTreeMap;
use std::num::NonZeroU32;
use uuid::Uuid;

use super::*;
use plakous_model::{
    AttemptId, CancellationToken, Capability, CapabilityConstraints, CapabilitySet,
    CapacityCertificate, CapacityRule, ContextContract, ContextEvidenceSource, ConversationView,
    CountCertificateKind, DigestDomain, EvidenceFreshness, FactProvenance, FactSource,
    FeatureSupport, GenerationLimits, MeasurementCertificate, ModelAdapterProfileId, ModelId,
    ProtocolId, RequestMetadata, RouteId, RunId, Support, Timestamp, TurnId, ValidationMode,
};

fn context_contract() -> ContextContract {
    let freshness = EvidenceFreshness::new(Timestamp::new(1, 0).expect("observed timestamp"), None)
        .expect("context freshness");
    let class = RuntimeModelAuthority::authority_class_for(
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"script-account"]).expect("account"),
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"script-credential"]).expect("credential"),
    )
    .expect("authority class");
    let declaration = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"scripted-declaration"])
        .expect("declaration");
    ContextContract::new(
        ProtocolId::new("test-protocol").expect("protocol family"),
        "scripted-accounting-v1",
        "scripted-projection-v1",
        "scripted-reservation-v1",
        CapacityCertificate::custom_envelope(
            "scripted-capacity",
            "scripted-capacity-v1",
            CapacityRule::ProviderReservedInput {
                reported_context_window: None,
                maximum_projected_input: 1_000,
                auto_compact_input: None,
            },
            class,
            freshness,
            declaration,
            "scripted-declaration-v1",
        )
        .expect("capacity certificate"),
        vec![
            MeasurementCertificate::new(
                "scripted-counter",
                "scripted-exact-v1",
                "scripted-complete-projection",
                "scripted-method-v1",
                ContextEvidenceSource::CallerDeclaration,
                CountCertificateKind::CustomEnvelopeUpperBound { declaration },
                Some(class),
                freshness,
            )
            .expect("measurement certificate"),
        ],
    )
    .expect("context contract")
}

fn context_observation() -> CountObservation {
    CountObservation::new("scripted-counter", "scripted-exact-v1", 64).expect("context observation")
}

fn descriptor() -> Result<ResolvedModelDescriptor, plakous_model::IdentityError> {
    let observed_at = Timestamp::new(1, 0)?;
    let mut features = BTreeMap::new();
    features.insert(
        Capability::Streaming,
        FeatureSupport::new(
            Support::Native,
            CapabilityConstraints::default(),
            FactProvenance::new(FactSource::TestFixture, observed_at, None),
        ),
    );
    Ok(ResolvedModelDescriptor::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        ProtocolId::new("test-protocol")?,
        RouteId::new("test-route")?,
        ModelId::new("test-model")?,
        None,
        None,
        ModelAdapterProfileId::new("test-profile")?,
        CapabilitySet::new(features, BTreeMap::new()),
    )
    .with_context_contract(context_contract()))
}

fn request(value: u128) -> Result<ModelRequest, Box<dyn std::error::Error>> {
    let selected = serde_json::from_value(serde_json::to_value(Digest::sha256(
        DigestDomain::SelectedProviderConfiguration,
        5,
        &[b"scripted-test-selected"],
    )?)?)?;
    let effective = serde_json::from_value(serde_json::to_value(Digest::sha256(
        DigestDomain::EffectiveProviderConfiguration,
        5,
        &[b"scripted-test-effective"],
    )?)?)?;
    Ok(ModelRequest::builder(
        selected,
        effective,
        ConversationView::default(),
        RequestMetadata::for_turn(
            RunId::try_from(Uuid::from_u128(value))?,
            TurnId::try_from(Uuid::from_u128(value + 1))?,
            AttemptId::try_from(Uuid::from_u128(value + 2))?,
            Timestamp::new(1, 0)?,
        ),
    )
    .limits(GenerationLimits::new(NonZeroU32::new(128), Vec::new())?)
    .build()?)
}

fn authority(
    descriptor: &ResolvedModelDescriptor,
) -> Result<RuntimeModelAuthority, Box<dyn std::error::Error>> {
    let account = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"script-account"])?;
    let credential = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"script-credential"])?;
    Ok(RuntimeModelAuthority::new(
        descriptor,
        account,
        credential,
        1,
        Timestamp::new(1, 0)?,
        None,
    )?)
}

fn model(
    descriptor: ResolvedModelDescriptor,
    scenarios: impl IntoIterator<Item = ModelScenario>,
) -> Result<Arc<ScriptedModel>, Box<dyn std::error::Error>> {
    let authority = authority(&descriptor)?;
    Ok(Arc::new(
        ScriptedModel::new(descriptor, scenarios)
            .with_runtime_authority(authority)
            .with_context_observation(context_observation()),
    ))
}

fn prepare(
    model: &Arc<ScriptedModel>,
    request: ModelRequest,
) -> Result<(AttemptId, Digest, PreparedModelCall), Box<dyn std::error::Error>> {
    let attempt = request.metadata().attempt_id();
    let plan = model
        .descriptor()
        .validate_request(request, ValidationMode::Strict)?;
    let digest = plan.digest();
    let authority = model
        .runtime_authority
        .clone()
        .ok_or("scripted test authority missing")?;
    let prepared = Arc::clone(model).prepare_call(
        plan,
        ModelPreparationContext::new(authority, Timestamp::new(1, 0)?),
    )?;
    Ok((attempt, digest, prepared))
}

fn context(attempt: AttemptId, token: CancellationToken) -> ModelCallContext {
    ModelCallContext::new(attempt, token, None)
}

#[test]
fn expected_request_mismatch_is_typed_and_redacted() -> Result<(), Box<dyn std::error::Error>> {
    let model = model(
        descriptor()?,
        [ModelScenario::new(
            ExpectedRequest::Exact(Box::new(request(10)?)),
            ScenarioStart::Immediate,
            vec![],
        )],
    )?;
    let (attempt, _, prepared) = prepare(&model, request(20)?)?;
    let result =
        futures::executor::block_on(prepared.start(context(attempt, CancellationToken::new())));
    let error = result.err();
    assert_eq!(
        error.as_ref().map(ModelError::kind),
        Some(ModelErrorKind::ExpectedRequestMismatch)
    );
    assert!(
        !error
            .as_ref()
            .is_some_and(|error| error.message().contains("ConversationView"))
    );
    assert_eq!(model.remaining_scenarios(), 1);
    Ok(())
}

#[test]
fn cancellation_before_connect_is_terminal() -> Result<(), Box<dyn std::error::Error>> {
    let token = CancellationToken::new();
    token.cancel();
    let model = model(
        descriptor()?,
        [ModelScenario::new(
            ExpectedRequest::Any,
            ScenarioStart::Immediate,
            vec![],
        )],
    )?;
    let (attempt, _, prepared) = prepare(&model, request(10)?)?;
    let result = futures::executor::block_on(prepared.start(context(attempt, token)));
    assert_eq!(
        result.err().as_ref().map(ModelError::kind),
        Some(ModelErrorKind::Cancelled)
    );
    Ok(())
}

#[test]
fn drop_before_start_has_no_dispatch_or_scenario_consumption()
-> Result<(), Box<dyn std::error::Error>> {
    let model = model(
        descriptor()?,
        [ModelScenario::new(
            ExpectedRequest::Any,
            ScenarioStart::Immediate,
            vec![ScenarioStep::Eof],
        )],
    )?;
    let (_, _, prepared) = prepare(&model, request(10)?)?;
    drop(prepared);
    assert_eq!(model.captured_records(), [] as [PreparedCallRecord; 0]);
    assert_eq!(model.remaining_scenarios(), 1);
    Ok(())
}

#[test]
fn prepared_call_is_non_clone_and_consumed_once() -> Result<(), Box<dyn std::error::Error>> {
    trait AmbiguousIfClone<A> {
        fn marker() {}
    }
    impl<T: ?Sized> AmbiguousIfClone<()> for T {}
    impl<T: Clone> AmbiguousIfClone<u8> for T {}
    let _ = <PreparedModelCall as AmbiguousIfClone<_>>::marker;

    let model = model(
        descriptor()?,
        [ModelScenario::new(
            ExpectedRequest::Any,
            ScenarioStart::Immediate,
            vec![ScenarioStep::Eof],
        )],
    )?;
    let (attempt, _, prepared) = prepare(&model, request(10)?)?;
    let _stream =
        futures::executor::block_on(prepared.start(context(attempt, CancellationToken::new())))?;
    assert_eq!(model.captured_records().len(), 1);
    assert_eq!(model.remaining_scenarios(), 0);
    Ok(())
}

#[test]
fn prepared_output_limit_can_be_smaller_than_the_request_bound()
-> Result<(), Box<dyn std::error::Error>> {
    let wire = NonZeroU32::new(64).ok_or("nonzero wire limit")?;
    let descriptor = descriptor()?;
    let request = request(10)?;
    assert_eq!(
        request.limits().max_output_tokens().map(NonZeroU32::get),
        Some(128)
    );
    let overridden = Arc::new(
        ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority(&descriptor)?)
            .with_context_observation(context_observation())
            .with_prepared_output_limit(wire),
    );
    let (_, _, prepared) = prepare(&overridden, request.clone())?;
    assert_eq!(
        prepared
            .record()
            .projection()
            .output_limit()
            .map(PreparedOutputLimit::tokens),
        Some(wire)
    );
    let baseline = Arc::new(
        ScriptedModel::new(descriptor.clone(), [])
            .with_runtime_authority(authority(&descriptor)?)
            .with_context_observation(context_observation()),
    );
    let (_, _, prepared) = prepare(&baseline, request)?;
    assert_eq!(
        prepared
            .record()
            .projection()
            .output_limit()
            .map(PreparedOutputLimit::tokens)
            .map(NonZeroU32::get),
        Some(128)
    );
    Ok(())
}

#[test]
fn inert_record_roundtrip_cannot_dispatch() -> Result<(), Box<dyn std::error::Error>> {
    let expected = request(10)?;
    let model = model(
        descriptor()?,
        [ModelScenario::new(
            ExpectedRequest::Exact(Box::new(expected.clone())),
            ScenarioStart::Immediate,
            vec![ScenarioStep::Eof],
        )],
    )?;
    let plan = model
        .descriptor()
        .validate_request(expected.clone(), ValidationMode::Strict)?;
    let (attempt, digest, prepared) = prepare(&model, expected)?;
    let encoded = serde_json::to_vec(prepared.record())?;
    let wire: serde_json::Value = serde_json::from_slice(&encoded)?;
    assert_eq!(wire.get("recovery_locator"), Some(&serde_json::Value::Null));
    assert_eq!(
        wire["projection"].get("active_artifact"),
        Some(&serde_json::Value::Null)
    );
    let decoded: PreparedCallRecord = serde_json::from_slice(&encoded)?;
    let cloned = decoded.clone();
    assert_eq!(decoded, cloned);
    decoded.revalidate(model.descriptor(), &plan, Timestamp::new(1, 0)?)?;
    assert_eq!(model.captured_records(), [] as [PreparedCallRecord; 0]);
    assert_eq!(model.remaining_scenarios(), 1);
    let _stream =
        futures::executor::block_on(prepared.start(context(attempt, CancellationToken::new())))?;
    assert_eq!(model.captured_plans()[0].digest(), digest);
    Ok(())
}

#[test]
fn start_rejects_foreign_plan_before_consuming_scenario() -> Result<(), Box<dyn std::error::Error>>
{
    let first_descriptor = descriptor()?;
    let second_descriptor = ResolvedModelDescriptor::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        first_descriptor.protocol().clone(),
        RouteId::new("other-route")?,
        first_descriptor.requested_model().clone(),
        None,
        None,
        first_descriptor.profile().clone(),
        first_descriptor.capabilities().clone(),
    );
    let foreign_plan = second_descriptor.validate_request(request(10)?, ValidationMode::Strict)?;
    let model = model(
        first_descriptor,
        [ModelScenario::new(
            ExpectedRequest::Any,
            ScenarioStart::Immediate,
            vec![ScenarioStep::Eof],
        )],
    )?;
    let authority = model
        .runtime_authority
        .clone()
        .ok_or("scripted test authority missing")?;
    let result = Arc::clone(&model).prepare_call(
        foreign_plan,
        ModelPreparationContext::new(authority, Timestamp::new(1, 0)?),
    );
    assert!(matches!(result, Err(ModelPreparationError::Validation(_))));
    assert_eq!(model.remaining_scenarios(), 1);
    Ok(())
}
