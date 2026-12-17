//! Parity of the Messages codec with the provider parity oracle
//! (`tests/parity/goldens`): every Messages stream fixture decodes to the
//! recorded event sequence and terminal, and the Anthropic API, Claude
//! OAuth and `OpenRouter` Messages request goldens lower to the recorded
//! bodies, turn after turn, with the codec's own decoder producing the
//! history each second turn replays.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::Arc;

use plakous_model::{
    Actor, AttemptId, BranchId, CachePolicy, CallId, Capability, CapabilityConstraints,
    CapabilityRequirement, CapabilitySet, CompiledToolProjectionV2, ConfiguredTool, ContentBlock,
    ConversationItem, ConversationView, Digest, DigestDomain, EffectiveProviderConfigurationId,
    EntryId, FactProvenance, FactSource, FeatureSupport, FixedClock, GenerationLimits, ImageBlock,
    MediaSource, ModelAdapterProfileId, ModelCacheAffinity, ModelErrorKind, ModelEvent, ModelId,
    ModelPreparationContext, ModelPreparationErrorKind, ModelRequest, ModelResponse, OutputFormat,
    OutputPolicy, PortableToolSchemaV2, ProjectedCustomToolFormatV2, ProjectedToolDefinitionV2,
    ProtocolId, Provenance, ReasoningEffort, ReasoningPolicy, RequestMetadata,
    ResolvedModelDescriptor, RouteId, RunId, RuntimeModelAuthority,
    SelectedProviderConfigurationId, SequenceIdGenerator, SessionId, Support, TextBlock, Timestamp,
    ToolCallBlock, ToolCallState, ToolCallerDisposition, ToolCallerLineage, ToolChoice,
    ToolConcurrency, ToolCorrelation, ToolDefinition, ToolEffect, ToolExecutionDisposition,
    ToolExecutionOwner, ToolInputContract, ToolName, ToolOutputContract, ToolProjectionTargetV2,
    ToolResultBlock, ToolResultKind, ToolResultPart, TurnId, Utf8TextContractV1,
    ValidatedRequestPlan, ValidationMode,
};
use serde_json::{Map, Value, json};

use super::stream::MessagesDecoder;
use super::{Binding, Dialect, prepare};
use crate::codec::{LowerCx, ReplaySafety, StreamDecoder, WireCodec as _};
use crate::registry::{Compat, MessagesCompat};
use crate::transport::{SseDecoder, SseLimits};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn crate_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn golden(relative: &str) -> String {
    std::fs::read_to_string(crate_path("tests/parity/goldens").join(relative))
        .unwrap_or_else(|error| panic!("golden {relative}: {error}"))
}

/// The oracle's normalization (`tests/parity/golden.rs`): UUIDs numbered
/// by first appearance, `*_ms` timings and activity dropped.
#[derive(Default)]
struct Canon(BTreeMap<String, usize>);

impl Canon {
    fn text(&mut self, text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut index = 0;
        while index < bytes.len() {
            if let Some(uuid) = uuid_at(bytes, index) {
                let next = self.0.len() + 1;
                let number = *self.0.entry(uuid.to_ascii_lowercase()).or_insert(next);
                let _ = write!(out, "<uuid-{number}>");
                index += 36;
            } else {
                let character = text[index..].chars().next().unwrap();
                out.push(character);
                index += character.len_utf8();
            }
        }
        out
    }

    fn event<T: serde::Serialize>(&mut self, value: &T) -> Option<String> {
        let mut value = serde_json::to_value(value).unwrap();
        if value.get("StreamActivity").is_some() {
            return None;
        }
        normalize(&mut value);
        Some(self.text(&value.to_string()))
    }
}

