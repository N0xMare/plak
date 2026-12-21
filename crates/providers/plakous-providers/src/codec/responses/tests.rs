//! The parity harness owns the histories, tools, peer replies and UUID
//! normalization. Supply a descriptor directly to exercise the codec without HTTP.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;

use plakous_model::*;
use serde_json::{Value, json};

use super::*;
use crate::codec::{
    DecodeError, Progress, ReplaySafety, RouterPreferences, Routing, canon as golden,
};
use crate::registry::{Instructions, ResponsesCompat};
use crate::transport::{SseDecoder, SseLimits, SseMessage};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[path = "../../../tests/parity/plans.rs"]
mod plans;
#[path = "../../../tests/parity/replies.rs"]
mod replies;

use plans::Plan;

fn read(path: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

struct Fixture {
    descriptor: ResolvedModelDescriptor,
    flags: ResponsesCompat,
    context: ModelPreparationContext,
    routing: Option<Routing>,
}

fn digest(domain: DigestDomain, version: u32) -> Digest {
    Digest::sha256(domain, version, &[b"responses-codec-test"]).unwrap()
}

impl Fixture {
    fn new(route: &str) -> Self {
        Self::with_features(route, &[])
    }

    fn with_features(route: &str, extra: &[Capability]) -> Self {
        let (protocol, route, model, family, flags) = match route {
            "openai_platform" => (
                "openai.responses",
                "openai.platform",
                "gpt-5.6-luna",
                "gpt-5.6",
                compat::OPENAI,
            ),
            "xai_api" => (
                "xai.platform.responses.2026-08",
                "xai.platform",
                "grok-4.6",
                "grok",
                compat::XAI,
            ),
            "openrouter_responses" => (
                "openrouter.responses.v1",
                "openrouter.responses",
                "vendor/model-v1",
                "openrouter.responses",
                compat::OPENROUTER,
            ),
            "codex" => (
                "openai.codex.responses",
                "openai.codex_subscription",
                "gpt-5.6-luna",
                "gpt-5.6",
                compat::CODEX,
            ),
            "grok" => (
                "xai.responses.grok-subscription.2026-07",
                "xai.grok",
                "grok-4.6",
                "grok",
                compat::SUPERGROK,
            ),
            _ => unreachable!(),
        };
        let now = Timestamp::new(1_800_000_000, 0).unwrap();
        let mut capabilities = BTreeMap::new();
        for feature in [
            Capability::Streaming,
            Capability::Tools,
            Capability::Reasoning,
            Capability::ImageInput,
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            if feature == Capability::ImageInput && flags == compat::OPENROUTER {
                continue;
            }
            capabilities.insert(
                feature,
                FeatureSupport::new(
                    Support::Native,
                    CapabilityConstraints::default(),
                    FactProvenance::new(FactSource::TestFixture, now, None),
                ),
            );
        }
        let descriptor = ResolvedModelDescriptor::new(
            &StandardIntegrationAuthority::release_owned(),
            ProtocolId::new(protocol).unwrap(),
            RouteId::new(route).unwrap(),
            ModelId::new(model).unwrap(),
            None,
            Some(ModelFamilyId::new(family).unwrap()),
            ModelAdapterProfileId::new("responses-codec-test").unwrap(),
            CapabilitySet::new(capabilities, BTreeMap::new()),
        );
        let account = digest(DigestDomain::ModelBinding, 1);
        let authority =
            RuntimeModelAuthority::new(&descriptor, account, account, 1, now, None).unwrap();
        let affinity = ModelCacheAffinity::from_runtime_entropy(
            "00000000-0000-4000-8000-0000000005e5".parse().unwrap(),
            "00000000-0000-4000-8000-0000000000b1".parse().unwrap(),
            0,
            [7; 32],
        )
        .unwrap();
        let routing = (flags == compat::OPENROUTER).then_some(Routing {
            provider: RouterPreferences {
                allow_fallbacks: false,
                require_parameters: true,
                data_collection: Some("deny"),
                zdr: Some(true),
            },
            disabled_plugins: &[],
        });
        Self {
            descriptor,
            flags,
            context: ModelPreparationContext::new(authority, now).with_cache_affinity(affinity),
            routing,
        }
    }

    fn request(&self, plan: Plan, history: Vec<ConversationItem>) -> ModelRequest {
        let request = self.with_tools(plan, history, plan.tools().unwrap());
        if plan == Plan::CodeModeExec {
            self.project(&request, &["exec"])
        } else {
            request
        }
    }

    fn with_tools(
        &self,
        plan: Plan,
        history: Vec<ConversationItem>,
        tools: Vec<ConfiguredTool>,
    ) -> ModelRequest {
        let selected = serde_json::from_value(json!(digest(
            DigestDomain::SelectedProviderConfiguration,
            5
        )))
        .unwrap();
        let effective = serde_json::from_value(json!(digest(
            DigestDomain::EffectiveProviderConfiguration,
            5
        )))
        .unwrap();
        let mut builder = ModelRequest::builder(
            selected,
            effective,
            ConversationView::from_items(history).unwrap(),
            RequestMetadata::for_turn(
                "00000000-0000-4000-8000-000000000020".parse().unwrap(),
                "00000000-0000-4000-8000-000000000030".parse().unwrap(),
                "00000000-0000-4000-8000-000000000040".parse().unwrap(),
                Timestamp::new(1_800_000_000, 0).unwrap(),
            ),
        )
        .limits(GenerationLimits::new(NonZeroU32::new(64), vec![]).unwrap())
        .tool_choice(if tools.is_empty() {
            ToolChoice::None
        } else {
            ToolChoice::Auto
        })
        .tools(tools);
        if self.flags != compat::OPENROUTER {
            builder = builder.reasoning(ReasoningPolicy::Enabled {
                effort: Some(ReasoningEffort::Low),
            });
        }
        if plan == Plan::CacheBreakpoints {
            builder = builder.cache(CachePolicy::Enabled);
        }
        if plan == Plan::StructuredOutput {
            builder = builder
                .output(OutputPolicy::new(OutputFormat::structured(schema()).unwrap()).unwrap());
        }
        builder.build().unwrap()
    }

    fn project(&self, request: &ModelRequest, names: &[&str]) -> ModelRequest {
        let d = &self.descriptor;
        let target = ToolProjectionTargetV2::new(
            d.integration_class(),
            d.protocol().as_str(),
            d.route().as_str(),
            d.profile().as_str(),
            d.model_family().unwrap().as_str(),
            d.requested_model().as_str(),
            d.requested_model().as_str(),
            request.effective_provider_configuration_id(),
            1,
        )
        .unwrap();
        let identity = digest(DigestDomain::ToolDefinition, 1);
        let definitions = names
            .iter()
            .map(|&name| {
                let tool = ToolName::new(name).unwrap();
                ProjectedToolDefinitionV2::new_custom(
                    tool.clone(),
                    vec![tool.clone()],
                    tool,
                    "Run a program",
                    Utf8TextContractV1::new(65_536).unwrap(),
                    ProjectedCustomToolFormatV2::lark(GRAMMAR).unwrap(),
                    PortableToolSchemaV2::new(schema()).unwrap(),
                    identity,
                )
                .unwrap()
            })
            .collect();
        let projection =
            CompiledToolProjectionV2::new(target, identity, identity, definitions).unwrap();
        ModelRequest::from_parts(
            request
                .stable_prefix()
                .with_tool_projection(projection)
                .unwrap(),
            request.input().clone(),
            request.metadata(),
        )
        .unwrap()
    }

    fn codec(&self, request: ModelRequest) -> Responses {
        let plan = self.descriptor.validate_request(request).unwrap();
        Responses::new(&plan, &self.descriptor)
    }

    fn lower(&self, codec: &Responses) -> Result<Lowered, LowerError> {
        codec.lower(
            codec.plan.as_ref().unwrap(),
            &LowerCx {
                compat: &Compat::Responses(self.flags),
                descriptor: &self.descriptor,
                context: &self.context,
                model: self.descriptor.requested_model().as_str(),
                max_output: NonZeroU32::new(256).unwrap(),
                wire_identity: &BTreeMap::new(),
                routing: self.routing.as_ref(),
            },
        )
    }

    fn decode(
        &self,
        codec: &Responses,
        source: &str,
        out: &mut Vec<ModelEvent>,
    ) -> Result<ModelResponse, DecodeError> {
        let mut decoder = codec.decoder(&DecodeCx {
            compat: &Compat::Responses(self.flags),
            protocol: self.descriptor.protocol().as_str(),
            model: self.descriptor.requested_model().as_str(),
            account: Some(self.context.authority().account_binding()),
            output_limit: NonZeroU32::new(64),
        });
        let mut framer = Framer::new(SseLimits::default());
        for bytes in source.as_bytes().chunks(7) {
            for frame in framer.push(bytes)? {
                decoder.push(frame, out)?;
            }
        }
        framer.finish()?;
        decoder.finish()
    }
}

fn schema() -> Value {
    json!({"$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object", "properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false})
}

const GRAMMAR: &str = r"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
";

fn request_parity(route: &str) {
    let fixture = Fixture::new(route);
    let mut counts = (0, 0, 0);
    for plan in Plan::ALL {
        let case = format!("{route}/{}", plan.name());
        let golden = read(&format!("tests/parity/goldens/requests/{case}.txt"));
        let mut bodies = golden.lines().filter(|line| line.starts_with('{'));
        let mut history = plan.history().unwrap();
        for (turn, reply) in plan.replies().iter().enumerate() {
            let request = fixture.request(plan, history.clone());
            let validated = fixture.descriptor.validate_request(request);
            if golden.contains("configuration refused:") {
                assert!(
                    matches!(validated, Err(ValidationError::RequiredCapability { .. })),
                    "{case}"
                );
                counts.1 += 1;
                break;
            }
            let codec = Responses::new(&validated.unwrap(), &fixture.descriptor);
            let lowered = fixture.lower(&codec);
            if golden.contains("refused at preparation:") {
                assert_eq!(
                    lowered.unwrap_err().kind(),
                    ModelPreparationErrorKind::UnsupportedCapability,
                    "{case}"
                );
                counts.2 += 1;
                break;
            }
            let lowered = lowered.unwrap();
            assert_eq!(
                std::str::from_utf8(&lowered.body).unwrap(),
                bodies.next().unwrap(),
                "{case} turn {turn}"
            );
            assert_eq!(lowered.image_count, u32::from(plan == Plan::ImageInput));
            assert_eq!(lowered.output_limit, NonZeroU32::new(64));
            assert_eq!(lowered.replay_safety, ReplaySafety::CostOnly);
            counts.0 += 1;
            let source = reply.responses(fixture.descriptor.requested_model().as_str());
            let answer = fixture.decode(&codec, &source, &mut vec![]).unwrap();
            assert!(golden.contains(&format!(
                "turn {}: completed: {:?}",
                turn + 1,
                answer.finish().reason()
            )));
            history = Plan::next_history(history, answer.output(), turn as u128).unwrap();
        }
        assert!(bodies.next().is_none(), "uncompared body in {case}");
    }
    assert_eq!(
        counts,
        match route {
            "openai_platform" => (9, 2, 0),
            "xai_api" => (8, 2, 1),
            "openrouter_responses" => (7, 2, 2),
            _ => unreachable!(),
        }
    );
}

#[test]
fn openai_platform_requests() {
    request_parity("openai_platform");
}
#[test]
fn xai_api_requests() {
    request_parity("xai_api");
}
#[test]
fn openrouter_responses_requests() {
    request_parity("openrouter_responses");
}

// The old route supplied a different validated plan. Match its replay account
// exactly (including the resulting envelope digest), and require this plan's
// own digest on both the start and the aggregate.
fn expected(mut value: Value, plan: Digest) -> Value {
    let response = if value.get("ResponseCompleted").is_some() {
        &mut value["ResponseCompleted"]
    } else if value.get("ResponseStarted").is_some() {
        &mut value["ResponseStarted"]
    } else {
        &mut value
    };
    if let Some(digest) = response.get_mut("plan_digest") {
        *digest = json!(plan);
    }
    value
}

fn stream_parity(directory: &str, stem: &str) {
    let golden = read(&format!(
        "tests/parity/goldens/streams/{directory}/{stem}.txt"
    ));
    let (events, terminal) = golden.split_once("=== terminal\n").unwrap();
    let router = directory == "openrouter";
    let mut fixture = Fixture::new(if router {
        "openrouter_responses"
    } else {
        "openai_platform"
    });
    let model = fixture.descriptor.requested_model().as_str();
    let path = events.split_whitespace().nth(2).unwrap();
    let reported = if router { "openai/o4-mini" } else { "gpt-5.4" };
    let mut source = read(path).replace(
        &format!("\"model\":\"{reported}\""),
        &format!("\"model\":\"{model}\""),
    );
    if !source.ends_with("\n\n") {
        source.push('\n');
    }
    let mut codec =
        fixture.codec(fixture.request(Plan::StreamFixture, Plan::StreamFixture.history().unwrap()));
    if !router {
        codec = codec.with_request_id(ModelProviderRequestId::new("req_parity").unwrap());
    }
    if terminal.trim() != "none" {
        let response: Value = serde_json::from_str(terminal).unwrap();
        let scope =
            &response["output"][0]["blocks"][1]["Opaque"]["replay"]["scope"]["ExactAccountModel"];
        let account = serde_json::from_value(scope["account"].clone()).unwrap();
        let now = Timestamp::new(1_800_000_000, 0).unwrap();
        let authority =
            RuntimeModelAuthority::new(&fixture.descriptor, account, account, 1, now, None)
                .unwrap();
        fixture.context = ModelPreparationContext::new(authority, now);
    }
    // A decoder covers one physical attempt. For a replayed stream, check
    // every recorded attempt independently; dispatch owns Retry events.
    let mut canon = golden::Canon::default();
    let mut lines = events.lines().skip(2).peekable();
    while lines.peek().is_some() {
        let mut out = vec![];
        let result = fixture.decode(&codec, &source, &mut out);
        if let Ok(response) = &result {
            out.push(ModelEvent::ResponseCompleted(response.clone()));
        }
        for event in &out {
            let actual: Value =
                serde_json::from_str(&golden::event(&mut canon, event).unwrap()).unwrap();
            let line = lines.next().unwrap();
            assert_eq!(
                actual,
                expected(serde_json::from_str(line).unwrap(), codec.binding.plan),
                "{stem}"
            );
        }
        match result {
            Ok(response) => {
                let actual: Value =
                    serde_json::from_str(&golden::event(&mut canon, &response).unwrap()).unwrap();
                assert_eq!(
                    actual,
                    expected(serde_json::from_str(terminal).unwrap(), codec.binding.plan)
                );
                assert!(lines.next().is_none());
            }
            Err(error) => {
                assert_eq!(terminal.trim(), "none");
                let error = error.into_model_error();
                if lines
                    .peek()
                    .is_some_and(|line| line.starts_with("{\"Retry\""))
                {
                    let retry: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
                    assert_eq!(retry["Retry"]["cause"]["fault"], "rate_limited");
                    assert_eq!(error.kind(), ModelErrorKind::RateLimited);
                    if retry["Retry"]["loss"]["declined_reason"].is_null() {
                        continue;
                    }
                }
                assert_eq!(
                    format!("error: {}", golden::event(&mut canon, &error).unwrap()),
                    lines.next().unwrap()
                );
                assert!(lines.next().is_none());
            }
        }
    }
}

#[test]
fn openai_callers() {
    stream_parity("openai", "response_callers");
}
#[test]
fn openai_mixed() {
    stream_parity("openai", "response_mixed");
}
#[test]
fn openai_text() {
    stream_parity("openai", "response_text");
}
#[test]
fn responses_failed() {
    stream_parity("responses", "response_failed");
}
#[test]
fn responses_incomplete() {
    stream_parity("responses", "response_incomplete");
}
#[test]
fn responses_mixed() {
    stream_parity("responses", "response_mixed");
}
#[test]
fn responses_o1_surfaces() {
    stream_parity("responses", "response_o1_surfaces");
}
#[test]
fn openrouter_sparse() {
    stream_parity("openrouter", "responses-basic-usage-sparse");
}

/// A typed terminal refusal names the provider's usage policy, never a
/// protocol fault.
#[test]
fn refusal_terminals_end_as_policy() {
    let fixture = Fixture::new("openai_platform");
    let codec = fixture.codec(fixture.request(Plan::Text, Plan::Text.history().unwrap()));
    for code in [
        "content_policy_violation",
        "content_filter",
        "cyber_safety_violation",
        "cyber_policy",
    ] {
        for field in ["code", "type"] {
            let source = format!(
                "event: response.failed\ndata: {}\n\n",
                json!({"type":"response.failed","sequence_number":0,"response":{
                    "id":"resp_refused","status":"failed","model":"gpt-5.6-luna","output":[],
                    "error":{"code":"server_error","type":"server_error",field:code,"message":"refused"}}})
            );
            let error = fixture
                .decode(&codec, &source, &mut vec![])
                .unwrap_err()
                .into_model_error();
            assert_eq!(error.kind(), ModelErrorKind::Policy, "{field}: {code}");
        }
    }
}

#[cfg(feature = "openai")]
#[tokio::test]
async fn a_changed_account_ends_the_credential_wait() {
    let f = Fixture::new("codex");
    let binding = f.context.authority().account_binding();
    let model = crate::seam::RouteModel::new(
        &crate::routes::codex_oauth::CODEX_OAUTH,
        crate::dispatch::tests::changed_account_guard(),
        crate::transport::RouteTransport::direct(),
        f.descriptor,
        "gpt-5.6-luna".into(),
        NonZeroU32::new(256).unwrap(),
        crate::auth::custody::IdentityDigest::from_bytes([7; 32]),
        binding,
        binding,
    )
    .unwrap();
    let wait = Arc::new(model).wait_for_runtime_authority();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), wait).await,
        Ok(Err(RuntimeModelAuthorityError::AccountChanged))
    ));
}

