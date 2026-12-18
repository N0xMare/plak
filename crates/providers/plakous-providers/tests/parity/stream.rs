//! Stream parity: every checked-in `.sse` fixture, decoded the way its
//! route decodes it, to the `ModelEvent` sequence and terminal response.
//! Responses also run through dispatch to check retry events between attempts.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use futures_util::StreamExt as _;
use plakous_model::{
    CancellationToken, Digest, DigestDomain, EffectiveProviderConfigurationId, FixedClock,
    ModelCallContext, ModelErrorKind, ModelEvent, ModelId, ModelPreparationContext,
    ModelProviderRequestId, ModelResponse, ProtocolId, SelectedProviderConfigurationId,
    SequenceIdGenerator, Timestamp, ValidationMode,
};
use plakous_providers::codec::{
    DecodeCx, DecodeError, LowerCx, StreamDecoder, WireCodec,
    chat::ChatCodec,
    messages::{Binding, Dialect, MessagesDecoder},
    responses::ResponsesCodec,
};
use plakous_providers::routes::{openai_api, openrouter};
use plakous_providers::transport::{SseDecoder, SseLimits};

use super::TestResult;
use super::golden::{self, Canon};
use super::plans::Plan;
use super::routes::Route;

fn read(relative: &str) -> TestResult<String> {
    Ok(std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(relative),
    )?)
}

fn stem(relative: &str) -> &str {
    Path::new(relative)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(relative)
}

fn messages_binding(openrouter: bool) -> TestResult<Binding> {
    let selected: SelectedProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::SelectedProviderConfiguration,
            5,
            &[b"plakous-parity-messages-selected"],
        )?)?)?;
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"plakous-parity-messages-effective"],
        )?)?)?;
    let digest = Digest::sha256(DigestDomain::RequestPlan, 1, &[b"plakous-parity-messages"])?;
    Ok(Binding {
        dialect: if openrouter {
            Dialect::OpenRouter
        } else {
            Dialect::Anthropic
        },
        protocol: ProtocolId::new(if openrouter {
            "openrouter.messages.v1"
        } else {
            "anthropic.messages"
        })?,
        requested_model: ModelId::new("claude-sonnet-5")?,
        expected_reported_model: None,
        semantic_descriptor: digest,
        account: digest,
        selected,
        effective,
        beta_header: String::new(),
        plan: digest,
        owners: BTreeMap::new(),
        diagnostics: Vec::new(),
    })
}

fn decode(
    mut decoder: Box<dyn StreamDecoder>,
    source: &str,
    events: &mut Vec<ModelEvent>,
) -> TestResult<Result<ModelResponse, DecodeError>> {
    let mut sse = SseDecoder::new(SseLimits::default());
    let mut frames = Vec::new();
    for chunk in source.as_bytes().chunks(7) {
        frames.extend(sse.push(chunk)?);
    }
    frames.extend(sse.finish()?);
    for frame in frames {
        if let Err(error) = decoder.push(frame, events) {
            return Ok(Err(error));
        }
    }
    let result = decoder.finish();
    if let Ok(response) = &result {
        events.push(ModelEvent::ResponseCompleted(response.clone()));
    }
    Ok(result)
}

fn messages_golden(relative: &str) -> TestResult<String> {
    let decoder = MessagesDecoder::new(
        messages_binding(stem(relative).contains("openrouter"))?,
        Arc::new(FixedClock::new(Timestamp::new(1_800_000_000, 0)?)),
        Arc::new(SequenceIdGenerator::new(
            (1_u128..=256).map(uuid::Uuid::from_u128),
        )?),
        None,
    );
    let mut events = Vec::new();
    let result = decode(Box::new(decoder), &read(relative)?, &mut events)?;
    let mut canon = Canon::default();
    let mut out = format!("=== fixture {relative}\n=== events\n");
    for line in events
        .iter()
        .filter_map(|event| golden::event(&mut canon, event))
    {
        writeln!(out, "{line}")?;
    }
    match result {
        Ok(response) => {
            let reported = response.actual_model().ok_or("missing reported model")?;
            let stop = match response.finish().detail() {
                Some("stop_reason=end_turn") => "EndTurn",
                Some("stop_reason=tool_use") => "ToolUse",
                Some("stop_reason=max_tokens") => "MaxTokens",
                other => return Err(format!("unexpected finish {other:?}").into()),
            };
            writeln!(
                out,
                "=== terminal\n{}",
                golden::event(&mut canon, &response).unwrap()
            )?;
            writeln!(out, "reported model: {reported}\nstop: {stop}")?;
        }
        Err(error) => {
            let kind = match error.into_model_error().kind() {
                ModelErrorKind::Unavailable => "ProviderError",
                ModelErrorKind::InvalidEvent => "InvalidEvent",
                other => return Err(format!("unexpected stream error {other:?}").into()),
            };
            writeln!(out, "error: {kind} at Stream")?;
        }
    }
    Ok(out)
}

