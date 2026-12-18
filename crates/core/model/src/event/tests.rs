use super::*;
#[test]
fn unreachable_retry_names_the_network_wait_without_changing_incomplete_text() {
    let retry = ModelRetry::new(
        5,
        12,
        std::time::Duration::from_secs(16),
        ModelRetryCause::Connect,
        false,
        "transport detail",
    )
    .with_loss(ModelRetryLoss {
        transport_phase: Some(ModelRetryPhase::Connect),
        ..ModelRetryLoss::default()
    });
    assert_eq!(
        retry.human_cause(),
        "provider unreachable (could not connect to the provider (nothing was sent)); waiting for network, try 5 in 16s"
    );
    let incomplete = retry.with_loss(ModelRetryLoss {
        transport_phase: Some(ModelRetryPhase::RequestWrite),
        ..ModelRetryLoss::default()
    });
    assert!(!incomplete.human_cause().contains("waiting for network"));
    let declined = incomplete.with_loss(ModelRetryLoss {
        transport_phase: Some(ModelRetryPhase::Connect),
        declined_reason: Some(ModelRetryDeclineReason::Budget),
        ..ModelRetryLoss::default()
    });
    assert!(!declined.human_cause().contains("waiting for network"));
}

use crate::{
    DataClassification, DigestDomain, IdentityError, MAX_MODEL_PROVIDER_REQUEST_ID_BYTES,
    ProtocolId, RefusalBlock, ReplayKindId, ReplayScope, TextBlock,
};
use uuid::Uuid;

#[test]
fn retry_request_logging_facts_are_ephemeral_and_exclude_queries() {
    let plain = ModelRetry::new(
        2,
        4,
        std::time::Duration::ZERO,
        ModelRetryCause::RecordRejectedInTransit,
        false,
        "peer_rejected_record",
    );
    let logged =
        plain
            .clone()
            .with_request("fixture.invalid", "/v1/messages?private=hidden", 4_194_304);
    assert_eq!(
        logged.request(),
        Some(("fixture.invalid", "/v1/messages", 4_194_304))
    );
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        serde_json::to_value(&logged).unwrap()
    );
    let decoded: ModelRetry =
        serde_json::from_value(serde_json::to_value(logged).unwrap()).unwrap();
    assert_eq!(decoded.request(), None);
    assert_eq!(decoded.cause().kind(), "record_rejected_in_transit");
}

#[test]
fn replay_loss_counts_bytes_and_completed_items_without_retaining_content() {
    let mut loss = ModelRetryLoss::default();
    let location = OutputLocation::new(0, 0);
    loss.observe(&ModelEvent::TextDelta(TextDelta::new(
        location,
        vec![b'a', b'b', b'c'],
    )));
    loss.observe(&ModelEvent::ReasoningDelta(ReasoningDelta::new(
        location,
        vec![0xc3, 0xa9],
    )));
    loss.observe(&ModelEvent::BlockCompleted(BlockCompleted::new(location)));
    assert_eq!(loss.assistant_text_bytes, 3);
    assert_eq!(loss.reasoning_bytes, 2);
    assert_eq!(loss.completed_items, 1);
}

#[test]
fn historical_projection_diagnostic_identity_is_not_serialized()
-> Result<(), Box<dyn std::error::Error>> {
    let identity = Digest::sha256(DigestDomain::HistoryProjection, 1, &[b"transition"])?;
    let generic = ModelDiagnostic::new("configuration transition");
    let typed = ModelDiagnostic::historical_projection(identity, "configuration transition");
    assert_eq!(generic.history_projection_identity(), None);
    assert_eq!(typed.history_projection_identity(), Some(identity));
    let wire = serde_json::to_value(&typed)?;
    assert_eq!(
        wire,
        serde_json::json!({"message": "configuration transition"})
    );
    assert_eq!(wire, serde_json::to_value(&generic)?);
    let restored: ModelDiagnostic = serde_json::from_value(wire)?;
    assert_eq!(restored, generic);
    assert_eq!(restored.history_projection_identity(), None);
    Ok(())
}

fn entry(value: u128) -> Result<EntryId, IdentityError> {
    EntryId::try_from(Uuid::from_u128(value))
}

fn plan_digest() -> Result<Digest, crate::DigestError> {
    Digest::sha256(DigestDomain::RequestPlan, 1, &[b"test-plan"])
}

fn structured_format() -> Result<OutputFormat, Box<dyn std::error::Error>> {
    Ok(OutputFormat::structured(serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
        "additionalProperties": false
    }))?)
}

