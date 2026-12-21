//! Request parity against the `openrouter_chat` and `openai_compat` parity
//! goldens, driven through this codec's decoder between turns, and stream
//! tolerance and refusal cases.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use plakous_model::{
    Actor, AttemptId, BranchId, Capability, CapabilityConstraints, CapabilitySet, ConfiguredTool,
    ContentBlock, ConversationItem, ConversationView, Digest, DigestDomain, EntryId,
    FactProvenance, FactSource, FeatureSupport, FinishReason, GenerationLimits, ImageBlock,
    MediaSource, ModelAdapterProfileId, ModelCacheAffinity, ModelErrorKind, ModelEvent, ModelId,
    ModelPreparationContext, ModelRequest, ProtocolId, Provenance, ReasoningVisibility,
    RequestMetadata, ResolvedModelDescriptor, RouteId, RunId, RuntimeModelAuthority, SessionId,
    Support, TextBlock, Timestamp, ToolChoice, ToolConcurrency, ToolDefinition, ToolEffect,
    ToolExecutionOwner, ToolInputContract, ToolName, ToolOutputContract, ToolResultBlock,
    ToolResultKind, ToolResultPart, TurnId, Utf8TextContractV1,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::compat::{OPENROUTER, compatible};
use super::*;
use crate::codec::{DecodeCx, LowerCx, Lowered, ReplaySafety, RouterPreferences, Routing};
use crate::registry::{ChatCompat, Compat, ReasoningField};
use crate::transport::{SseDecoder, SseLimits};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The request body the codec prepares for `plan`.
fn lowered(plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<Lowered, LowerError> {
    CHAT.prepare(plan, cx).map(|prepared| prepared.lowered)
}

const OPENROUTER_MODEL: &str = "vendor/model-v1";
const COMPAT_MODEL: &str = "parity-compat-model";

/// A 1x1 transparent PNG, the parity image.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

/// One Chat route as the parity oracle drives it.
struct Route {
    golden: &'static str,
    model: &'static str,
    compat: Compat,
    routing: Option<Routing>,
    descriptor: ResolvedModelDescriptor,
    context: ModelPreparationContext,
}

fn digest(domain: DigestDomain, label: &[u8]) -> TestResult<Digest> {
    Ok(Digest::sha256(domain, 1, &[label])?)
}

impl Route {
    fn new(golden: &'static str, model: &'static str, flags: ChatCompat) -> TestResult<Self> {
        let provenance = FactProvenance::new(
            FactSource::TestFixture,
            Timestamp::new(1_700_000_000, 0)?,
            None,
        );
        let features = [
            Capability::Streaming,
            Capability::Tools,
            Capability::ParallelTools,
            Capability::Reasoning,
            Capability::ImageInput,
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
            ProtocolId::new(format!("{golden}.test"))?,
            RouteId::new(format!("{golden}-test"))?,
            ModelId::new(model)?,
            None,
            None,
            ModelAdapterProfileId::new("chat-codec-test")?,
            CapabilitySet::new(features, BTreeMap::new()),
        );
        let now = Timestamp::new(1_700_000_100, 0)?;
        let authority = RuntimeModelAuthority::new(
            &descriptor,
            digest(DigestDomain::ModelBinding, b"chat-account")?,
            digest(DigestDomain::ModelBinding, b"chat-authority")?,
            1,
            now,
            None,
        )?;
        let id = |value: &str| value.parse::<Uuid>();
        let affinity = ModelCacheAffinity::from_runtime_entropy(
            SessionId::try_from(id("00000000-0000-4000-8000-0000000005e5")?)?,
            BranchId::try_from(id("00000000-0000-4000-8000-0000000000b1")?)?,
            0,
            [7; 32],
        )?;
        let context = ModelPreparationContext::new(authority, now).with_cache_affinity(affinity);
        Ok(Self {
            golden,
            model,
            compat: Compat::Chat(flags),
            routing: None,
            descriptor,
            context,
        })
    }

    fn openrouter() -> TestResult<Self> {
        let mut route = Self::new("openrouter_chat", OPENROUTER_MODEL, OPENROUTER)?;
        route.routing = Some(Routing {
            provider: RouterPreferences {
                allow_fallbacks: false,
                require_parameters: true,
                data_collection: Some("deny"),
                zdr: Some(true),
            },
            disabled_plugins: &["context-compression"],
        });
        Ok(route)
    }

    fn compatible() -> TestResult<Self> {
        Self::new("openai_compat", COMPAT_MODEL, compatible(false, true))
    }

    fn lower_cx(&self) -> LowerCx<'_> {
        LowerCx {
            compat: &self.compat,
            descriptor: &self.descriptor,
            context: &self.context,
            model: self.model,
            max_output: NonZeroU32::new(64).unwrap(),
            wire_identity: empty_identity(),
            routing: self.routing.as_ref(),
        }
    }

    fn decode_cx(&self) -> DecodeCx<'_> {
        DecodeCx {
            compat: &self.compat,
            protocol: self.descriptor.protocol().as_str(),
            model: self.model,
            account: None,
            output_limit: None,
        }
    }

    fn plan(
        &self,
        tools: Vec<ConfiguredTool>,
        items: Vec<ConversationItem>,
    ) -> TestResult<ValidatedRequestPlan> {
        let choice = if tools.is_empty() {
            ToolChoice::None
        } else {
            ToolChoice::Auto
        };
        let selected = serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::SelectedProviderConfiguration,
            5,
            &[b"chat-selected"],
        )?)?)?;
        let effective = serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"chat-effective"],
        )?)?)?;
        let request = ModelRequest::builder(
            selected,
            effective,
            ConversationView::from_items(items)?,
            RequestMetadata::for_turn(
                RunId::try_from(Uuid::from_u128(1))?,
                TurnId::try_from(Uuid::from_u128(2))?,
                AttemptId::try_from(Uuid::from_u128(3))?,
                Timestamp::new(1_700_000_001, 0)?,
            ),
        )
        .tools(tools)
        .tool_choice(choice)
        .limits(GenerationLimits::new(NonZeroU32::new(64), Vec::new())?)
        .build()?;
        Ok(self.descriptor.validate_request(request)?)
    }

    /// The POST bodies of one golden, in order.
    fn golden_bodies(&self, plan: &str) -> TestResult<Vec<String>> {
        let path = format!(
            "{}/tests/parity/goldens/requests/{}/{plan}.txt",
            env!("CARGO_MANIFEST_DIR"),
            self.golden
        );
        let golden = std::fs::read_to_string(path)?;
        Ok(golden
            .split("=== request ")
            .filter(|request| request.contains("\nPOST "))
            .filter_map(|request| request.split_once("\n\n"))
            .map(|(_, body)| body.lines().next().unwrap_or_default().to_owned())
            .collect())
    }
}