fn codex_decoder() -> DecoderFactory {
    let f = Fixture::new("codex");
    let codec = f.codec(f.request(Plan::Text, Plan::Text.history().unwrap()));
    Arc::new(move |_, _| {
        codec.decoder(&DecodeCx {
            compat: &Compat::Responses(f.flags),
            protocol: f.descriptor.protocol().as_str(),
            model: f.descriptor.requested_model().as_str(),
            account: Some(f.context.authority().account_binding()),
            output_limit: NonZeroU32::new(64),
        })
    })
}

#[tokio::test]
async fn codex_done_only_answers_before_a_server_error_are_sent_once() {
    for source in [
        concat!(
            r#"data: {"type":"response.output_text.done","sequence_number":0,"text":"answer"}"#,
            "\n\n",
            r#"data: {"type":"response.failed","sequence_number":1,"response":{"id":"r","#,
            r#""status":"failed","model":"gpt-5.6-luna","error":{"code":"server_error"},"output":[]}}"#,
            "\n\n",
        ),
        concat!(
            r#"data: {"type":"response.refusal.done","sequence_number":0,"refusal":"refused"}"#,
            "\n\n",
            r#"data: {"type":"response.failed","sequence_number":1,"response":{"id":"r","#,
            r#""status":"failed","model":"gpt-5.6-luna","error":{"code":"server_error"},"output":[]}}"#,
            "\n\n",
        ),
    ] {
        crate::dispatch::tests::assert_terminal_stream(source, codex_decoder()).await;
    }
}