fn uuid_at(bytes: &[u8], start: usize) -> Option<&str> {
    let candidate = bytes.get(start..start + 36)?;
    if (start > 0 && bytes[start - 1].is_ascii_hexdigit())
        || bytes.get(start + 36).is_some_and(u8::is_ascii_hexdigit)
    {
        return None;
    }
    let shaped = candidate.iter().enumerate().all(|(offset, byte)| {
        if matches!(offset, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    });
    shaped
        .then(|| std::str::from_utf8(candidate).ok())
        .flatten()
}

fn normalize(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.remove("family_artifact_candidate");
            for (key, field) in object.iter_mut() {
                if key.ends_with("_ms") && field.is_number() {
                    *field = Value::String("<ms>".to_owned());
                } else {
                    normalize(field);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
}

/// `<uuid-N>` placeholders without their numbering.
fn unnumbered(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<uuid-") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 6..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        out.push_str("<uuid>");
        rest = &after[digits + 1..];
    }
    out.push_str(rest);
    out
}

fn digest(label: &[u8]) -> Digest {
    Digest::sha256(DigestDomain::RequestPlan, 1, &[label]).unwrap()
}

fn selected(label: &[u8]) -> SelectedProviderConfigurationId {
    serde_json::from_value(
        serde_json::to_value(
            Digest::sha256(DigestDomain::SelectedProviderConfiguration, 5, &[label]).unwrap(),
        )
        .unwrap(),
    )
    .unwrap()
}

fn effective(label: &[u8]) -> EffectiveProviderConfigurationId {
    serde_json::from_value(
        serde_json::to_value(
            Digest::sha256(DigestDomain::EffectiveProviderConfiguration, 5, &[label]).unwrap(),
        )
        .unwrap(),
    )
    .unwrap()
}

fn decoder(binding: Binding, first_id: u128) -> MessagesDecoder {
    MessagesDecoder::new(
        binding,
        Arc::new(FixedClock::new(Timestamp::new(1_800_000_000, 0).unwrap())),
        Arc::new(
            SequenceIdGenerator::new((first_id..first_id + 256).map(uuid::Uuid::from_u128))
                .unwrap(),
        ),
        None,
    )
}

/// Feeds `source` to `decoder` in 7-byte chunks and, as dispatch does,
/// delivers the terminal as the last event.
fn decode(
    mut decoder: MessagesDecoder,
    source: &str,
    events: &mut Vec<ModelEvent>,
) -> Result<ModelResponse, plakous_model::ModelError> {
    let mut sse = SseDecoder::new(SseLimits::default());
    let mut frames = Vec::new();
    for chunk in source.as_bytes().chunks(7) {
        frames.extend(sse.push(chunk).unwrap());
    }
    frames.extend(sse.finish().unwrap());
    for frame in frames {
        decoder
            .push(frame, events)
            .map_err(crate::codec::DecodeError::into_model_error)?;
    }
    let response = Box::new(decoder)
        .finish()
        .map_err(crate::codec::DecodeError::into_model_error)?;
    // Dispatch sends the terminal event from `finish`, after every delta.
    events.push(ModelEvent::ResponseCompleted(response.clone()));
    Ok(response)
}

/// The binding the oracle's stream parity decoded every fixture with.
fn stream_binding(openrouter: bool) -> Binding {
    let digest = digest(b"plakous-parity-messages");
    Binding {
        dialect: if openrouter {
            Dialect::OpenRouter
        } else {
            Dialect::Anthropic
        },
        protocol: ProtocolId::new(if openrouter {
            "openrouter.messages.v1"
        } else {
            "anthropic.messages"
        })
        .unwrap(),
        requested_model: ModelId::new("claude-sonnet-5").unwrap(),
        expected_reported_model: None,
        semantic_descriptor: digest,
        account: digest,
        selected: selected(b"plakous-parity-messages-selected"),
        effective: effective(b"plakous-parity-messages-effective"),
        beta_header: String::new(),
        plan: digest,
        owners: BTreeMap::new(),
        diagnostics: Vec::new(),
    }
}

const STREAM_FIXTURES: &[&str] = &[
    "anthropic/stream_error",
    "messages/stream_citations_deltas",
    "messages/stream_citations_initial",
    "messages/stream_openrouter_interleaved_tool",
    "messages/stream_openrouter_v1",
    "messages/stream_unknown_blocks",
    "messages/stream_unknown_direct_tool",
    "messages/stream_unknown_hosted",
];

/// The oracle records a failure by the old projector's error kind; the
/// codec reports the model error the call ends with.
fn expected_error(line: &str) -> ModelErrorKind {
    match line {
        "error: ProviderError at Stream" => ModelErrorKind::Unavailable,
        "error: InvalidEvent at Stream" => ModelErrorKind::InvalidEvent,
        other => panic!("unmapped golden error line {other}"),
    }
}

fn stream_parity(fixture: &str) -> Result<(), String> {
    let source = std::fs::read_to_string(crate_path(&format!(
        "tests/{}.sse",
        fixture.replace('/', "/fixtures/")
    )))
    .map_err(|error| error.to_string())?;
    let golden = golden(&format!("streams/{fixture}.txt"));
    let mut lines = golden
        .lines()
        .skip_while(|line| *line != "=== events")
        .skip(1);
    let expected: Vec<&str> = lines
        .by_ref()
        .take_while(|line| *line != "=== terminal")
        .collect();
    let (expected_events, expected_error_line) = match expected.last() {
        Some(last) if last.starts_with("error:") => (&expected[..expected.len() - 1], Some(*last)),
        _ => (&expected[..], None),
    };
    let mut events = Vec::new();
    let result = decode(
        decoder(stream_binding(fixture.contains("openrouter")), 1),
        &source,
        &mut events,
    );
    let mut canon = Canon::default();
    let actual: Vec<String> = events
        .iter()
        .filter_map(|event| canon.event(event))
        .collect();
    if actual != expected_events {
        let at = actual
            .iter()
            .zip(expected_events)
            .position(|(left, right)| left != right)
            .unwrap_or(actual.len().min(expected_events.len()));
        return Err(format!(
            "{fixture}: event {at} differs\n--- expected\n{}\n--- actual\n{}",
            expected_events.get(at).unwrap_or(&"<end>"),
            actual.get(at).map_or("<end>", String::as_str)
        ));
    }
    match (expected_error_line, result) {
        (Some(line), Err(error)) if error.kind() == expected_error(line) => Ok(()),
        (Some(line), outcome) => Err(format!("{fixture}: expected `{line}`, got {outcome:?}")),
        (None, Err(error)) => Err(format!("{fixture}: unexpected failure {error:?}")),
        (None, Ok(response)) => {
            let terminal: Vec<&str> = lines.collect();
            let [json, reported, stop] = terminal[..] else {
                return Err(format!("{fixture}: malformed golden terminal"));
            };
            if canon.event(&response).as_deref() != Some(json) {
                return Err(format!("{fixture}: terminal differs"));
            }
            let model = response.actual_model().map(ModelId::as_str);
            if Some(reported.trim_start_matches("reported model: ")) != model {
                return Err(format!("{fixture}: reported model differs"));
            }
            let wire = match stop.trim_start_matches("stop: ") {
                "EndTurn" => "end_turn",
                "ToolUse" => "tool_use",
                "MaxTokens" => "max_tokens",
                other => return Err(format!("{fixture}: unmapped stop {other}")),
            };
            let detail = response.finish().detail().unwrap_or_default();
            if detail != format!("stop_reason={wire}") {
                return Err(format!("{fixture}: finish detail {detail}"));
            }
            Ok(())
        }
    }
}

#[test]
fn every_messages_stream_fixture_decodes_to_its_parity_golden() {
    let failures: Vec<String> = STREAM_FIXTURES
        .iter()
        .filter_map(|fixture| stream_parity(fixture).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A Messages route as the parity oracle configured it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Route {
    AnthropicApi,
    ClaudeOAuth,
    OpenRouter,
}

impl Route {
    const fn name(self) -> &'static str {
        match self {
            Self::AnthropicApi => "anthropic_api",
            Self::ClaudeOAuth => "claude_oauth",
            Self::OpenRouter => "openrouter_messages",
        }
    }

    const fn model(self) -> &'static str {
        match self {
            Self::AnthropicApi | Self::ClaudeOAuth => "claude-sonnet-5",
            Self::OpenRouter => "vendor/model-v1",
        }
    }

    const fn protocol(self) -> &'static str {
        match self {
            Self::AnthropicApi | Self::ClaudeOAuth => "anthropic.messages",
            Self::OpenRouter => "openrouter.messages.v1",
        }
    }

    /// Today's per-route Messages policies, as flags.
    const fn compat(self) -> MessagesCompat {
        let base = MessagesCompat {
            prompt_cache: true,
            top_level_prompt_cache: false,
            prompt_cache_ttl: Some("1h"),
            omit_disabled_thinking: false,
            strict_thinking_replay: true,
            thinking_display: None,
            system_prefixes: &[],
            metadata_user_id: false,
            context_management: false,
            diagnostics: false,
            output_cap_from_model_default: false,
        };
        match self {
            Self::AnthropicApi => base,
            Self::ClaudeOAuth => MessagesCompat {
                omit_disabled_thinking: true,
                thinking_display: Some("updates"),
                system_prefixes: &["You are Claude Code, Anthropic's official CLI for Claude."],
                metadata_user_id: true,
                context_management: true,
                diagnostics: true,
                output_cap_from_model_default: true,
                ..base
            },
            Self::OpenRouter => MessagesCompat {
                prompt_cache_ttl: None,
                strict_thinking_replay: false,
                ..base
            },
        }
    }

    const fn reasoning(self) -> ReasoningPolicy {
        match self {
            Self::AnthropicApi => ReasoningPolicy::Enabled {
                effort: Some(ReasoningEffort::Low),
                requirement: CapabilityRequirement::Required,
            },
            Self::ClaudeOAuth | Self::OpenRouter => ReasoningPolicy::Disabled,
        }
    }

    fn extensions(self) -> Map<String, Value> {
        if self != Self::OpenRouter {
            return Map::new();
        }
        let value = json!({
            "provider": {"allow_fallbacks": false, "require_parameters": true, "data_collection": "deny", "zdr": true},
            "plugins": [{"id": "context-compression", "enabled": false}],
        });
        value.as_object().unwrap().clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Plan {
    Text,
    Tools,
    ParallelToolResults,
    ReasoningReplay,
    CacheBreakpoints,
    ImageInput,
    CodeModeExec,
    StructuredOutput,
}

impl Plan {
    const ALL: [Self; 8] = [
        Self::Text,
        Self::Tools,
        Self::ParallelToolResults,
        Self::ReasoningReplay,
        Self::CacheBreakpoints,
        Self::ImageInput,
        Self::CodeModeExec,
        Self::StructuredOutput,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Tools => "tools",
            Self::ParallelToolResults => "parallel_tool_results",
            Self::ReasoningReplay => "reasoning_replay",
            Self::CacheBreakpoints => "cache_breakpoints",
            Self::ImageInput => "image_input",
            Self::CodeModeExec => "code_mode_exec",
            Self::StructuredOutput => "structured_output",
        }
    }

    /// The scripted reply to each turn: (reasoning, text, calls).
    fn replies(self) -> Vec<Reply> {
        let done = (false, Some("done"), Vec::new());
        match self {
            Self::Tools => vec![
                (false, None, vec![("call_parity_1", r#"{"q":"first"}"#)]),
                done,
            ],
            Self::ParallelToolResults => vec![
                (
                    false,
                    None,
                    vec![
                        ("call_parity_1", r#"{"q":"first"}"#),
                        ("call_parity_2", r#"{"q":"second"}"#),
                    ],
                ),
                done,
            ],
            Self::ReasoningReplay => vec![(true, Some("thought through"), Vec::new()), done],
            _ => vec![(false, Some("parity reply"), Vec::new())],
        }
    }
}

/// One scripted reply as Messages SSE, as the oracle's peer serves it.
/// A scripted reply: whether it reasons, its text, and its tool calls.
type Reply = (
    bool,
    Option<&'static str>,
    Vec<(&'static str, &'static str)>,
);

fn reply_sse(model: &str, reply: &Reply) -> String {
    let (reasoning, text, calls) = reply;
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_parity","type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":0}}}),
    ];
    let mut blocks = Vec::new();
    if *reasoning {
        blocks.push((
            json!({"type":"thinking","thinking":"","signature":""}),
            vec![
                json!({"type":"thinking_delta","thinking":"parity reasoning"}),
                json!({"type":"signature_delta","signature":"parity-signature"}),
            ],
        ));
    }
    if let Some(text) = text {
        blocks.push((
            json!({"type":"text","text":""}),
            vec![json!({"type":"text_delta","text":text})],
        ));
    }
    for (id, arguments) in calls {
        blocks.push((
            json!({"type":"tool_use","id":id,"name":"lookup","input":{}}),
            vec![json!({"type":"input_json_delta","partial_json":arguments})],
        ));
    }
    for (index, (start, deltas)) in blocks.into_iter().enumerate() {
        events.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        events.extend(
            deltas
                .into_iter()
                .map(|delta| json!({"type":"content_block_delta","index":index,"delta":delta})),
        );
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    let stop = if calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    events.push(json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":5}}));
    events.push(json!({"type":"message_stop"}));
    events.iter().fold(String::new(), |mut sse, event| {
        let kind = event["type"].as_str().unwrap();
        write!(sse, "event: {kind}\ndata: {event}\n\n").unwrap();
        sse
    })
}

fn entry(ordinal: u128) -> EntryId {
    EntryId::from_str(&format!("00000000-0000-4000-8000-{ordinal:012x}")).unwrap()
}

fn user(ordinal: u128, blocks: Vec<ContentBlock>) -> ConversationItem {
    ConversationItem::new(entry(ordinal), Actor::User, blocks, Provenance::UserInput).unwrap()
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text(TextBlock::new(text, None).unwrap())
}

/// A 1x1 transparent PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

fn first_history(plan: Plan) -> Vec<ConversationItem> {
    let mut items = Vec::new();
    let mut content = vec![text("Answer the parity fixture.")];
    if plan == Plan::ImageInput {
        content.push(ContentBlock::Image(
            ImageBlock::new("image/png", MediaSource::bytes(PNG.to_vec()).unwrap()).unwrap(),
        ));
    }
    if plan == Plan::CodeModeExec {
        let call = CallId::from_str("00000000-0000-4000-8000-000000000a01").unwrap();
        let correlation = ToolCorrelation::new(
            Some("call_parity_exec".to_owned()),
            None,
            ToolCallerLineage::Direct,
        )
        .unwrap();
        items.push(user(0xa00, vec![text("Run the parity program.")]));
        items.push(
            ConversationItem::new(
                entry(0xa02),
                Actor::Assistant,
                vec![ContentBlock::ToolCall(
                    ToolCallBlock::new(
                        call,
                        ToolName::new("exec").unwrap(),
                        ToolExecutionOwner::Local,
                        ToolCallState::Requested,
                        correlation.clone(),
                        "\"text(\\\"parity\\\");\"",
                    )
                    .unwrap(),
                )],
                Provenance::ModelOutput,
            )
            .unwrap(),
        );
        items.push(
            ConversationItem::new(
                entry(0xa03),
                Actor::Tool,
                vec![ContentBlock::ToolResult(
                    ToolResultBlock::new(
                        call,
                        ToolExecutionOwner::Local,
                        ToolResultKind::Success,
                        vec![ToolResultPart::Text(
                            TextBlock::new("parity", None).unwrap(),
                        )],
                        correlation,
                    )
                    .unwrap(),
                )],
                Provenance::ToolExecution,
            )
            .unwrap(),
        );
        content = vec![text("Continue after the program.")];
    }
    items.push(user(0x100, content));
    items
}

/// The history, the decoded output, a result per call and "Continue.".
fn next_history(
    mut history: Vec<ConversationItem>,
    output: &[ConversationItem],
    turn: u128,
) -> Vec<ConversationItem> {
    history.extend_from_slice(output);
    let results: Vec<ContentBlock> = output
        .iter()
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(ContentBlock::ToolResult(
                ToolResultBlock::new(
                    call.call_id(),
                    ToolExecutionOwner::Local,
                    ToolResultKind::Success,
                    vec![ToolResultPart::Text(
                        TextBlock::new(format!("result for {}", call.raw_arguments()), None)
                            .unwrap(),
                    )],
                    call.correlation().clone(),
                )
                .unwrap(),
            )),
            _ => None,
        })
        .collect();
    if !results.is_empty() {
        history.push(
            ConversationItem::new(
                entry(0x200 + turn),
                Actor::Tool,
                results,
                Provenance::ToolExecution,
            )
            .unwrap(),
        );
    }
    history.push(user(0x300 + turn, vec![text("Continue.")]));
    history
}

fn lookup() -> ConfiguredTool {
    configured_tool(
        "lookup",
        "Look up a value",
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"q": {"type": "string"}},
            "required": ["q"],
            "additionalProperties": false
        }))
        .unwrap(),
    )
}

fn configured_tool(name: &str, description: &str, input: ToolInputContract) -> ConfiguredTool {
    ConfiguredTool::new(
        ToolDefinition::new(
            ToolName::new(name).unwrap(),
            "1.0.0",
            description,
            input,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )
        .unwrap(),
        ToolExecutionDisposition::Local,
        ToolCallerDisposition::DirectOnly,
    )
}

/// Everything one route lowers against, fixed for every turn.
struct Fixture {
    route: Route,
    descriptor: ResolvedModelDescriptor,
    compat: Compat,
    context: ModelPreparationContext,
    wire_identity: BTreeMap<String, String>,
    extensions: Map<String, Value>,
}

impl Fixture {
    fn new(route: Route) -> Self {
        let provenance = FactProvenance::new(
            FactSource::TestFixture,
            Timestamp::new(1_700_000_000, 0).unwrap(),
            None,
        );
        let features = [
            Capability::Streaming,
            Capability::Tools,
            Capability::Reasoning,
            Capability::Caching,
            Capability::ImageInput,
            Capability::StructuredOutput,
        ]
        .into_iter()
        .map(|capability| {
            let support = FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::default(),
                provenance,
            );
            (capability, support)
        })
        .collect();
        let descriptor = ResolvedModelDescriptor::new_custom(
            ProtocolId::new(route.protocol()).unwrap(),
            RouteId::new(route.name()).unwrap(),
            ModelId::new(route.model()).unwrap(),
            None,
            None,
            ModelAdapterProfileId::new("messages-parity").unwrap(),
            CapabilitySet::new(features, BTreeMap::new()),
        );
        let now = Timestamp::new(1_800_000_000, 0).unwrap();
        let authority = RuntimeModelAuthority::new(
            &descriptor,
            Digest::sha256(DigestDomain::ModelBinding, 1, &[b"account"]).unwrap(),
            Digest::sha256(DigestDomain::ModelBinding, 1, &[b"credential"]).unwrap(),
            1,
            now,
            None,
        )
        .unwrap();
        let affinity = ModelCacheAffinity::from_runtime_entropy(
            SessionId::from_str("00000000-0000-4000-8000-0000000005e5").unwrap(),
            BranchId::from_str("00000000-0000-4000-8000-0000000000b1").unwrap(),
            0,
            [7; 32],
        )
        .unwrap();
        let wire_identity = [
            (
                "claude_account_uuid",
                "00000000-0000-4000-8000-00000000c1a0".to_owned(),
            ),
            ("claude_device_id", "ab".repeat(32)),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        Self {
            route,
            context: ModelPreparationContext::new(authority, now).with_cache_affinity(affinity),
            descriptor,
            compat: Compat::Messages(route.compat()),
            wire_identity,
            extensions: route.extensions(),
        }
    }

    fn plan(&self, plan: Plan, history: Vec<ConversationItem>, turn: u128) -> ValidatedRequestPlan {
        let tools = match plan {
            Plan::Tools | Plan::ParallelToolResults => vec![lookup()],
            Plan::CodeModeExec => vec![configured_tool(
                "exec",
                "Run a program",
                ToolInputContract::Utf8(Utf8TextContractV1::new(65_536).unwrap()),
            )],
            _ => Vec::new(),
        };
        let choice = if tools.is_empty() {
            ToolChoice::None
        } else {
            ToolChoice::Auto
        };
        let cache = if plan == Plan::CacheBreakpoints || self.route == Route::ClaudeOAuth {
            CachePolicy::Enabled {
                requirement: CapabilityRequirement::Required,
            }
        } else {
            CachePolicy::Disabled
        };
        let output = if plan == Plan::StructuredOutput {
            OutputPolicy::new(
                OutputFormat::structured(json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {"answer": {"type": "string"}},
                    "required": ["answer"],
                    "additionalProperties": false
                }))
                .unwrap(),
                CapabilityRequirement::Required,
            )
            .unwrap()
        } else {
            OutputPolicy::default()
        };
        let request = ModelRequest::builder(
            selected(b"messages-parity"),
            effective(b"messages-parity"),
            ConversationView::from_items(history).unwrap(),
            RequestMetadata::for_turn(
                RunId::from_str("00000000-0000-4000-8000-000000000020").unwrap(),
                TurnId::from_str(&format!("00000000-0000-4000-8000-{:012x}", 0x30 + turn)).unwrap(),
                AttemptId::from_str(&format!("00000000-0000-4000-8000-{:012x}", 0x40 + turn))
                    .unwrap(),
                Timestamp::new(1_800_000_000, 0).unwrap(),
            ),
        )
        .tools(tools)
        .tool_choice(choice)
        .reasoning(self.route.reasoning())
        .limits(GenerationLimits::new(NonZeroU32::new(64), Vec::new()).unwrap())
        .cache(cache)
        .output(output)
        .build()
        .unwrap();
        let request = if plan == Plan::CodeModeExec {
            let prefix = request
                .stable_prefix()
                .with_tool_projection(self.exec_projection())
                .unwrap();
            ModelRequest::from_parts(prefix, request.input().clone(), request.metadata()).unwrap()
        } else {
            request
        };
        self.descriptor
            .validate_request(request, ValidationMode::Strict)
            .unwrap()
    }

    /// Code Mode's view of `exec` as a custom grammar tool.
    fn exec_projection(&self) -> CompiledToolProjectionV2 {
        let descriptor = &self.descriptor;
        let identity = Digest::sha256(DigestDomain::ToolDefinition, 1, &[b"parity-exec"]).unwrap();
        let target = ToolProjectionTargetV2::new(
            descriptor.integration_class(),
            descriptor.protocol().as_str(),
            descriptor.route().as_str(),
            descriptor.profile().as_str(),
            descriptor.protocol().as_str(),
            descriptor.requested_model().as_str(),
            descriptor.requested_model().as_str(),
            effective(b"messages-parity"),
            1,
        )
        .unwrap();
        let exec = ToolName::new("exec").unwrap();
        let definition = ProjectedToolDefinitionV2::new_custom(
            exec.clone(),
            vec![exec.clone()],
            exec,
            "Run a program",
            Utf8TextContractV1::new(65_536).unwrap(),
            ProjectedCustomToolFormatV2::lark("start: /[\\s\\S]+/").unwrap(),
            PortableToolSchemaV2::new(json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {"result": {"type": "string"}},
                "required": ["result"],
                "additionalProperties": false,
            }))
            .unwrap(),
            identity,
        )
        .unwrap();
        CompiledToolProjectionV2::new(target, identity, identity, vec![definition]).unwrap()
    }

    fn cx(&self) -> LowerCx<'_> {
        LowerCx {
            compat: &self.compat,
            descriptor: &self.descriptor,
            context: &self.context,
            model: self.route.model(),
            // Claude OAuth caps at the model's request default.
            max_output: NonZeroU32::new(if self.route == Route::ClaudeOAuth {
                32_000
            } else {
                64
            })
            .unwrap(),
            wire_identity: &self.wire_identity,
            extensions: &self.extensions,
        }
    }
}