fn empty_identity() -> &'static BTreeMap<String, String> {
    static EMPTY: std::sync::OnceLock<BTreeMap<String, String>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(BTreeMap::new)
}

fn entry(ordinal: u128) -> TestResult<EntryId> {
    Ok(EntryId::try_from(Uuid::from_u128(
        0x4000_8000_0000_0000_0000 + ordinal,
    ))?)
}

fn user(ordinal: u128, blocks: Vec<ContentBlock>) -> TestResult<ConversationItem> {
    Ok(ConversationItem::new(
        entry(ordinal)?,
        Actor::User,
        blocks,
        Provenance::UserInput,
    )?)
}

fn text(value: &str) -> TestResult<ContentBlock> {
    Ok(ContentBlock::Text(TextBlock::new(value, None)?))
}

fn tool(name: &str, input: ToolInputContract) -> TestResult<ConfiguredTool> {
    Ok(ConfiguredTool::new(ToolDefinition::new(
        ToolName::new(name)?,
        "1.0.0",
        "Look up a value",
        input,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        ToolEffect::ReadOnly,
    )?))
}

fn lookup() -> TestResult<ConfiguredTool> {
    tool(
        "lookup",
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"q": {"type": "string"}},
            "required": ["q"],
            "additionalProperties": false
        }))?,
    )
}