#[tokio::test]
async fn codex_failed_tool_aggregate_is_sent_once() {
    crate::dispatch::tests::assert_terminal_stream(
        concat!(
            "event: response.failed\ndata: ",
            r#"{"type":"response.failed","sequence_number":0,"response":{"id":"r","#,
            r#""status":"failed","model":"gpt-5.6-luna","error":{"code":"server_error"},"#,
            r#""output":[{"type":"function_call","id":"f"}]}}"#,
            "\n\n",
        ),
        codex_decoder(),
    )
    .await;
}

#[test]
fn failed_aggregates_are_checked_before_server_error_replay() {
    for route in ["openai_platform", "codex"] {
        let f = Fixture::new(route);
        let codec = f.codec(f.request(Plan::Text, Plan::Text.history().unwrap()));
        let mut response = json!({"id":"r","status":"failed","model":f.descriptor.requested_model().as_str(),"error":{"code":"server_error"}});
        let decode = |response: &Value| {
            let event = json!({"type":"response.failed","sequence_number":0,"response":response});
            f.decode(
                &codec,
                &format!("event: response.failed\ndata: {event}\n\n"),
                &mut vec![],
            )
            .unwrap_err()
        };
        if route == "openai_platform" {
            assert_eq!(
                decode(&response).into_model_error().kind(),
                ModelErrorKind::InvalidEvent
            );
        }
        response["output"] = json!([]);
        assert_eq!(
            decode(&response).in_band_class(),
            Some(crate::codec::InBand::ServerError)
        );
        response["output"] = json!([{"type":"function_call","id":"f"}]);
        let error = decode(&response);
        assert_eq!(error.in_band_class(), None);
        assert_eq!(
            error.into_model_error().kind(),
            if route == "openai_platform" {
                ModelErrorKind::InvalidEvent
            } else {
                ModelErrorKind::Unavailable
            }
        );
    }
}