/// Serves one Responses fixture to `route` and records the stream.
async fn responses_golden(route: Route, relative: &str, reported: &str) -> TestResult<String> {
    let mut body = read(relative)?.replace(
        &format!("\"model\":\"{reported}\""),
        &format!("\"model\":\"{}\"", route.model()),
    );
    // A fixture saved without its final blank line gets one, as the
    // decoder's own test of the same fixture does.
    if !body.ends_with("\n\n") {
        body.push('\n');
    }
    let peer = route.peer(vec![body.clone()]).await?;
    let configured = route.configure(Plan::StreamFixture, &peer).await?;
    let now = route.now();
    let request =
        Plan::StreamFixture.request(&configured, Plan::StreamFixture.history()?, 0, now)?;
    let attempt = request.metadata().attempt_id();
    let plan = configured
        .registered()
        .descriptor()
        .validate_request(request, ValidationMode::Strict)?;
    let model = configured.model();
    let authority = model.clone().revalidate_runtime_authority(now).await?;
    let context = ModelPreparationContext::new(authority, now)
        .with_cache_affinity(super::affinity().map_err(|_| "fixed cache affinity")?);
    let spec = if matches!(route, Route::OpenRouterResponses) {
        &openrouter::RESPONSES
    } else {
        &openai_api::OPENAI_API
    };
    let prepared = ResponsesCodec.prepare(
        &plan,
        &LowerCx {
            compat: &spec.compat,
            descriptor: configured.registered().descriptor(),
            context: &context,
            model: route.model(),
            max_output: 64.try_into()?,
            wire_identity: &BTreeMap::new(),
            extensions: &serde_json::Map::new(),
        },
    )?;
    let (lowered, factory) = (prepared.lowered, prepared.decoder);
    let decoder = factory(
        &DecodeCx {
            compat: &spec.compat,
            protocol: spec.protocol,
            model: route.model(),
            account: Some(context.authority().account_binding()),
            output_limit: lowered.output_limit,
        },
        Some(ModelProviderRequestId::new("req_parity")?),
    );
    let mut direct = Vec::new();
    let result = decode(decoder, &body, &mut direct)?;
    let prepared = model.prepare_call(plan, context)?;
    let mut canon = Canon::default();
    let mut out = format!("=== fixture {relative} via {}\n=== events\n", route.name());
    let mut terminal = None;
    match prepared
        .start(ModelCallContext::new(
            attempt,
            CancellationToken::new(),
            None,
        ))
        .await
    {
        Err(error) => {
            let line = golden::event(&mut canon, &error).unwrap_or_default();
            let _ = writeln!(out, "start error: {line}");
        }
        Ok(mut stream) => {
            while let Some(event) = stream.next().await {
                match event {
                    Ok(event) => {
                        if let ModelEvent::ResponseCompleted(response) = &event {
                            terminal = Some(response.clone());
                        }
                        if let Some(line) = golden::event(&mut canon, &event) {
                            let _ = writeln!(out, "{line}");
                        }
                    }
                    Err(error) => {
                        let line = golden::event(&mut canon, &error).unwrap_or_default();
                        let _ = writeln!(out, "error: {line}");
                    }
                }
            }
        }
    }
    let mut direct_canon = Canon::default();
    let events: Vec<_> = direct
        .iter()
        .filter_map(|event| golden::event(&mut direct_canon, event))
        .collect();
    let first_attempt: Vec<_> = out
        .lines()
        .skip(2)
        .take_while(|line| !line.starts_with("{\"Retry\"") && !line.starts_with("error:"))
        .collect();
    assert_eq!(events, first_attempt, "{relative}");
    assert_eq!(result.is_ok(), terminal.is_some(), "{relative}");
    out.push_str("=== terminal\n");
    let terminal = terminal
        .and_then(|terminal| golden::event(&mut canon, &terminal))
        .unwrap_or_else(|| "none".to_owned());
    let _ = writeln!(out, "{terminal}");
    Ok(out)
}

