//! The fixed request plans every route is driven through.
//!
//! A plan names the tools, cache, output and parallel-tool behavior both the
//! configured route and each request carry, the history of its first turn,
//! and the peer's scripted reply to every turn. A plan whose first reply
//! asks for tools or carries reasoning runs a second turn that replays the
//! decoded output with tool results, so the second request shows exactly what
//! the route sends back.

use std::num::NonZeroU32;
use std::str::FromStr as _;

use plakous_model::{
    Actor, AttemptId, CachePolicy, CallId, CapabilityRequirement, ConfiguredLanguageModel,
    ConfiguredTool, ContentBlock, ConversationItem, ConversationView, Digest, DigestDomain,
    EntryId, GenerationLimits, ImageBlock, MediaSource, ModelRequest, OutputFormat, OutputPolicy,
    Provenance, ProviderBehaviorConfiguration, ReasoningEffortDisposition, ReasoningPolicy,
    RequestMetadata, RunId, TextBlock, Timestamp, ToolCallBlock, ToolCallState,
    ToolCallerDisposition, ToolCallerLineage, ToolChoice, ToolConcurrency, ToolCorrelation,
    ToolDefinition, ToolEffect, ToolExecutionDisposition, ToolExecutionOwner, ToolInputContract,
    ToolName, ToolOutputContract, ToolResultBlock, ToolResultKind, ToolResultPart, TurnId,
    Utf8TextContractV1,
};
use plakous_model::{
    CompiledToolProjectionV2, PortableToolSchemaV2, ProjectedCustomToolFormatV2,
    ProjectedToolDefinitionV2, ToolProjectionTargetV2,
};

use super::TestResult;
use super::sse::{Call, Reply};

/// One plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Plan {
    /// One user message, a text reply.
    Text,
    /// One function tool; the reply calls it and the second turn sends its result.
    Tools,
    /// Two calls in one reply, both results in the second turn. Parallel
    /// tool calls stay at the route's own setting, so every route that
    /// accepts tools records both results.
    ParallelToolResults,
    /// A reply carrying reasoning replay material, replayed by the second turn.
    ReasoningReplay,
    /// Prompt caching requested.
    CacheBreakpoints,
    /// An inline PNG in the user message.
    ImageInput,
    /// A recorded Code Mode `exec` call and its result, then a user message.
    CodeModeExec,
    /// A required structured output schema.
    StructuredOutput,
    /// The function tool the checked-in Responses stream fixtures call;
    /// stream parity only. The API routes take no free-form tool, so the
    /// fixtures' custom `write_code` call pins the route's refusal.
    StreamFixture,
}

impl Plan {
    /// Every plan, in golden order.
    pub const ALL: [Self; 8] = [
        Self::Text,
        Self::Tools,
        Self::ParallelToolResults,
        Self::ReasoningReplay,
        Self::CacheBreakpoints,
        Self::ImageInput,
        Self::CodeModeExec,
        Self::StructuredOutput,
    ];