impl Fixture {
    fn body(&self, request: ModelRequest) -> Value {
        serde_json::from_slice(&self.lower(&self.codec(request)).unwrap().body).unwrap()
    }

    fn second_turn(&self, plan: Plan) -> (ModelResponse, Vec<ConversationItem>) {
        let history = plan.history().unwrap();
        let codec = self.codec(self.request(plan, history.clone()));
        let source = plan.replies()[0].responses(self.descriptor.requested_model().as_str());
        let response = self.decode(&codec, &source, &mut vec![]).unwrap();
        let history = Plan::next_history(history, response.output(), 0).unwrap();
        (response, history)
    }

    fn switch_account(&mut self) {
        let now = Timestamp::new(1_800_000_010, 0).unwrap();
        let account = digest(DigestDomain::ModelBinding, 2);
        let authority =
            RuntimeModelAuthority::new(&self.descriptor, account, account, 1, now, None).unwrap();
        self.context = ModelPreparationContext::new(authority, now);
    }
}

#[test]
fn reasoning_requires_exact_account_protocol_and_model() {
    let mut fixture = Fixture::new("openai_platform");
    let (answer, history) = fixture.second_turn(Plan::ReasoningReplay);
    assert!(answer.provider_state().is_none());
    let replayed = |target: &Fixture, items| {
        target
            .body(target.request(Plan::Text, items))
            .to_string()
            .contains("parity-ciphertext")
    };
    assert!(replayed(&fixture, history.clone()));
    assert!(!replayed(&Fixture::new("codex"), history.clone()));
    for scope in [
        ReplayScope::Protocol,
        ReplayScope::ExactAccountModel {
            model: ModelId::new("gpt-other").unwrap(),
            account: fixture.context.authority().account_binding(),
        },
    ] {
        let mut items = history.clone();
        let envelope = ReplayEnvelope::new(
            fixture.descriptor.protocol().clone(),
            fixture.descriptor.model_family().cloned(),
            scope,
            ReplayKindId::new("responses.output_item").unwrap(),
            1,
            DataClassification::Sensitive,
            serde_json::value::to_raw_value(
                &json!({"type":"reasoning","encrypted_content":"parity-ciphertext"}),
            )
            .unwrap(),
        )
        .unwrap();
        let block =
            ReasoningBlock::new(ReasoningVisibility::OpaqueReplay, None, Some(envelope)).unwrap();
        items[1] = ConversationItem::new(
            items[1].id(),
            Actor::Assistant,
            vec![ContentBlock::Reasoning(block)],
            Provenance::ModelOutput,
        )
        .unwrap();
        assert!(!replayed(&fixture, items));
    }
    fixture.switch_account();
    assert!(!replayed(&fixture, history));
}