/// One scripted streamed reply, shaped as the parity peer sends it.
#[derive(Default)]
struct Reply {
    reasoning: bool,
    text: Option<&'static str>,
    calls: Vec<(&'static str, &'static str, &'static str)>,
}

impl Reply {
    fn text(text: &'static str) -> Self {
        Self {
            text: Some(text),
            ..Self::default()
        }
    }

    fn sse(&self, model: &str) -> String {
        let chunk = |choices: Value| json!({"id":"chat_parity","object":"chat.completion.chunk","created":1_787_623_695,"model":model,"choices":choices});
        let mut chunks = vec![chunk(
            json!([{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]),
        )];
        if self.reasoning {
            chunks.push(chunk(json!([{"index":0,"delta":{"reasoning_content":"parity reasoning"},"finish_reason":null}])));
        }
        if let Some(text) = self.text {
            chunks.push(chunk(
                json!([{"index":0,"delta":{"content":text},"finish_reason":null}]),
            ));
        }
        for (index, (id, name, arguments)) in self.calls.iter().enumerate() {
            chunks.push(chunk(json!([{"index":0,"delta":{"tool_calls":[{"index":index,"id":id,"type":"function","function":{"name":name,"arguments":arguments}}]},"finish_reason":null}])));
        }
        let finish = if self.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        chunks.push(chunk(
            json!([{"index":0,"delta":{},"finish_reason":finish}]),
        ));
        let mut usage = chunk(json!([]));
        usage["usage"] = json!({"prompt_tokens":12,"completion_tokens":5,"total_tokens":17});
        chunks.push(usage);
        let mut body = data(&chunks);
        body.push_str("data: [DONE]\n\n");
        body
    }
}

type Decoded = (Vec<ModelEvent>, ModelResponse);

/// Decodes `body` for the call `plan` lowered on `route`.
fn decode(route: &Route, plan: &ValidatedRequestPlan, body: &str) -> Result<Decoded, DecodeError> {
    let scope = ChatCodec::scope(plan, &route.lower_cx())
        .map_err(|error| DecodeError::invalid_event(error.to_string()))?;
    decode_with(route, scope, body)
}

fn decode_with(route: &Route, scope: ChatScope, body: &str) -> Result<Decoded, DecodeError> {
    let mut decoder = ChatCodec::stream(&route.decode_cx(), scope);
    let mut sse = SseDecoder::new(SseLimits {
        max_line_bytes: 1 << 20,
        max_event_bytes: 1 << 22,
    });
    let mut events = Vec::new();
    for frame in sse.push(body.as_bytes()).expect("framing") {
        decoder.push(frame, &mut events)?;
    }
    Ok((events, decoder.finish()?))
}

fn data(chunks: &[Value]) -> String {
    chunks.iter().fold(String::new(), |mut body, chunk| {
        body.push_str("data: ");
        body.push_str(&chunk.to_string());
        body.push_str("\n\n");
        body
    })
}

/// The parity runtime's next history: the decoded output, a result for
/// every call, then a user message.
fn next_history(
    mut history: Vec<ConversationItem>,
    output: &[ConversationItem],
    turn: u128,
) -> TestResult<Vec<ConversationItem>> {
    history.extend_from_slice(output);
    let mut results = Vec::new();
    for block in output.iter().flat_map(ConversationItem::blocks) {
        if let ContentBlock::ToolCall(call) = block {
            results.push(ContentBlock::ToolResult(ToolResultBlock::new(
                call.call_id(),
                ToolExecutionOwner::Local,
                ToolResultKind::Success,
                vec![ToolResultPart::Text(TextBlock::new(
                    format!("result for {}", call.raw_arguments()),
                    None,
                )?)],
                call.correlation().clone(),
            )?));
        }
    }
    if !results.is_empty() {
        history.push(ConversationItem::new(
            entry(0x200 + turn)?,
            Actor::Tool,
            results,
            Provenance::ToolExecution,
        )?);
    }
    history.push(user(0x300 + turn, vec![text("Continue.")?])?);
    Ok(history)
}

/// Lowers every turn of a parity plan, decoding the scripted reply between
/// turns, and compares each body with the golden's POST bodies.
fn parity(
    route: &Route,
    name: &str,
    tools: &[ConfiguredTool],
    first: Vec<ContentBlock>,
    replies: &[Reply],
) -> TestResult {
    let mut history = vec![user(0x100, first)?];
    let mut bodies = Vec::new();
    for (turn, reply) in replies.iter().enumerate() {
        let plan = route.plan(tools.to_vec(), history.clone())?;
        let lowered = lowered(&plan, &route.lower_cx())?;
        assert_eq!(lowered.replay_safety, ReplaySafety::CostOnly);
        bodies.push(String::from_utf8(lowered.body)?);
        let (_, response) = decode(route, &plan, &reply.sse(route.model))?;
        history = next_history(history, response.output(), turn as u128)?;
    }
    assert_eq!(
        bodies,
        route.golden_bodies(name)?,
        "{}/{name}",
        route.golden
    );
    Ok(())
}

fn route_parity(route: &Route, image: bool) -> TestResult {
    let ask = || text("Answer the parity fixture.");
    let call = |id, q| (id, "lookup", q);
    parity(
        route,
        "text",
        &[],
        vec![ask()?],
        &[Reply::text("parity reply")],
    )?;
    let tools = [lookup()?];
    let one = Reply {
        calls: vec![call("call_parity_1", r#"{"q":"first"}"#)],
        ..Reply::default()
    };
    parity(
        route,
        "tools",
        &tools,
        vec![ask()?],
        &[one, Reply::text("done")],
    )?;
    let two = Reply {
        calls: vec![
            call("call_parity_1", r#"{"q":"first"}"#),
            call("call_parity_2", r#"{"q":"second"}"#),
        ],
        ..Reply::default()
    };
    parity(
        route,
        "parallel_tool_results",
        &tools,
        vec![ask()?],
        &[two, Reply::text("done")],
    )?;
    let reasoning = Reply {
        reasoning: true,
        ..Reply::text("thought through")
    };
    parity(
        route,
        "reasoning_replay",
        &[],
        vec![ask()?],
        &[reasoning, Reply::text("done")],
    )?;
    if image {
        let png = ContentBlock::Image(ImageBlock::new(
            "image/png",
            MediaSource::bytes(PNG.to_vec())?,
        )?);
        parity(
            route,
            "image_input",
            &[],
            vec![ask()?, png],
            &[Reply::text("parity reply")],
        )?;
    }
    // The Code Mode `exec` tool is free-form: Chat refuses it before any
    // provider work, with the message the goldens record.
    let exec = tool(
        "exec",
        ToolInputContract::Utf8(Utf8TextContractV1::new(65_536)?),
    )?;
    let plan = route.plan(vec![exec], vec![user(0x100, vec![ask()?])?])?;
    let refused = lowered(&plan, &route.lower_cx()).expect_err("exec refused");
    assert_eq!(
        refused.kind(),
        plakous_model::ModelPreparationErrorKind::UnsupportedCapability
    );
    assert_eq!(refused.to_string(), "free-form tools are outside Chat V1");
    Ok(())
}

#[test]
fn openrouter_requests_match_the_parity_goldens() -> TestResult {
    route_parity(&Route::openrouter()?, true)
}

#[test]
fn compatible_requests_match_the_parity_goldens() -> TestResult {
    route_parity(&Route::compatible()?, false)
}

fn chunk(model: &str, delta: Value, finish: Option<&str>) -> Value {
    json!({"id":"gen-1","object":"chat.completion.chunk","created":1,"model":model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
}

fn usage(model: &str, cost: Value) -> Value {
    json!({"id":"gen-1","object":"chat.completion.chunk","created":1,"model":model,"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14,"prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":1},"cost":cost}})
}

fn seed(route: &Route, tools: Vec<ConfiguredTool>) -> TestResult<ValidatedRequestPlan> {
    route.plan(tools, vec![user(0x100, vec![text("seed")?])?])
}

fn failure(result: Result<Decoded, DecodeError>) -> plakous_model::ModelError {
    result
        .expect_err("the stream is refused")
        .into_model_error()
}

#[test]
fn fragmented_calls_bind_late_ids_at_any_slot_without_done() -> TestResult {
    let route = Route::openrouter()?;
    let plan = seed(&route, vec![lookup()?])?;
    let m = OPENROUTER_MODEL;
    // Slot 2 first; arguments precede the id and name; no `[DONE]` follows.
    let body = data(&[
        chunk(m, json!({"role":"assistant"}), None),
        chunk(
            m,
            json!({"tool_calls":[{"index":2,"function":{"arguments":"{\"q\":"}}]}),
            None,
        ),
        chunk(
            m,
            json!({"tool_calls":[{"index":2,"id":"call_b","type":"function","function":{"name":"lookup","arguments":"\"x\"}"}}]}),
            None,
        ),
        chunk(
            m,
            json!({"tool_calls":[{"index":5,"id":"call_c","function":{"name":"lookup","arguments":""}}]}),
            None,
        ),
        chunk(m, json!({}), Some("tool_calls")),
        usage(m, json!(0.000_25)),
    ]);
    let (events, response) = decode(&route, &plan, &body)?;
    assert_eq!(response.finish().reason(), FinishReason::ToolCalls);
    let calls: Vec<_> = response
        .output()
        .iter()
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some((
                call.correlation().remote_call_id().map(str::to_owned),
                call.raw_arguments().to_owned(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [
            (Some("call_b".to_owned()), r#"{"q":"x"}"#.to_owned()),
            (Some("call_c".to_owned()), "{}".to_owned()),
        ]
    );
    let usage = response.usage().expect("usage");
    assert_eq!(
        (
            usage.input_tokens(),
            usage.cached_input_tokens(),
            usage.cost_micros()
        ),
        (10, 3, Some(250))
    );
    assert_eq!(response.provider_request_id(), Some("gen-1"));
    assert!(matches!(
        events.first(),
        Some(ModelEvent::ResponseStarted(_))
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ModelEvent::ToolInputDelta(_)))
            .count(),
        2
    );
    Ok(())
}

#[test]
fn text_and_reasoning_stream_as_deltas_and_tolerate_compatible_quirks() -> TestResult {
    let route = Route::compatible()?;
    let plan = seed(&route, Vec::new())?;
    let m = COMPAT_MODEL;
    // A repeated role, empty and unknown members, both reasoning spellings
    // in one delta (the first binds), usage on the finish chunk, no `[DONE]`.
    let mut finish = chunk(m, json!({"content":""}), Some("stop"));
    finish["usage"] = json!({"prompt_tokens":2,"completion_tokens":3});
    let body = data(&[
        chunk(
            m,
            json!({"role":"assistant","content":"","refusal":null}),
            None,
        ),
        chunk(
            m,
            json!({"reasoning":"think ","reasoning_content":"think "}),
            None,
        ),
        chunk(
            m,
            json!({"role":"assistant","reasoning_content":"ignored","content":"Hi"}),
            None,
        ),
        chunk(
            m,
            json!({"reasoning":"more","content":" there","audio":null}),
            None,
        ),
        finish,
    ]);
    let (events, response) = decode(&route, &plan, &body)?;
    let deltas: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::TextDelta(delta) => Some(("text", delta.bytes().to_vec())),
            ModelEvent::ReasoningDelta(delta) => Some(("reasoning", delta.bytes().to_vec())),
            _ => None,
        })
        .collect();
    assert_eq!(
        deltas,
        [
            ("reasoning", b"think ".to_vec()),
            ("text", b"Hi".to_vec()),
            ("text", b" there".to_vec()),
            ("reasoning", b"more".to_vec()),
        ]
    );
    let blocks = response.output()[0].blocks();
    assert!(matches!(&blocks[0], ContentBlock::Reasoning(r) if r.text() == Some("think more")));
    assert!(matches!(&blocks[1], ContentBlock::Text(t) if t.text() == "Hi there"));
    assert_eq!(
        response.usage().map(plakous_model::Usage::output_tokens),
        Some(3)
    );
    Ok(())
}

#[test]
fn reasoning_details_replay_byte_for_byte_only_on_an_exact_route() -> TestResult {
    let exact = ChatCompat {
        exact_reasoning_replay: true,
        reasoning_field: ReasoningField::Reasoning,
        ..OPENROUTER
    };
    let route = Route::new("openrouter_chat", OPENROUTER_MODEL, exact)?;
    let plan = seed(&route, Vec::new())?;
    let m = OPENROUTER_MODEL;
    let detail = r#"{"type":"reasoning.encrypted","data":"c2VjcmV0","id":"r1"}"#;
    // Raw text, not `json!`, so the detail keeps its provider key order.
    let details = format!(
        "data: {{\"id\":\"gen-1\",\"model\":\"{m}\",\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_details\":[{detail}]}}}}]}}\n\n"
    );
    let body = [
        data(&[chunk(
            m,
            json!({"role":"assistant","reasoning":"why"}),
            None,
        )]),
        details,
        data(&[
            chunk(m, json!({"content":"answer"}), None),
            chunk(m, json!({}), Some("stop")),
        ]),
    ]
    .concat();
    let (_, response) = decode(&route, &plan, &body)?;
    let opaque = response.output()[0]
        .blocks()
        .iter()
        .filter(|block| matches!(block, ContentBlock::Reasoning(r) if r.visibility() == ReasoningVisibility::OpaqueReplay))
        .count();
    assert_eq!(opaque, 1);

    let history = next_history(
        vec![user(0x100, vec![text("seed")?])?],
        response.output(),
        0,
    )?;
    let replay = route.plan(Vec::new(), history.clone())?;
    let body = String::from_utf8(lowered(&replay, &route.lower_cx())?.body)?;
    assert!(body.contains(&format!(
        r#"{{"role":"assistant","content":"answer","reasoning":"why","reasoning_details":[{detail}]}}"#
    )));

    // A route without exact replay, or another model, refuses the detail.
    let visible = Route::openrouter()?;
    let replay = visible.plan(Vec::new(), history)?;
    assert!(lowered(&replay, &visible.lower_cx()).is_err());
    Ok(())
}

#[test]
fn a_length_stop_revokes_cut_calls_and_a_missing_finish_is_truncation() -> TestResult {
    let route = Route::openrouter()?;
    let plan = seed(&route, vec![lookup()?])?;
    let m = OPENROUTER_MODEL;
    let cut = data(&[
        chunk(
            m,
            json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"lookup","arguments":"{\"q\":\"tr"}}]}),
            None,
        ),
        chunk(m, json!({}), Some("length")),
    ]);
    let (_, response) = decode(&route, &plan, &cut)?;
    assert_eq!(response.finish().reason(), FinishReason::Length);
    assert_eq!(response.output(), []);

    let truncated = data(&[chunk(m, json!({"content":"partial"}), None)]);
    let error = failure(decode(&route, &plan, &truncated));
    assert_eq!(error.kind(), ModelErrorKind::IncompleteResponse);
    Ok(())
}

#[tokio::test]
async fn a_buffered_tool_call_before_server_error_is_sent_once() -> TestResult {
    let route = Route::openrouter()?;
    let plan = seed(&route, vec![lookup()?])?;
    let scope = ChatCodec::scope(&plan, &route.lower_cx())?;
    crate::dispatch::tests::assert_terminal_stream(
        concat!(
            r#"data: {"id":"gen-1","object":"chat.completion.chunk","created":1,"#,
            r#""model":"vendor/model-v1","choices":[{"index":0,"delta":{"tool_calls":["#,
            r#"{"index":0,"id":"c","function":{"name":"lookup","arguments":"{}"}}]}}]}"#,
            "\n\n",
            r#"data: {"error":{"code":"server_error"}}"#,
            "\n\n",
        ),
        Arc::new(move |_, _| ChatCodec::stream(&route.decode_cx(), scope.clone())),
    )
    .await;
    Ok(())
}

#[test]
fn grammar_breaks_are_refused() -> TestResult {
    let route = Route::openrouter()?;
    let plan = seed(&route, vec![lookup()?])?;
    let m = OPENROUTER_MODEL;
    let call =
        json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"lookup","arguments":"{}"}}]});
    let buffered = data(&[
        chunk(m, call.clone(), None),
        json!({"error":{"code":"server_error"}}),
    ]);
    let error = decode(&route, &plan, &buffered).expect_err("server failure");
    assert_eq!(error.in_band_class(), None);
    assert_eq!(error.into_model_error().kind(), ModelErrorKind::Unavailable);
    let cases = [
        ("empty choice", data(&[json!({"model":m,"choices":[{}]})])),
        (
            "non-stream message",
            data(&[json!({"model":m,"choices":[{"message":{"content":"x"},"delta":{}}]})]),
        ),
        (
            "nested extra",
            data(&[chunk(
                m,
                json!({"tool_calls":[{"index":0,"function":{"extra":"hidden"}}]}),
                None,
            )]),
        ),
        (
            "stop with calls",
            data(&[
                chunk(m, call.clone(), None),
                chunk(m, json!({}), Some("stop")),
            ]),
        ),
        (
            "unknown finish",
            data(&[chunk(m, json!({"content":"x"}), Some("function_call"))]),
        ),
        (
            "another model",
            data(&[chunk("vendor/other", json!({"content":"x"}), Some("stop"))]),
        ),
        (
            "output after finish",
            data(&[
                chunk(m, json!({"content":"x"}), Some("stop")),
                chunk(m, json!({"content":"y"}), None),
            ]),
        ),
        (
            "hosted call",
            data(&[chunk(
                m,
                json!({"tool_calls":[{"index":0,"id":"c","type":"web_search"}]}),
                None,
            )]),
        ),
        (
            "bad usage",
            data(&[
                chunk(m, json!({"content":"x"}), Some("stop")),
                json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":5}}),
            ]),
        ),
        (
            "after done",
            format!(
                "{}data: [DONE]\n\n{}",
                data(&[chunk(m, json!({"content":"x"}), Some("stop"))]),
                data(&[chunk(m, json!({}), None)])
            ),
        ),
        (
            "not an object",
            data(&[chunk(
                m,
                json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"lookup","arguments":"[1]"}}]}),
                Some("tool_calls"),
            )]),
        ),
    ];
    for (case, body) in cases {
        assert_eq!(
            failure(decode(&route, &plan, &body)).kind(),
            ModelErrorKind::InvalidEvent,
            "{case}"
        );
    }
    Ok(())
}