    /// The golden file stem.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Tools => "tools",
            Self::ParallelToolResults => "parallel_tool_results",
            Self::ReasoningReplay => "reasoning_replay",
            Self::CacheBreakpoints => "cache_breakpoints",
            Self::ImageInput => "image_input",
            Self::CodeModeExec => "code_mode_exec",
            Self::StructuredOutput => "structured_output",
            Self::StreamFixture => "stream_fixture",
        }
    }

    /// The configured tools both the route and every request carry.
    pub fn tools(self) -> TestResult<Vec<ConfiguredTool>> {
        Ok(match self {
            Self::Tools | Self::ParallelToolResults | Self::StreamFixture => vec![lookup()?],
            Self::CodeModeExec => vec![exec()?],
            _ => Vec::new(),
        })
    }

    /// Applies this plan's behavior to a route's base behavior.
    pub fn behavior(
        self,
        base: &ProviderBehaviorConfiguration,
    ) -> TestResult<ProviderBehaviorConfiguration> {
        let mut behavior = base.clone();
        behavior.tools = self.tools()?;
        if !behavior.tools.is_empty() {
            behavior.tool_choice = ToolChoice::Auto;
        }
        if self == Self::CacheBreakpoints {
            behavior.cache = CachePolicy::Enabled {
                requirement: CapabilityRequirement::Required,
            };
        }
        if self == Self::StructuredOutput {
            behavior.output = structured_output()?;
        }
        Ok(behavior)
    }

    /// The peer's reply to each turn. The plan runs one turn per reply.
    pub fn replies(self) -> Vec<Reply> {
        let done = Reply::text("done");
        match self {
            Self::Tools => vec![
                Reply {
                    calls: vec![Call::function(
                        "call_parity_1",
                        "lookup",
                        r#"{"q":"first"}"#,
                    )],
                    ..Reply::default()
                },
                done,
            ],
            Self::ParallelToolResults => vec![
                Reply {
                    calls: vec![
                        Call::function("call_parity_1", "lookup", r#"{"q":"first"}"#),
                        Call::function("call_parity_2", "lookup", r#"{"q":"second"}"#),
                    ],
                    ..Reply::default()
                },
                done,
            ],
            Self::ReasoningReplay => vec![
                Reply {
                    reasoning: true,
                    ..Reply::text("thought through")
                },
                done,
            ],
            Self::StructuredOutput => vec![Reply::text(r#"{"answer":"parity"}"#)],
            _ => vec![Reply::text("parity reply")],
        }
    }

    /// The first turn's history.
    pub fn history(self) -> TestResult<Vec<ConversationItem>> {
        let mut items = Vec::new();
        let mut content = vec![ContentBlock::Text(TextBlock::new(
            "Answer the parity fixture.",
            None,
        )?)];
        if self == Self::ImageInput {
            content.push(ContentBlock::Image(ImageBlock::new(
                "image/png",
                MediaSource::bytes(PNG.to_vec())?,
            )?));
        }
        if self == Self::CodeModeExec {
            let call_id = CallId::from_str("00000000-0000-4000-8000-000000000a01")?;
            let correlation = ToolCorrelation::new(
                Some("call_parity_exec".to_owned()),
                None,
                ToolCallerLineage::Direct,
            )?;
            items.push(user(
                0xa00,
                vec![ContentBlock::Text(TextBlock::new(
                    "Run the parity program.",
                    None,
                )?)],
            )?);
            items.push(ConversationItem::new(
                EntryId::from_str("00000000-0000-4000-8000-000000000a02")?,
                Actor::Assistant,
                vec![ContentBlock::ToolCall(ToolCallBlock::new(
                    call_id,
                    ToolName::new("exec")?,
                    ToolExecutionOwner::Local,
                    ToolCallState::Requested,
                    correlation.clone(),
                    serde_json::to_string("text(\"parity\");")?,
                )?)],
                Provenance::ModelOutput,
            )?);
            items.push(ConversationItem::new(
                EntryId::from_str("00000000-0000-4000-8000-000000000a03")?,
                Actor::Tool,
                vec![ContentBlock::ToolResult(ToolResultBlock::new(
                    call_id,
                    ToolExecutionOwner::Local,
                    ToolResultKind::Success,
                    vec![ToolResultPart::Text(TextBlock::new("parity", None)?)],
                    correlation,
                )?)],
                Provenance::ToolExecution,
            )?);
            content = vec![ContentBlock::Text(TextBlock::new(
                "Continue after the program.",
                None,
            )?)];
        }
        items.push(user(0x100, content)?);
        Ok(items)
    }

    /// The second turn's history: the first history, the decoded output, a
    /// result for every requested tool call, then a user message.
    pub fn next_history(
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
        history.push(user(
            0x300 + turn,
            vec![ContentBlock::Text(TextBlock::new("Continue.", None)?)],
        )?);
        Ok(history)
    }

    /// One request of this plan against `configured`.
    pub fn request(
        self,
        configured: &ConfiguredLanguageModel,
        history: Vec<ConversationItem>,
        turn: u128,
        now: Timestamp,
    ) -> TestResult<ModelRequest> {
        let behavior = configured.configuration().selected().behavior();
        let reasoning = match behavior.reasoning_effort {
            ReasoningEffortDisposition::Enabled(effort) => ReasoningPolicy::Enabled {
                effort: Some(effort),
                requirement: CapabilityRequirement::Required,
            },
            ReasoningEffortDisposition::Disabled => ReasoningPolicy::Disabled,
        };
        let tools = self.tools()?;
        let choice = if tools.is_empty() {
            ToolChoice::None
        } else {
            ToolChoice::Auto
        };
        let mut builder = ModelRequest::builder(
            configured.configuration().selected_identity(),
            configured.configuration().effective_identity(),
            ConversationView::from_items(history)?,
            RequestMetadata::for_turn(
                RunId::from_str("00000000-0000-4000-8000-000000000020")?,
                TurnId::from_str(&format!("00000000-0000-4000-8000-{:012x}", 0x30 + turn))?,
                AttemptId::from_str(&format!("00000000-0000-4000-8000-{:012x}", 0x40 + turn))?,
                now,
            ),
        )
        .tools(tools)
        .tool_choice(choice)
        .reasoning(reasoning)
        .limits(GenerationLimits::new(NonZeroU32::new(64), Vec::new())?)
        .context_admission_requirement(behavior.context_evidence_requirement)
        .resolved_harness_plan_identity(Digest::sha256(
            DigestDomain::ResolvedHarnessPlan,
            1,
            &[b"plakous-parity-plan-v1", self.name().as_bytes()],
        )?);
        // Cache and output intent follow the configured behavior, which the
        // plan already set, so a route that caches by default asks for it.
        builder = builder
            .cache(behavior.cache)
            .output(behavior.output.clone());
        let request = builder.build()?;
        if self != Self::CodeModeExec {
            return Ok(request);
        }
        let prefix = request
            .stable_prefix()
            .with_tool_projection(exec_projection(configured)?)?;
        Ok(ModelRequest::from_parts(
            prefix,
            request.input().clone(),
            request.metadata(),
        )?)
    }
}

/// The JavaScript `exec` grammar Code Mode presents (`plakous::codemode`).
const EXEC_GRAMMAR: &str = r"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
";

/// Code Mode's V2 view of `exec` as a custom grammar tool, bound to the
/// configured route the way the tools crate compiles it for a request.
fn exec_projection(configured: &ConfiguredLanguageModel) -> TestResult<CompiledToolProjectionV2> {
    let effective = configured.configuration().effective();
    let descriptor = effective.descriptor();
    let identity = Digest::sha256(DigestDomain::ToolDefinition, 1, &[b"plakous-parity-exec"])?;
    let target = ToolProjectionTargetV2::new(
        descriptor.integration_class(),
        descriptor.protocol().as_str(),
        descriptor.route().as_str(),
        descriptor.profile().as_str(),
        descriptor
            .model_family()
            .map_or_else(|| descriptor.protocol().as_str(), |family| family.as_str()),
        descriptor.requested_model().as_str(),
        descriptor
            .reported_model()
            .unwrap_or_else(|| descriptor.requested_model())
            .as_str(),
        configured.configuration().effective_identity(),
        1,
    )?;
    let exec = ToolName::new("exec")?;
    let definition = ProjectedToolDefinitionV2::new_custom(
        exec.clone(),
        vec![exec.clone()],
        exec,
        "Run a program",
        Utf8TextContractV1::new(65_536)?,
        ProjectedCustomToolFormatV2::lark(EXEC_GRAMMAR)?,
        PortableToolSchemaV2::new(serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": { "result": { "type": "string" } },
            "required": ["result"],
            "additionalProperties": false,
        }))?,
        identity,
    )?;
    Ok(CompiledToolProjectionV2::new(
        target,
        identity,
        identity,
        vec![definition],
    )?)
}

fn entry(ordinal: u128) -> TestResult<EntryId> {
    Ok(EntryId::from_str(&format!(
        "00000000-0000-4000-8000-{ordinal:012x}"
    ))?)
}

fn user(ordinal: u128, content: Vec<ContentBlock>) -> TestResult<ConversationItem> {
    Ok(ConversationItem::new(
        entry(ordinal)?,
        Actor::User,
        content,
        Provenance::UserInput,
    )?)
}

fn structured_output() -> TestResult<OutputPolicy> {
    Ok(OutputPolicy::new(
        OutputFormat::structured(serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"answer": {"type": "string"}},
            "required": ["answer"],
            "additionalProperties": false
        }))?,
        CapabilityRequirement::Required,
    )?)
}

/// The structured `lookup` function tool.
pub fn lookup() -> TestResult<ConfiguredTool> {
    Ok(ConfiguredTool::new(
        ToolDefinition::new(
            ToolName::new("lookup")?,
            "1.0.0",
            "Look up a value",
            ToolInputContract::structured(serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {"q": {"type": "string"}},
                "required": ["q"],
                "additionalProperties": false
            }))?,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )?,
        ToolExecutionDisposition::Local,
        ToolCallerDisposition::DirectOnly,
    ))
}

/// A free-form UTF-8 tool, the shape of Code Mode `exec`.
pub fn utf8_tool(name: &str) -> TestResult<ConfiguredTool> {
    Ok(ConfiguredTool::new(
        ToolDefinition::new(
            ToolName::new(name)?,
            "1.0.0",
            "Run a program",
            ToolInputContract::Utf8(Utf8TextContractV1::new(65_536)?),
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::Mutating,
        )?,
        ToolExecutionDisposition::Local,
        ToolCallerDisposition::DirectOnly,
    ))
}

fn exec() -> TestResult<ConfiguredTool> {
    utf8_tool("exec")
}

/// A 1x1 transparent PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];