#[test]
fn reasoning_survives_append_but_not_prefix_rewrite() {
    let fixture = Fixture::new("openai_platform");
    let (_, mut history) = fixture.second_turn(Plan::ReasoningReplay);
    let original = ConversationView::from_items(history[..3].to_vec()).unwrap();
    let replayed = |items| {
        let view = ConversationView::from_items(items).unwrap();
        let filtered = view
            .history()
            .without_invalidated_reasoning(original.history())
            .unwrap();
        let items = filtered
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .cloned()
            .collect();
        let body = fixture.body(fixture.request(Plan::Text, items));
        assert!(body.to_string().contains("thought through"));
        body.to_string().contains("parity-ciphertext")
    };
    assert!(replayed(history.clone()));
    history[0] = Plan::ImageInput.history().unwrap().remove(0);
    assert!(!replayed(history));
}

#[test]
fn stored_cursor_elides_only_an_exact_prefix_and_keeps_tool_correlation() {
    let mut fixture = Fixture::new("openai_platform");
    fixture.flags = compat::STORE_RESPONSES;
    let (answer, mut history) = fixture.second_turn(Plan::Tools);
    let state = answer.provider_state().unwrap().clone();
    fixture.context = fixture.context.clone().with_provider_state(state.clone());
    let next = fixture.request(Plan::Tools, history.clone());
    let body = fixture.body(next.clone());
    assert_eq!(body["store"], true);
    assert_eq!(body["previous_response_id"], "resp_parity");
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["input"][0]["type"], "function_call_output");
    assert_eq!(body["input"][0]["call_id"], "call_parity_1");
    history[0] = Plan::ImageInput.history().unwrap().remove(0);
    let full = |body: Value| {
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
    };
    full(fixture.body(fixture.request(Plan::Tools, history)));
    fixture.flags = compat::OPENAI;
    full(fixture.body(next.clone()));
    fixture.flags = compat::STORE_RESPONSES;
    let previous_version = ProviderState::new(
        ProviderStateKind::new("responses").unwrap(),
        1,
        b"{}".to_vec(),
    )
    .unwrap();
    fixture.context = fixture.context.with_provider_state(previous_version);
    full(fixture.body(next.clone()));
    fixture.switch_account();
    fixture.context = fixture.context.with_provider_state(state);
    full(fixture.body(next));
}