#[test]
fn in_band_errors_keep_their_typed_status() -> TestResult {
    use crate::codec::InBand::{Deadline, Overloaded, ServerError};
    let route = Route::openrouter()?;
    let plan = seed(&route, Vec::new())?;
    let cases = [
        (
            json!({"code":429,"message":"slow down"}),
            ModelErrorKind::RateLimited,
            Some(Overloaded),
        ),
        (
            json!({"code":"502","message":"upstream"}),
            ModelErrorKind::Unavailable,
            Some(Overloaded),
        ),
        (
            json!({"message":"error code: 520"}),
            ModelErrorKind::Unavailable,
            Some(Overloaded),
        ),
        (
            json!({"code":"504","message":"upstream deadline"}),
            ModelErrorKind::Timeout,
            Some(Deadline),
        ),
        (
            json!({"code":402,"message":"credits"}),
            ModelErrorKind::QuotaExceeded,
            None,
        ),
        (
            json!({"code":"server_error","message":"boom"}),
            ModelErrorKind::Unavailable,
            Some(ServerError),
        ),
        (
            json!({"code":"internal_error","message":"boom"}),
            ModelErrorKind::Unavailable,
            Some(ServerError),
        ),
        (
            json!({"code":"provider_overloaded","message":"busy"}),
            ModelErrorKind::Unavailable,
            Some(Overloaded),
        ),
        (
            json!({"code":"invalid_prompt","message":"no"}),
            ModelErrorKind::Protocol,
            None,
        ),
    ];
    for (error, kind, class) in cases {
        let body = data(&[
            chunk(OPENROUTER_MODEL, json!({"content":"partial"}), None),
            json!({"error":error,"provider":"Upstream"}),
        ]);
        let decoded = decode(&route, &plan, &body);
        assert_eq!(
            decoded.as_ref().err().and_then(DecodeError::in_band_class),
            class,
            "{error}"
        );
        let failed = failure(decoded);
        assert_eq!(failed.kind(), kind, "{error}");
        assert!(
            failed
                .message()
                .starts_with("Chat provider returned an in-band error")
        );
    }
    Ok(())
}