/// Chat records the decoded tool call in the next request's messages.
#[tokio::test]
async fn chat_stream_parity() -> TestResult {
    let route = Route::OpenRouterChat;
    let body = route.body(&Plan::Tools.replies()[0]);
    let peer = route.peer(vec![body.clone()]).await?;
    let configured = route.configure(Plan::Tools, &peer).await?;
    let now = route.now();
    let authority = configured
        .model()
        .clone()
        .revalidate_runtime_authority(now)
        .await?;
    let descriptor = configured.registered().descriptor();
    let cx = LowerCx {
        compat: &openrouter::CHAT.compat,
        descriptor,
        context: &ModelPreparationContext::new(authority, now),
        model: route.model(),
        max_output: 64.try_into()?,
        wire_identity: &BTreeMap::new(),
        extensions: &serde_json::Map::new(),
    };
    let history = Plan::Tools.history()?;
    let plan = descriptor.validate_request(
        Plan::Tools.request(&configured, history.clone(), 0, now)?,
        ValidationMode::Strict,
    )?;
    let prepared = ChatCodec.prepare(&plan, &cx)?;
    let (lowered, factory) = (prepared.lowered, prepared.decoder);
    let decoder = factory(
        &DecodeCx {
            compat: cx.compat,
            protocol: openrouter::CHAT.protocol,
            model: cx.model,
            account: Some(cx.context.authority().account_binding()),
            output_limit: lowered.output_limit,
        },
        None,
    );
    let response = decode(decoder, &body, &mut Vec::new())??;
    let next = Plan::next_history(history, response.output(), 1)?;
    let plan = descriptor.validate_request(
        Plan::Tools.request(&configured, next, 1, now)?,
        ValidationMode::Strict,
    )?;
    let actual: serde_json::Value =
        serde_json::from_slice(&ChatCodec.prepare(&plan, &cx)?.lowered.body)?;
    let golden = read("tests/parity/goldens/requests/openrouter_chat/tools.txt")?;
    let expected: serde_json::Value = serde_json::from_str(
        golden
            .lines()
            .rfind(|line| line.starts_with('{'))
            .ok_or("missing Chat request")?,
    )?;
    assert_eq!(actual["messages"], expected["messages"]);
    Ok(())
}

const MESSAGES_FIXTURES: &[&str] = &[
    "tests/anthropic/fixtures/stream_error.sse",
    "tests/messages/fixtures/stream_citations_deltas.sse",
    "tests/messages/fixtures/stream_citations_initial.sse",
    "tests/messages/fixtures/stream_openrouter_interleaved_tool.sse",
    "tests/messages/fixtures/stream_openrouter_v1.sse",
    "tests/messages/fixtures/stream_unknown_blocks.sse",
    "tests/messages/fixtures/stream_unknown_direct_tool.sse",
    "tests/messages/fixtures/stream_unknown_hosted.sse",
];

const RESPONSES_FIXTURES: &[&str] = &[
    "tests/openai/fixtures/response_callers.sse",
    "tests/openai/fixtures/response_mixed.sse",
    "tests/openai/fixtures/response_text.sse",
    "tests/responses/fixtures/response_failed.sse",
    "tests/responses/fixtures/response_incomplete.sse",
    "tests/responses/fixtures/response_mixed.sse",
    "tests/responses/fixtures/response_o1_surfaces.sse",
];

fn golden_path(relative: &str) -> String {
    let directory = Path::new(relative)
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or("fixtures");
    format!("streams/{directory}/{}.txt", stem(relative))
}

fn collect(results: Vec<TestResult>) -> TestResult {
    let failures: Vec<_> = results
        .into_iter()
        .filter_map(|result| result.err().map(|error| error.to_string()))
        .collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n\n").into())
    }
}

#[test]
fn messages_stream_parity() -> TestResult {
    collect(
        MESSAGES_FIXTURES
            .iter()
            .map(|relative| golden::check(&golden_path(relative), &messages_golden(relative)?))
            .collect(),
    )
}

#[tokio::test]
async fn responses_stream_parity() -> TestResult {
    let mut results = Vec::new();
    for relative in RESPONSES_FIXTURES {
        let golden = responses_golden(Route::OpenAiPlatform, relative, "gpt-5.4").await?;
        results.push(golden::check(&golden_path(relative), &golden));
    }
    let relative = "fixtures/openrouter/responses-basic-usage-sparse.sse";
    let golden = responses_golden(Route::OpenRouterResponses, relative, "openai/o4-mini").await?;
    results.push(golden::check(
        "streams/openrouter/responses-basic-usage-sparse.txt",
        &golden,
    ));
    collect(results)
}