#[test]
fn exec_and_wait_keep_grammar_and_custom_input_through_results() {
    let f = Fixture::new("openai_platform");
    let request = |history| {
        let tools = vec![
            plans::utf8_tool("exec").unwrap(),
            plans::utf8_tool("wait").unwrap(),
        ];
        f.project(&f.with_tools(Plan::Text, history, tools), &["exec", "wait"])
    };
    let history = Plan::Text.history().unwrap();
    let codec = f.codec(request(history.clone()));
    let body = f.body(request(history.clone()));
    let mut events = vec![
        json!({"type":"response.created","response":{"id":"resp_one","model":"gpt-5.6-luna"}}),
    ];
    let inputs = [("exec", "text(\"a\");\n"), ("wait", "job_1")];
    for (i, (name, text)) in inputs.iter().enumerate() {
        let tool = &body["tools"][i];
        assert_eq!(tool["type"], "custom");
        assert_eq!(tool["name"], *name);
        assert_eq!(
            tool["format"],
            json!({"type":"grammar","syntax":"lark","definition":GRAMMAR})
        );
        let mut item = json!({"id":name,"type":"custom_tool_call","name":name,"call_id":format!("call_{name}"),"input":""});
        events.push(json!({"type":"response.output_item.added","output_index":i,"item":item}));
        for fragment in [&text[..2], &text[2..]] {
            events.push(json!({"type":"response.custom_tool_call_input.delta","output_index":i,"delta":fragment}));
        }
        events.push(
            json!({"type":"response.custom_tool_call_input.done","output_index":i,"input":text}),
        );
        item["input"] = json!(text);
        events.push(json!({"type":"response.output_item.done","output_index":i,"item":item}));
    }
    let output: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| &event["item"])
        .collect();
    events.push(json!({"type":"response.completed","response":{"id":"resp_one","status":"completed","output":output}}));
    let wire = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<Vec<_>>()
        .concat();
    let mut out = vec![];
    let response = f.decode(&codec, &wire, &mut out).unwrap();
    assert_eq!(response.finish().reason(), FinishReason::ToolCalls);
    assert_eq!(out.len(), 3);
    // The suppressed custom input still reports tool progress, and an
    // unknown event counts as a keepalive.
    events.insert(1, json!({"type":"keepalive"}));
    let mut decoder = codec.decoder(&DecodeCx {
        compat: &Compat::Responses(f.flags),
        protocol: f.descriptor.protocol().as_str(),
        model: f.descriptor.requested_model().as_str(),
        account: Some(f.context.authority().account_binding()),
        output_limit: NonZeroU32::new(64),
    });
    for event in &events[..events.len() - 1] {
        let wire = format!("data: {event}\n\n");
        for frame in Framer::new(SseLimits::default())
            .push(wire.as_bytes())
            .unwrap()
        {
            decoder.push(frame, &mut vec![]).unwrap();
        }
        let expected = match event["type"].as_str().unwrap() {
            "keepalive" => Progress::Keepalive,
            "response.custom_tool_call_input.delta" | "response.output_item.added" => {
                Progress::ToolInput
            }
            _ => continue,
        };
        assert_eq!(decoder.progress(), Some(expected), "{event}");
    }
    let next = f.body(request(
        Plan::next_history(history, response.output(), 0).unwrap(),
    ));
    for (i, (name, text)) in inputs.iter().enumerate() {
        let ContentBlock::ToolCall(call) = &response.output()[i].blocks()[0] else {
            unreachable!()
        };
        assert_eq!(call.arguments(), Some(&json!(text)));
        assert_eq!(next["input"][i + 1]["type"], "custom_tool_call");
        assert_eq!(next["input"][i + 1]["input"], *text);
        assert_eq!(next["input"][i + 3]["type"], "custom_tool_call_output");
        assert_eq!(next["input"][i + 3]["call_id"], format!("call_{name}"));
    }
}

#[test]
fn hosted_search_survives_replay() {
    let f = Fixture::new("openai_platform");
    let history = Plan::Text.history().unwrap();
    let codec = f.codec(f.request(Plan::Text, history.clone()));
    let search = json!({"type":"web_search_call","status":"completed","id":"ws_one","action":{"type":"search","query":"fixture"}});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":search});
    let event = json!({"type":"response.completed","response":{"status":"completed","id":"resp_search","output":[search]}});
    let response = f
        .decode(
            &codec,
            &format!("data: {done}\n\ndata: {event}\n\n"),
            &mut vec![],
        )
        .unwrap();
    let next = f.body(f.request(
        Plan::Text,
        Plan::next_history(history, response.output(), 0).unwrap(),
    ));
    assert_eq!(next["input"][1], search);
}

#[test]
fn openai_schema_and_codex_lite_tool_prefix() {
    let f = Fixture::with_features("openai_platform", &[Capability::StructuredOutput]);
    let body = f.body(f.request(Plan::StructuredOutput, Plan::Text.history().unwrap()));
    assert_eq!(
        body["text"]["format"],
        json!({"type":"json_schema","name":"plak_response","strict":true,"schema":schema()})
    );
    let mut codex = Fixture::new("codex");
    codex.flags.instructions = Instructions::CodexLite;
    let req = codex.request(Plan::Tools, Plan::Tools.history().unwrap());
    let body = codex.body(req.clone());
    assert_eq!(body, codex.body(req));
    assert_eq!(body["input"][0]["type"], "additional_tools");
    assert_eq!(body["input"][0]["tools"][0]["tools"][0]["name"], "lookup");
    assert_eq!(body["reasoning"]["context"], "all_turns");
    assert!(body.get("max_output_tokens").is_none());
}