/// The request bodies a golden recorded, with the Claude billing block the
/// route's `finalize_body` hook prepends removed: it depends on the route,
/// not the grammar.
fn golden_bodies(route: Route, plan: Plan) -> (Vec<String>, String) {
    let golden = golden(&format!("requests/{}/{}.txt", route.name(), plan.name()));
    let mut bodies = Vec::new();
    let mut lines = golden.lines();
    while let Some(line) = lines.next() {
        if line.starts_with("POST ") {
            let body = lines
                .by_ref()
                .skip_while(|line| !line.is_empty())
                .nth(1)
                .unwrap();
            bodies.push(strip_billing(body));
        }
    }
    let outcome = golden
        .split("=== outcome\n")
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    (bodies, outcome)
}

fn strip_billing(body: &str) -> String {
    let marker = r#"{"type":"text","text":"x-anthropic-billing-header:"#;
    let Some(start) = body.find(marker) else {
        return body.to_owned();
    };
    let end = start + body[start..].find(r#""},"#).unwrap() + 3;
    format!("{}{}", &body[..start], &body[end..])
}

/// Runs `plan` turn by turn through the codec: lower, compare with the
/// golden body, decode the scripted reply with the call's binding, and
/// replay its output in the next turn.
fn request_parity(route: Route, plan: Plan) -> Result<(), String> {
    let fixture = Fixture::new(route);
    let (expected, outcome) = golden_bodies(route, plan);
    let mut history = first_history(plan);
    let mut canon = Canon::default();
    for (turn, reply) in plan.replies().iter().enumerate() {
        let lowered = prepare(
            &fixture.plan(plan, history.clone(), turn as u128),
            &fixture.cx(),
        );
        let Some(golden_body) = expected.get(turn) else {
            return refusal_parity(route, plan, &outcome, lowered.map(|_| ()));
        };
        let (lowered, binding) = lowered.map_err(|error| format!("{route:?} {plan:?}: {error}"))?;
        let body = unnumbered(&canon.text(std::str::from_utf8(&lowered.body).unwrap()));
        if body != unnumbered(golden_body) {
            return Err(format!(
                "{route:?} {plan:?} turn {}\n--- expected\n{golden_body}\n--- actual\n{body}",
                turn + 1
            ));
        }
        assert_eq!(lowered.replay_safety, ReplaySafety::CostOnly);
        assert_eq!(lowered.output_limit, NonZeroU32::new(64));
        assert_eq!(lowered.image_count, u32::from(plan == Plan::ImageInput));
        let mut events = Vec::new();
        let response = decode(
            decoder(binding, 0x1000 * (turn as u128 + 1)),
            &reply_sse(route.model(), reply),
            &mut events,
        )
        .map_err(|error| format!("{route:?} {plan:?}: decode: {error:?}"))?;
        history = next_history(history, response.output(), turn as u128);
    }
    if expected.len() == plan.replies().len() {
        Ok(())
    } else {
        Err(format!(
            "{route:?} {plan:?}: the golden recorded {} requests",
            expected.len()
        ))
    }
}

/// A plan the oracle recorded no request for. Structured output and free-form
/// tools are the codec's refusals; `OpenRouter` refused prompt-cache intent
/// at configuration, which is the route's, not the grammar's.
fn refusal_parity(
    route: Route,
    plan: Plan,
    outcome: &str,
    lowered: Result<(), crate::codec::LowerError>,
) -> Result<(), String> {
    let expected = match plan {
        Plan::CodeModeExec => Some("Messages does not admit projected free-form local tools"),
        Plan::StructuredOutput => {
            Some("structured output is outside the admitted Messages profile")
        }
        Plan::CacheBreakpoints if route == Route::OpenRouter => None,
        _ => {
            return Err(format!(
                "{route:?} {plan:?}: no request recorded: {outcome}"
            ));
        }
    };
    match (expected, lowered) {
        (None, Ok(())) => Ok(()),
        (Some(message), Err(error))
            if error.kind() == ModelPreparationErrorKind::UnsupportedCapability
                && error.to_string() == message =>
        {
            Ok(())
        }
        (_, outcome) => Err(format!("{route:?} {plan:?}: unexpected {outcome:?}")),
    }
}

fn route_parity(route: Route) {
    let failures: Vec<String> = Plan::ALL
        .into_iter()
        .filter_map(|plan| request_parity(route, plan).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn anthropic_api_requests_lower_to_their_parity_goldens() {
    route_parity(Route::AnthropicApi);
}

#[test]
fn claude_oauth_requests_lower_to_their_parity_goldens() {
    route_parity(Route::ClaudeOAuth);
}

#[test]
fn openrouter_messages_requests_lower_to_their_parity_goldens() {
    route_parity(Route::OpenRouter);
}

/// The first turn of `ReasoningReplay` on the Anthropic API, decoded, and
/// the second turn's history replaying its signed thinking.
fn signed_history(fixture: &Fixture) -> Vec<ConversationItem> {
    let history = first_history(Plan::ReasoningReplay);
    let (_, binding) = prepare(
        &fixture.plan(Plan::ReasoningReplay, history.clone(), 0),
        &fixture.cx(),
    )
    .unwrap();
    let reply = (true, Some("thought through"), Vec::new());
    let response = decode(
        decoder(binding, 0x1000),
        &reply_sse(fixture.route.model(), &reply),
        &mut Vec::new(),
    )
    .unwrap();
    next_history(history, response.output(), 0)
}

#[test]
fn strict_replay_refuses_a_foreign_signature_until_the_turn_is_completed() {
    let source = Fixture::new(Route::AnthropicApi);
    let history = signed_history(&source);
    // Another account's signature is never sent, and an open turn refuses it.
    let mut other = Fixture::new(Route::AnthropicApi);
    let authority = RuntimeModelAuthority::new(
        &other.descriptor,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"other account"]).unwrap(),
        Digest::sha256(DigestDomain::ModelBinding, 1, &[b"credential"]).unwrap(),
        1,
        Timestamp::new(1_800_000_000, 0).unwrap(),
        None,
    )
    .unwrap();
    other.context =
        ModelPreparationContext::new(authority, Timestamp::new(1_800_000_000, 0).unwrap());
    let plan = other.plan(Plan::ReasoningReplay, history.clone(), 1);
    let error = prepare(&plan, &other.cx()).map(|_| ()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "opaque replay target binding mismatch: account"
    );
    // Once the runtime proves the assistant turn completed, the thinking is
    // omitted with one transition notice and the answer text is kept.
    let prefix = plan
        .request()
        .input()
        .semantic_prefix_identity(history.len() - 1)
        .unwrap();
    other.context = other.context.clone().with_completed_history_prefix(prefix);
    let (lowered, binding) = prepare(&plan, &other.cx()).unwrap();
    let body = std::str::from_utf8(&lowered.body).unwrap();
    assert!(
        !body.contains("parity-signature") && !body.contains("parity reasoning"),
        "{body}"
    );
    assert!(
        body.contains(
            r#"{"role":"assistant","content":[{"type":"text","text":"thought through"}]}"#
        ),
        "{body}"
    );
    assert_eq!(binding.diagnostics.len(), 1);
    assert!(
        binding.diagnostics[0]
            .history_projection_identity()
            .is_some()
    );
    // The same history on its own binding replays the signature exactly.
    let (lowered, _) = prepare(
        &source.plan(Plan::ReasoningReplay, history, 1),
        &source.cx(),
    )
    .unwrap();
    assert!(
        std::str::from_utf8(&lowered.body)
            .unwrap()
            .contains(r#""signature":"parity-signature""#)
    );
}

#[test]
fn an_enabled_route_plugin_makes_the_body_a_server_effect() {
    let mut fixture = Fixture::new(Route::OpenRouter);
    let history = first_history(Plan::Text);
    let plan = fixture.plan(Plan::Text, history, 0);
    assert_eq!(
        prepare(&plan, &fixture.cx()).unwrap().0.replay_safety,
        ReplaySafety::CostOnly
    );
    fixture.extensions["plugins"] = json!([{"id": "web", "enabled": true}]);
    assert_eq!(
        prepare(&plan, &fixture.cx()).unwrap().0.replay_safety,
        ReplaySafety::ServerEffect
    );
    fixture
        .extensions
        .insert("transforms".to_owned(), json!([]));
    let error = prepare(&plan, &fixture.cx()).map(|_| ()).unwrap_err();
    assert_eq!(
        error.kind(),
        ModelPreparationErrorKind::InvalidConfiguration
    );
}

#[test]
fn provider_errors_keep_the_type_and_name_context_overflow() {
    let overflow = super::CODEC.provider_error(
        400,
        br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
    );
    assert_eq!(overflow.code.as_deref(), Some("invalid_request_error"));
    assert!(overflow.context_overflow);
    let overloaded = super::CODEC.provider_error(
        529,
        br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
    );
    assert_eq!(overloaded.code.as_deref(), Some("overloaded_error"));
    assert!(!overloaded.context_overflow);
    let mut huge = br#"{"error":{"type":"overloaded_error","message":""#.to_vec();
    huge.resize(70 * 1024, b'x');
    assert_eq!(
        super::CODEC.provider_error(529, &huge),
        crate::codec::ProviderErrorFacts::default()
    );
}

#[test]
fn a_stream_cut_after_a_tool_input_or_without_its_terminal_never_completes() {
    let reply = (false, None, vec![("call_parity_1", r#"{"q":"fir"#)]);
    let sse = reply_sse("claude-sonnet-5", &reply).replace(
        r#""stop_reason":"tool_use""#,
        r#""stop_reason":"max_tokens""#,
    );
    let response = decode(decoder(stream_binding(false), 1), &sse, &mut Vec::new()).unwrap();
    // An output limit revokes the cut client call: no output, Length.
    assert_eq!(response.output(), &[] as &[ConversationItem]);
    assert_eq!(
        response.finish().reason(),
        plakous_model::FinishReason::Length
    );
    let truncated = &sse[..sse.find("event: message_stop").unwrap()];
    let error = decode(
        decoder(stream_binding(false), 1),
        truncated,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ModelErrorKind::IncompleteResponse);
}