#[test]
fn replay_safety_is_allowlisted() -> TestResult {
    assert_eq!(
        lower::classify(br#"{"model":"m","messages":[],"plugins":[{"id":"web","enabled":true}]}"#),
        ReplaySafety::ServerEffect
    );
    assert_eq!(
        lower::classify(br#"{"model":"m","messages":[],"web_search_options":{}}"#),
        ReplaySafety::ServerEffect
    );
    assert_eq!(
        lower::classify(br#"{"model":"m","tools":[{"type":"web_search"}]}"#),
        ReplaySafety::ServerEffect
    );

    let mut route = Route::compatible()?;
    let plan = seed(&route, Vec::new())?;
    route.compat = Compat::Chat(ChatCompat {
        output_limit_field: "max_completion_tokens",
        ..compatible(false, true)
    });
    let lowered = lowered(&plan, &route.lower_cx())?;
    let body: Value = serde_json::from_slice(&lowered.body)?;
    assert_eq!(body["max_completion_tokens"], 64);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(lowered.replay_safety, ReplaySafety::CostOnly);
    Ok(())
}

#[test]
fn provider_errors_read_context_overflow_from_relayed_text() {
    let facts = CHAT.provider_error(
        400,
        br#"{"error":{"code":400,"message":"Provider returned error","metadata":{"raw":"This model's maximum context length is 8192 tokens"}}}"#,
    );
    assert!(facts.context_overflow);
    assert!(
        !CHAT
            .provider_error(400, br#"{"error":{"message":"bad"}}"#)
            .context_overflow
    );
}

/// Journal decoder state recovers only for the descriptor and account it
/// was lowered for.
#[test]
fn journal_recovery_binds_the_descriptor_and_account() -> TestResult {
    let route = Route::compatible()?;
    let plan = seed(&route, Vec::new())?;
    let state = ChatCodec
        .prepare(&plan, &route.lower_cx())?
        .recovery
        .ok_or("recovery state")?;
    let account = route.context.authority().account_binding();
    let cx = |account| DecodeCx {
        account,
        ..route.decode_cx()
    };
    let recover =
        |cx: &DecodeCx<'_>, descriptor| ChatCodec.recover(&state, cx, descriptor, None).is_some();
    assert!(recover(&cx(Some(account)), &route.descriptor));
    let other = digest(DigestDomain::ModelBinding, b"other-account")?;
    assert!(!recover(&cx(Some(other)), &route.descriptor));
    assert!(!recover(&cx(None), &route.descriptor));
    let moved = Route::new("openai_compat", "other-model", compatible(false, true))?;
    assert_eq!(moved.descriptor.route(), route.descriptor.route());
    assert!(!recover(&cx(Some(account)), &moved.descriptor));
    Ok(())
}