fn output_response(
    items: Vec<Vec<ContentBlock>>,
) -> Result<ModelResponse, Box<dyn std::error::Error>> {
    output_response_with_finish(items, FinishReason::Stop)
}

/// Landing records each runtime-owned call's canonical name beside the
/// exact name the model called, and its runtime owner; a provider-hosted
/// call keeps its own name and owner.
#[test]
fn landing_records_canonical_names_and_owners_and_keeps_exposed_names()
-> Result<(), Box<dyn std::error::Error>> {
    let call = |id: u128, name: &str, owner: ToolExecutionOwner| {
        ToolCallBlock::new(
            crate::CallId::try_from(Uuid::from_u128(id))?,
            ToolName::new(name)?,
            owner,
            ToolCallState::Requested,
            ToolCorrelation::default(),
            "{}",
        )
        .map(ContentBlock::ToolCall)
        .map_err(Into::<Box<dyn std::error::Error>>::into)
    };
    let hosted = ToolExecutionOwner::ProviderHosted {
        provider_kind: crate::NamespaceId::new("hosted.search")?,
    };
    let github = McpServerId::new("github")?;
    let mcp = ToolExecutionOwner::Mcp {
        server: github.clone(),
    };
    let response = output_response(vec![vec![
        call(1, "edit", ToolExecutionOwner::Local)?,
        call(2, "write", mcp.clone())?,
        call(3, "web_search", hosted.clone())?,
        call(4, "mcp__github__create_issue", ToolExecutionOwner::Local)?,
    ]])?
    .with_canonical_tool_calls(|call| {
        let name = ToolName::new(format!("canonical_{}", call.exposed_name().as_str()))
            .unwrap_or_else(|_| call.exposed_name().clone());
        let server = call
            .exposed_name()
            .as_str()
            .starts_with("mcp__")
            .then(|| github.clone());
        (name, server)
    });
    let calls = response.output()[0]
        .blocks()
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some((
                call.canonical_name().as_str().to_owned(),
                call.exposed_name().as_str().to_owned(),
                call.owner().clone(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            (
                "canonical_edit".to_owned(),
                "edit".to_owned(),
                ToolExecutionOwner::Local
            ),
            (
                "canonical_write".to_owned(),
                "write".to_owned(),
                ToolExecutionOwner::Local
            ),
            ("web_search".to_owned(), "web_search".to_owned(), hosted),
            (
                "canonical_mcp__github__create_issue".to_owned(),
                "mcp__github__create_issue".to_owned(),
                mcp
            ),
        ]
    );
    Ok(())
}

fn output_response_with_finish(
    items: Vec<Vec<ContentBlock>>,
    finish: FinishReason,
) -> Result<ModelResponse, Box<dyn std::error::Error>> {
    let output = items
        .into_iter()
        .enumerate()
        .map(|(index, blocks)| {
            ConversationItem::new(
                entry(100 + u128::try_from(index)?)?,
                Actor::Assistant,
                blocks,
                Provenance::ModelOutput,
            )
            .map_err(Into::into)
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    Ok(ModelResponse::new(
        output,
        FinishDetails::new(finish, None),
        None,
        None,
        plan_digest()?,
    ))
}

fn replay_envelope(payload: &str) -> Result<ReplayEnvelope, Box<dyn std::error::Error>> {
    Ok(ReplayEnvelope::new(
        ProtocolId::new("test-protocol")?,
        None,
        ReplayScope::Protocol,
        ReplayKindId::new("reasoning-signature")?,
        1,
        DataClassification::Sensitive,
        RawValue::from_string(payload.to_owned())?,
    )?)
}

#[test]
fn response_metadata_preserves_legacy_empty_serde_and_validates_nonempty_values()
-> Result<(), Box<dyn std::error::Error>> {
    const REQUEST_ID: &str = "request-id-debug-sentinel";

    let digest = plan_digest()?;
    let started = ResponseStarted::new(None, digest);
    let response = ModelResponse::new(
        vec![ConversationItem::new(
            entry(90)?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new("complete", None)?)],
            Provenance::ModelOutput,
        )?],
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        digest,
    );
    let started_json = serde_json::to_value(&started)?;
    let response_json = serde_json::to_value(&response)?;
    assert!(started_json.get("metadata").is_none());
    assert!(response_json.get("metadata").is_none());
    assert_eq!(
        serde_json::from_value::<ResponseStarted>(started_json)?,
        started
    );
    assert_eq!(
        serde_json::from_value::<ModelResponse>(response_json)?,
        response
    );

    let metadata = ModelResponseMetadata::new(
        Some(ModelId::new("provider-model")?),
        Some(ModelProviderRequestId::new(REQUEST_ID)?),
    );
    assert_eq!(
        metadata.actual_model().map(ModelId::as_str),
        Some("provider-model")
    );
    assert_eq!(metadata.provider_request_id(), Some(REQUEST_ID));
    assert!(!metadata.is_empty());
    let enriched_started = started.clone().with_metadata(metadata.clone());
    let enriched_response = response.clone().with_metadata(metadata.clone());
    assert_eq!(enriched_started.metadata(), &metadata);
    assert_eq!(enriched_response.metadata(), &metadata);
    assert_eq!(
        serde_json::from_str::<ResponseStarted>(&serde_json::to_string(&enriched_started)?)?,
        enriched_started
    );
    assert_eq!(
        serde_json::from_str::<ModelResponse>(&serde_json::to_string(&enriched_response)?)?,
        enriched_response
    );

    assert!(ModelId::new("not a model").is_err());
    assert!(ModelProviderRequestId::new("Bearer-secret").is_err());
    assert!(
        ModelProviderRequestId::new("x".repeat(MAX_MODEL_PROVIDER_REQUEST_ID_BYTES + 1)).is_err()
    );

    let mut invalid_model = serde_json::to_value(&metadata)?;
    invalid_model["actual_model"] = serde_json::json!("not a model");
    assert!(serde_json::from_value::<ModelResponseMetadata>(invalid_model).is_err());
    let mut invalid_request_id = serde_json::to_value(&metadata)?;
    invalid_request_id["provider_request_id"] = serde_json::json!("Bearer-secret");
    assert!(serde_json::from_value::<ModelResponseMetadata>(invalid_request_id).is_err());
    let mut oversized_request_id = serde_json::to_value(&metadata)?;
    oversized_request_id["provider_request_id"] =
        serde_json::json!("x".repeat(MAX_MODEL_PROVIDER_REQUEST_ID_BYTES + 1));
    assert!(serde_json::from_value::<ModelResponseMetadata>(oversized_request_id).is_err());
    Ok(())
}

#[test]
fn response_metadata_debug_redacts_provider_request_id() -> Result<(), Box<dyn std::error::Error>> {
    const REQUEST_ID: &str = "request-id-debug-sentinel";

    let metadata = ModelResponseMetadata::empty()
        .with_actual_model(ModelId::new("provider-model")?)
        .with_provider_request_id(ModelProviderRequestId::new(REQUEST_ID)?);
    let started = ResponseStarted::new(None, plan_digest()?).with_metadata(metadata.clone());
    let response = ModelResponse::new(
        vec![ConversationItem::new(
            entry(92)?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new("complete", None)?)],
            Provenance::ModelOutput,
        )?],
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        plan_digest()?,
    )
    .with_metadata(metadata.clone());
    for debug in [
        format!("{metadata:?}"),
        format!("{started:?}"),
        format!("{response:?}"),
        format!("{:?}", ModelEvent::ResponseStarted(started)),
        format!("{:?}", ModelEvent::ResponseCompleted(response)),
    ] {
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(REQUEST_ID));
    }
    Ok(())
}

