//! Construct requests against the configured route in the loopback harness.
use super::TestResult;
use super::plans::Plan;
use plakous_model::{
    AttemptId, CachePolicy, CapabilityRequirement, CompiledToolProjectionV2,
    ConfiguredLanguageModel, ConversationItem, ConversationView, Digest, DigestDomain,
    GenerationLimits, ModelRequest, OutputFormat, OutputPolicy, PortableToolSchemaV2,
    ProjectedCustomToolFormatV2, ProjectedToolDefinitionV2, ProviderBehaviorConfiguration,
    ReasoningEffortDisposition, ReasoningPolicy, RequestMetadata, RunId, Timestamp, ToolChoice,
    ToolName, ToolProjectionTargetV2, TurnId, Utf8TextContractV1,
};
use std::num::NonZeroU32;
use std::str::FromStr as _;

impl Plan {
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