#[cfg(feature = "openai-native-auth")]
#[test]
fn codex_registered_headers_bind_the_session_and_compaction_metadata_in_order() {
    use crate::registry::{HeaderList, RequestCx, route};
    let fixture = Fixture::new("codex");
    let spec = route(fixture.descriptor.route().as_str()).unwrap();
    let plan = fixture
        .codec(fixture.request(Plan::ALL[0], Plan::ALL[0].history().unwrap()))
        .plan
        .unwrap();
    let hook = |body| {
        let mut headers = HeaderList::new();
        (spec.hooks.headers)(
            &RequestCx {
                spec,
                model: fixture.descriptor.requested_model().as_str(),
                body,
                wire_identity: &BTreeMap::new(),
                context: &fixture.context,
                plan: &plan,
                lineage: SessionLineage::Root,
            },
            &mut headers,
        )?;
        Ok::<_, LowerError>(headers)
    };
    let headers = hook(br#"{"prompt_cache_key":"session","client_metadata":{"x-codex-window-id":"window","x-codex-turn-metadata":"turn"},"input":[{"type":"compaction_trigger"}]}"#).unwrap();
    assert_eq!(headers.credentials_position(), Some(2));
    assert_eq!(
        headers
            .iter()
            .map(|(key, value)| (key.as_str(), value.to_str().unwrap()))
            .collect::<Vec<_>>(),
        [
            ("accept", "text/event-stream"),
            ("content-type", "application/json"),
            ("originator", "plak"),
            (
                "user-agent",
                crate::transport::identity::client_identity().user_agent()
            ),
            ("x-codex-window-id", "window"),
            ("x-codex-turn-metadata", "turn"),
            ("x-codex-beta-features", "remote_compaction_v2"),
            ("session-id", "session"),
        ]
    );
    assert!(hook(b"{}").is_err());
    assert!(
        hook(br#"{"prompt_cache_key":"session","client_metadata":{"x-codex-window-id":"window"}}"#)
            .is_err()
    );
}

#[test]
fn grok_version_and_provider_error_facts() {
    let f = Fixture::new("grok");
    let codec = ResponsesCodec;
    let version = br#"{"error":"Your Grok CLI version (0.2.93) is outdated. Please update to version 1.0.13 or later via `grok update` or the installation documentation."}"#;
    assert_eq!(
        codec.provider_error(426, version).code.as_deref(),
        Some("ClientVersion")
    );
    assert!(codec.provider_error(403, version).code.is_none());
    assert!(
        codec
            .provider_error(426, br#"{"error":"outdated"}"#)
            .code
            .is_none()
    );
    let facts = codec.provider_error(
        400,
        br#"{"error":{"code":"context_length_exceeded","type":"invalid_request_error"}}"#,
    );
    assert!(facts.context_overflow);
    let (_, history) = f.second_turn(Plan::ReasoningReplay);
    let body = f.body(f.request(Plan::Text, history));
    assert_eq!(body["reasoning"]["summary"], "concise");
    assert_eq!(body["input"][1]["encrypted_content"], "parity-ciphertext");
    assert!(body["input"][1].get("status").is_none());
}

#[test]
fn tolerant_framing_still_requires_a_complete_terminal_and_consistent_usage() {
    let f = Fixture::new("openai_platform");
    let codec = f.codec(f.request(Plan::Text, Plan::Text.history().unwrap()));
    let wire = Plan::Text.replies()[0]
        .responses("gpt-5.6-luna")
        .replace("\"sequence_number\":1", "\"sequence_number\":92");
    let decode = |source: &str| f.decode(&codec, source, &mut vec![]);
    assert!(decode(&format!("\u{feff}{wire}data: [DONE]\n\n")).is_ok());
    assert!(decode(&wire).is_ok());
    assert!(decode(&format!("{wire}data: [DONE]\n")).is_err());
    assert!(decode("data: [DONE]\n\n").is_err());
    assert!(decode(&wire.replace("\"total_tokens\":17", "\"total_tokens\":18")).is_err());
    let mut framer = Framer::new(SseLimits::default());
    for b in b"\xef\xbb\xbfdata: [DONE]\n" {
        assert_eq!(framer.push(&[*b]).unwrap().len(), 0);
    }
    assert_eq!(framer.push(b"\n").unwrap()[0].data(), "[DONE]");
    framer.finish().unwrap();
}

#[test]
fn terminal_correlates_completed_items_but_platform_can_reencrypt_reasoning() {
    for route in ["openai_platform", "xai_api", "codex"] {
        let f = Fixture::new(route);
        let codec = f.codec(f.request(Plan::Text, Plan::Text.history().unwrap()));
        let model = if route == "codex" {
            "reported-variant"
        } else {
            f.descriptor.requested_model().as_str()
        };
        let source = Plan::ReasoningReplay.replies()[0].responses(model);
        let wire = source.replacen("parity-ciphertext", "first-token", 1);
        let result = f.decode(&codec, &wire, &mut vec![]);
        if route == "xai_api" {
            assert!(result.is_err());
        } else {
            let response = result.unwrap();
            assert_eq!(response.actual_model().unwrap().as_str(), model);
            let token = if route == "codex" {
                "first-token"
            } else {
                "parity-ciphertext"
            };
            let ContentBlock::Reasoning(block) = &response.output()[0].blocks()[0] else {
                unreachable!()
            };
            assert!(block.replay().unwrap().payload().get().contains(token));
        }
        let (start, end) = source.rsplit_once("\"summary\":[]").unwrap();
        let changed =
            format!("{start}\"summary\":[{{\"type\":\"summary_text\",\"text\":\"changed\"}}]{end}");
        assert_eq!(
            f.decode(&codec, &changed, &mut vec![]).is_ok(),
            route == "codex"
        );
    }
}

#[test]
fn unfinished_grok_text_requires_an_exact_snapshot() {
    let f = Fixture::new("grok");
    let codec = f.codec(f.request(Plan::Text, Plan::Text.history().unwrap()));
    let source = read("tests/responses/fixtures/response_incomplete.sse")
        .replace("gpt-5.4", "grok-4.6")
        .replace(
            "\"input_tokens\":3",
            "\"input_tokens\":3,\"total_tokens\":4",
        );
    let (start, _) = source
        .split_once("event: response.output_text.done")
        .unwrap();
    let (_, end) = source.split_once("event: response.incomplete").unwrap();
    let wire = format!("{start}event: response.incomplete{end}\n");
    let response = f.decode(&codec, &wire, &mut vec![]).unwrap();
    assert_eq!(response.finish().reason(), FinishReason::Length);
    assert!(
        f.decode(
            &codec,
            &wire.replacen("partial", "different", 1),
            &mut vec![]
        )
        .is_err()
    );
}

/// Journal decoder state recovers only for the descriptor and account it
/// was lowered for.
#[test]
fn journal_recovery_binds_the_descriptor_and_account() {
    let fixture = Fixture::new("openai_platform");
    let request = fixture.request(Plan::Text, Plan::Text.history().unwrap());
    let plan = fixture.descriptor.validate_request(request).unwrap();
    let state = ResponsesCodec
        .prepare(
            &plan,
            &LowerCx {
                compat: &Compat::Responses(fixture.flags),
                descriptor: &fixture.descriptor,
                context: &fixture.context,
                model: fixture.descriptor.requested_model().as_str(),
                max_output: NonZeroU32::new(256).unwrap(),
                wire_identity: &BTreeMap::new(),
                routing: fixture.routing.as_ref(),
            },
        )
        .unwrap()
        .recovery
        .unwrap();
    let compat = Compat::Responses(fixture.flags);
    let cx = |account| DecodeCx {
        compat: &compat,
        protocol: fixture.descriptor.protocol().as_str(),
        model: fixture.descriptor.requested_model().as_str(),
        account,
        output_limit: NonZeroU32::new(64),
    };
    let recover = |cx: &DecodeCx<'_>, descriptor| {
        ResponsesCodec
            .recover(&state, cx, descriptor, None)
            .is_some()
    };
    let account = fixture.context.authority().account_binding();
    assert!(recover(&cx(Some(account)), &fixture.descriptor));
    let other = digest(DigestDomain::ModelBinding, 2);
    assert!(!recover(&cx(Some(other)), &fixture.descriptor));
    assert!(!recover(&cx(None), &fixture.descriptor));
    let moved = Fixture::with_features("openai_platform", &[Capability::StructuredOutput]);
    assert_eq!(moved.descriptor.route(), fixture.descriptor.route());
    assert!(!recover(&cx(Some(account)), &moved.descriptor));
}

/// Byte boundary for transports that have not already framed SSE. A BOM
/// can straddle reads; EOF never dispatches a partial last event.
struct Framer {
    sse: SseDecoder,
    prefix: Vec<u8>,
    started: bool,
}

impl Framer {
    fn new(limits: SseLimits) -> Self {
        Self {
            sse: SseDecoder::new(limits),
            prefix: Vec::new(),
            started: false,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) -> Result<Vec<SseMessage>, DecodeError> {
        const BOM: &[u8] = b"\xef\xbb\xbf";
        if !self.started {
            while let Some((&byte, rest)) = bytes.split_first() {
                bytes = rest;
                self.prefix.push(byte);
                if !BOM.starts_with(&self.prefix) || self.prefix == BOM {
                    self.started = true;
                    if self.prefix != BOM {
                        self.sse.push(&self.prefix).map_err(|_| {
                            DecodeError::invalid_event("invalid Responses stream item")
                        })?;
                    }
                    self.prefix.clear();
                    break;
                }
            }
        }
        self.sse
            .push(bytes)
            .map_err(|_| DecodeError::invalid_event("invalid Responses stream item"))
    }

    fn finish(self) -> Result<(), DecodeError> {
        if self.prefix.is_empty() && self.sse.is_idle() {
            Ok(())
        } else {
            Err(DecodeError::incomplete())
        }
    }
}

#[test]
fn tool_calls_assemble_interleaved_fragments_per_index() {
    let mut calls = stream::ToolCallAssembler::default();
    calls.start(3, "b".into(), "second".into()).unwrap();
    calls.start(1, "a".into(), "first".into()).unwrap();
    calls.append(1, "{\"x\":").unwrap();
    calls.append(3, "{}").unwrap();
    calls.append(1, "1}").unwrap();
    assert!(calls.start(1, "again".into(), "first".into()).is_err());
    assert!(calls.append(2, "{}").is_err());

    let first = calls.finish(1).unwrap();
    assert_eq!(
        (first.id.as_str(), first.input.as_str()),
        ("a", "{\"x\":1}")
    );
    assert!(!calls.is_open(1));
    assert!(calls.finish(1).is_err());
    let second = calls.finish(3).unwrap();
    assert_eq!(
        (second.name.as_str(), second.input.as_str()),
        ("second", "{}")
    );
}