#[test]
fn response_omits_and_rejects_obsolete_aggregate_authority_fields()
-> Result<(), Box<dyn std::error::Error>> {
    let response = ModelResponse::new(
        Vec::new(),
        FinishDetails::new(FinishReason::Stop, None),
        None,
        Some(String::from("response-id")),
        plan_digest()?,
    );
    let encoded = serde_json::to_value(&response)?;
    assert!(
        !encoded
            .as_object()
            .is_some_and(|wire| wire.contains_key("replay"))
    );
    for (field, value) in [
        (
            "continuation_update",
            serde_json::json!({"replay": [], "expires_at": null}),
        ),
        (
            "continuation",
            serde_json::json!({"replay": [], "expires_at": null}),
        ),
        ("replay", serde_json::json!([])),
    ] {
        let mut wire = serde_json::to_value(&response)?;
        wire[field] = value;
        assert!(serde_json::from_value::<ModelResponse>(wire).is_err());
    }
    Ok(())
}

#[test]
fn empty_refusal_response_is_valid_and_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let digest = plan_digest()?;
    let response = ModelResponse::new(
        Vec::new(),
        FinishDetails::new(FinishReason::Refusal, None),
        None,
        None,
        digest,
    );
    response.validate_for_commit()?;
    let decoded: ModelResponse = serde_json::from_value(serde_json::to_value(&response)?)?;
    assert_eq!(decoded, response);
    Ok(())
}

