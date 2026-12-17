//! Managed final responses with provider state for the finalization crash cut.

use plakous::model::{
    CapacityCertificate, CapacityRule, ContentBlock, ContextContract, ContextEvidenceSource,
    CountCertificateKind, EvidenceFreshness, MeasurementCertificate, ModelResponse, OpaqueBlock,
    OpaqueFallback, ReplayEnvelope, ReplayKindId, ReplayScope, ResolvedModelDescriptor,
    ValidatedRequestPlan,
};
use plakous_model::{ProviderState, ProviderStateKind, StandardIntegrationAuthority};

use crate::fixture::{HarnessResult, descriptor_with_projected_input, fixture_time};

pub(super) fn artifact_fixture_descriptor(
    account: &[u8],
    maximum: u64,
) -> HarnessResult<ResolvedModelDescriptor> {
    let base = descriptor_with_projected_input(account, maximum)?;
    let authority = StandardIntegrationAuthority::release_owned();
    let freshness = EvidenceFreshness::new(fixture_time()?, None)?;
    let contract = ContextContract::new(
        base.protocol().clone(),
        "offline-loopback-accounting-v1",
        "offline-loopback-projection-v1",
        "offline-loopback-output-reservation-v1",
        CapacityCertificate::new(
            &authority,
            "offline-loopback-capacity",
            "exact-v1",
            ContextEvidenceSource::BuiltInCatalog,
            CapacityRule::SharedWindow {
                total: plakous::model::SafeLimit::Exact(maximum),
            },
            None,
            freshness,
        )?,
        vec![MeasurementCertificate::standard(
            &authority,
            "offline-loopback-byte-counter",
            "exact-v1",
            "complete-loopback-wire",
            "byte-tokenizer-v1",
            ContextEvidenceSource::BuiltInCatalog,
            CountCertificateKind::ExactTokenizer,
            None,
            freshness,
        )?],
    )?;
    Ok(ResolvedModelDescriptor::new(
        &authority,
        base.protocol().clone(),
        base.route().clone(),
        base.requested_model().clone(),
        None,
        base.model_family().cloned(),
        base.profile().clone(),
        base.capabilities().clone(),
    )
    .with_context_contract(contract))
}

pub(super) fn seal_fixture_artifact(
    plan: &ValidatedRequestPlan,
    response: &ModelResponse,
) -> Result<ModelResponse, plakous::model::ModelError> {
    seal(plan, response).map_err(|error| {
        plakous::model::ModelError::new(
            plakous::model::ModelErrorKind::InvalidEvent,
            error.to_string(),
        )
    })
}

fn seal(plan: &ValidatedRequestPlan, response: &ModelResponse) -> HarnessResult<ModelResponse> {
    let mut output = response.output().to_vec();
    let first = output.first().ok_or("missing final output")?;
    let native_text = ReplayEnvelope::new(
        plakous::model::ProtocolId::new("offline.loopback.responses")?,
        None,
        ReplayScope::Protocol,
        ReplayKindId::new("message")?,
        1,
        plakous::model::DataClassification::Sensitive,
        serde_json::value::RawValue::from_string(
            serde_json::json!({"type": "message", "text": "fixture final"}).to_string(),
        )?,
    )?;
    let reasoning_bytes = serde_json::value::RawValue::from_string(
        serde_json::json!({"type": "reasoning", "encrypted_content": "fixture-encrypted-reasoning"}).to_string(),
    )?;
    let envelope = ReplayEnvelope::new(
        plakous::model::ProtocolId::new("offline.loopback.responses")?,
        None,
        ReplayScope::Protocol,
        ReplayKindId::new("reasoning")?,
        1,
        plakous::model::DataClassification::Sensitive,
        reasoning_bytes,
    )?;
    let mut blocks = vec![
        ContentBlock::Reasoning(plakous::model::ReasoningBlock::new(
            plakous::model::ReasoningVisibility::Visible,
            Some("fixture thought".to_owned()),
            Some(envelope.clone()),
        )?),
        ContentBlock::Opaque(OpaqueBlock::new(
            envelope,
            OpaqueFallback::CompatibleReplay,
        )?),
    ];
    blocks.extend(first.blocks().iter().cloned());
    if response.finish().reason() == plakous::model::FinishReason::Stop {
        blocks.push(ContentBlock::Opaque(OpaqueBlock::new(
            native_text,
            OpaqueFallback::CompatibleReplay,
        )?));
    }
    output[0] = plakous::model::ConversationItem::new(
        first.id(),
        first.actor(),
        blocks,
        first.provenance(),
    )?;
    let response = ModelResponse::new(
        output,
        response.finish().clone(),
        response.usage(),
        response.response_id().map(str::to_owned),
        response.plan_digest(),
    )
    .with_metadata(response.metadata().clone());
    let attempt = plan.request().metadata().attempt_id();
    Ok(response.with_provider_state(ProviderState::new(
        ProviderStateKind::new("responses")?,
        1,
        format!("fixture-encrypted-native-{attempt}").into_bytes(),
    )?))
}