#[test]
fn empty_length_response_is_valid_for_output_limit_classification()
-> Result<(), Box<dyn std::error::Error>> {
    let digest = plan_digest()?;
    let response = ModelResponse::new(
        Vec::new(),
        FinishDetails::new(FinishReason::Length, None),
        None,
        None,
        digest,
    );
    response.validate_for_commit()?;
    let decoded: ModelResponse = serde_json::from_value(serde_json::to_value(&response)?)?;
    assert_eq!(decoded, response);
    Ok(())
}

#[test]
fn empty_successful_response_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    for finish in [FinishReason::Stop, FinishReason::ToolCalls] {
        let error = ModelResponse::new(
            Vec::new(),
            FinishDetails::new(finish, None),
            None,
            None,
            plan_digest()?,
        )
        .validate_for_commit()
        .err();
        assert_eq!(
            error.as_ref().map(ModelError::kind),
            Some(ModelErrorKind::InvalidEvent)
        );
    }
    Ok(())
}

#[test]
fn structured_output_requires_one_valid_json_text_block() -> Result<(), Box<dyn std::error::Error>>
{
    let format = structured_format()?;
    let text = |value| TextBlock::new(value, None).map(ContentBlock::Text);

    output_response(vec![vec![text(r#"{"answer":"yes"}"#)?]])?.validate_output_format(&format)?;

    let rejected = [
        output_response(vec![vec![text(r#"{"answer":1}"#)?]])?,
        output_response(vec![vec![text(r#"{"answer":"yes",}"#)?]])?,
        output_response(vec![vec![text(r#"{"answer":"yes"}{"answer":"no"}"#)?]])?,
        output_response(vec![vec![text(r#"{"answer":"yes"}"#)?, text("extra")?]])?,
        output_response_with_finish(
            vec![vec![text(r#"{"answer":"yes"}"#)?]],
            FinishReason::Length,
        )?,
        output_response(vec![
            vec![text(r#"{"answer":"yes"}"#)?],
            vec![text(r#"{"answer":"no"}"#)?],
        ])?,
        output_response(vec![vec![ContentBlock::Refusal(RefusalBlock::new(
            "cannot comply",
        )?)]])?,
    ];
    for response in rejected {
        let error = response.validate_output_format(&format).err();
        assert_eq!(
            error.as_ref().map(ModelError::kind),
            Some(ModelErrorKind::InvalidEvent)
        );
        assert_eq!(
            error.as_ref().map(ToString::to_string).as_deref(),
            Some("structured assistant output was invalid")
        );
    }

    output_response(vec![vec![ContentBlock::Refusal(RefusalBlock::new(
        "ordinary text behavior",
    )?)]])?
    .validate_output_format(&OutputFormat::Text)?;
    Ok(())
}

#[test]
fn reasoning_visibility_event_round_trips_with_typed_accessors()
-> Result<(), Box<dyn std::error::Error>> {
    let location = OutputLocation::new(2, 3);
    let binding = ReasoningVisibilityBound::new(location, ReasoningVisibility::Visible);
    assert_eq!(binding.location(), location);
    assert_eq!(binding.visibility(), ReasoningVisibility::Visible);

    let event = ModelEvent::ReasoningVisibilityBound(binding);
    let encoded = serde_json::to_string(&event)?;
    let decoded: ModelEvent = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, event);
    assert!(format!("{binding:?}").contains("Visible"));

    let pending = BlockStart::ReasoningPending { replay: None };
    let encoded = serde_json::to_string(&pending)?;
    let decoded: BlockStart = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, pending);
    Ok(())
}

#[test]
fn late_reasoning_replay_event_round_trips_and_redacts_debug()
-> Result<(), Box<dyn std::error::Error>> {
    let location = OutputLocation::new(2, 3);
    let binding =
        ReasoningReplayBound::new(location, replay_envelope(r#"{"secret":"do-not-log"}"#)?);
    assert_eq!(binding.location(), location);
    assert_eq!(
        binding.replay().payload().get(),
        r#"{"secret":"do-not-log"}"#
    );

    let encoded = serde_json::to_string(&binding)?;
    let decoded: ReasoningReplayBound = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, binding);

    let debug = format!("{binding:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("do-not-log"));
    Ok(())
}

#[test]
fn unknown_event_debug_is_redacted() -> Result<(), Box<dyn std::error::Error>> {
    let event = ProviderEvent::new(
        "future-event",
        RawValue::from_string(String::from("{\"sensitive\":true}"))?,
    );
    let debug = format!("{event:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("sensitive"));
    Ok(())
}
