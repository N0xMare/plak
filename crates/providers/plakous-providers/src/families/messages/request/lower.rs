use std::collections::BTreeSet;

use crate::exchange::attempt::ReplaySafety;
use plakous_model::{
    ActiveFamilyArtifact, CachePolicy, CapabilityRequirement, Digest, DigestDomain,
    InstructionSource, OutputFormat, ReasoningPolicy, ToolChoice, ToolInputContract, ToolName,
    ToolOwnerProjectionError, ValidatedRequestPlan,
};
use serde_json::Value;

use super::{
    CLAUDE_OAUTH_CONTEXT_MANAGEMENT, DiagnosticsParam, LoweredMessagesRequest,
    MESSAGES_REPLAY_SCHEMA_REVISION, MessageRole, MessagesRequestBody, MessagesRequestError,
    MessagesRequestPolicy, MetadataParam, RouterParam, SerializedBodyTransform, SystemBlock,
    ThinkingParam, ToolDefinitionParam, ToolOwnership, invalid, mark_last_message_cache_breakpoint,
    push_message, text_block, translate_history, translate_reasoning, translate_tool_choice,
    unsupported,
};

/// Lowers one already provider-validated canonical plan into Messages wire bytes.
pub fn lower_request(
    plan: &ValidatedRequestPlan,
    policy: &MessagesRequestPolicy,
    ownership: ToolOwnership,
) -> Result<LoweredMessagesRequest, MessagesRequestError> {
    lower_request_with_active_artifact(plan, policy, ownership, None)
}

/// Refuses unsupported continuations before lowering a stateless request.
pub fn lower_request_with_active_artifact(
    plan: &ValidatedRequestPlan,
    policy: &MessagesRequestPolicy,
    mut ownership: ToolOwnership,
    active_artifact: Option<&ActiveFamilyArtifact>,
) -> Result<LoweredMessagesRequest, MessagesRequestError> {
    let request = plan.request();
    if plan.binding_digest() != policy.descriptor_binding
        || request.selected_provider_configuration_id() != policy.selected_provider_configuration
        || request.effective_provider_configuration_id() != policy.effective_provider_configuration
    {
        return Err(invalid(
            "Messages request authority does not match the exact admitted target",
        ));
    }
    if !request.native().entries().is_empty() {
        return Err(unsupported(
            "native options are not enabled by this Messages profile",
        ));
    }
    if !matches!(request.output().format(), OutputFormat::Text) {
        return Err(unsupported(
            "structured output is outside the admitted Messages profile",
        ));
    }
    let prompt_cache = match request.cache() {
        CachePolicy::Disabled | CachePolicy::Enabled { .. } if policy.prompt_cache => true,
        CachePolicy::Disabled => false,
        CachePolicy::Enabled { requirement } => {
            return Err(match requirement {
                CapabilityRequirement::Required => {
                    unsupported("Messages prompt-cache writes are not admitted by this profile")
                }
                _ => unsupported(
                    "preferred Messages prompt cache cannot be silently downgraded during lowering",
                ),
            });
        }
        _ => {
            return Err(unsupported(
                "unknown Messages cache policy cannot be translated",
            ));
        }
    };
    let mut system = Vec::new();
    for identity in &policy.system_prefixes {
        system.push(SystemBlock {
            kind: "text",
            text: identity.clone(),
            cache_control: None,
        });
    }
    for item in request.instructions() {
        system.push(SystemBlock {
            kind: "text",
            text: item.text().to_owned(),
            cache_control: None,
        });
    }
    if prompt_cache {
        let skip_identity_only =
            !policy.system_prefixes.is_empty() && system.len() == policy.system_prefixes.len();
        let cache_index = if skip_identity_only || system.is_empty() {
            None
        } else {
            Some(system.len() - 1)
        };
        if let Some(index) = cache_index {
            system[index].cache_control = Some(policy.cache_control_param());
        }
    }
    if active_artifact.is_some()
        || !request.hosted_tools().is_empty()
        || request
            .tools()
            .iter()
            .any(|tool| tool.execution() != plakous_model::ToolExecutionDisposition::Local)
        || ownership.owners.values().any(|owner| {
            matches!(
                owner,
                plakous_model::ToolExecutionOwner::ProviderHosted { .. }
            )
        })
    {
        return Err(unsupported("Messages supports only stateless client tools"));
    }
    let mut tools = if let Some(projection) = request.tool_projection() {
        projection
            .definitions()
            .iter()
            .map(|entry| {
                let Some(input_schema) = entry.input_schema() else {
                    return Err(unsupported(
                        "Messages does not admit projected free-form local tools",
                    ));
                };
                Ok(ToolDefinitionParam {
                    name: entry.exposed_name().as_str().to_owned(),
                    description: entry.description().to_owned(),
                    input_schema: input_schema.wire_document(),
                    cache_control: None,
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        request
            .tools()
            .iter()
            .map(|tool| {
                let definition = tool.definition();
                let ToolInputContract::Structured(schema) = definition.input() else {
                    return Err(unsupported("Messages does not admit free-form local tools"));
                };
                Ok(ToolDefinitionParam {
                    name: definition.name().as_str().to_owned(),
                    description: definition.description().to_owned(),
                    input_schema: schema.wire_document(),
                    cache_control: None,
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    if prompt_cache && let Some(tool) = tools.last_mut() {
        tool.cache_control = Some(policy.cache_control_param());
    }
    let advertised: BTreeSet<ToolName> = if let Some(projection) = request.tool_projection() {
        projection
            .definitions()
            .iter()
            .map(|entry| entry.exposed_name().clone())
            .collect()
    } else {
        request
            .tools()
            .iter()
            .map(|tool| tool.definition().name().clone())
            .collect()
    };
    if ownership
        .owners
        .keys()
        .any(|name| !advertised.contains(name))
    {
        return Err(invalid(
            "tool ownership named a tool absent from the validated request",
        ));
    }
    for name in advertised {
        ownership
            .owners
            .entry(name.clone())
            .or_insert_with(|| request.local_tool_owner(&name));
    }
    for tool in request.tools() {
        let owner = ownership.owner(tool.definition().name());
        tool.validate_owner_projection(&owner)
            .map_err(|error| match error {
                ToolOwnerProjectionError::OwnerMismatch => invalid(error.to_string()),
            })?;
    }
    let mut replay_diagnostics = Vec::new();
    // Semantic compact (and any other Disabled-reasoning request) must not
    // replay thinking blocks: Anthropic 400s when `thinking` is disabled.
    let include_native_thinking = !matches!(request.reasoning(), ReasoningPolicy::Disabled);
    let (mut messages, historical_projection_diagnostics) = translate_history(
        request.input(),
        policy,
        include_native_thinking,
        &mut replay_diagnostics,
    )?;
    // Semantic compact's sealed prefix ends on a complete assistant group.
    // Anthropic Messages requires the last role to be user (prefill is not used).
    if messages
        .last()
        .is_some_and(|message| message.role == MessageRole::Assistant)
    {
        let trailing = request
            .instructions()
            .iter()
            .rev()
            .find(|item| item.source() == InstructionSource::Harness)
            .map(plakous_model::InstructionBlock::text)
            .filter(|text| !text.is_empty())
            .map_or_else(
                || plakous_model::SEMANTIC_COMPACTION_INSTRUCTION.to_owned(),
                str::to_owned,
            );
        push_message(&mut messages, MessageRole::User, vec![text_block(trailing)]);
    }
    if prompt_cache {
        mark_last_message_cache_breakpoint(&mut messages, policy.cache_control_param());
    }
    let configured_max_tokens = request
        .limits()
        .max_output_tokens()
        .map_or(policy.maximum_output_tokens, std::num::NonZeroU32::get);
    if configured_max_tokens > policy.maximum_output_tokens {
        return Err(invalid(
            "requested max output tokens exceed the exact model limit",
        ));
    }
    let max_tokens = policy
        .request_output_cap
        .map_or(configured_max_tokens, |cap| configured_max_tokens.min(cap));
    if max_tokens == 0 {
        return Err(invalid("Messages max_tokens must be non-zero"));
    }
    let (thinking, output_config) = translate_reasoning(
        request.reasoning(),
        policy.minimum_thinking_budget,
        max_tokens,
        policy.omit_disabled_thinking,
        policy.thinking_display,
    )?;
    if matches!(&thinking, Some(ThinkingParam::Enabled { .. }))
        && matches!(
            request.tool_choice(),
            ToolChoice::Required | ToolChoice::Specific(_)
        )
    {
        return Err(invalid(
            "manual Messages thinking is incompatible with forced or specific tool choice",
        ));
    }
    if matches!(&thinking, Some(ThinkingParam::Enabled { .. })) {
        validate_manual_thinking_loop(&messages)?;
    }
    let has_tools = !tools.is_empty();
    let body = MessagesRequestBody {
        model: policy.requested_model.as_str(),
        max_tokens,
        cache_control: (prompt_cache && policy.top_level_prompt_cache)
            .then(|| policy.cache_control_param()),
        system,
        messages,
        tools,
        tool_choice: translate_tool_choice(request.tool_choice(), has_tools)?,
        thinking,
        context_management: policy
            .claude_oauth_context_management
            .then_some(CLAUDE_OAUTH_CONTEXT_MANAGEMENT),
        output_config,
        provider: policy.router.as_ref().map(RouterParam::gateway_managed),
        metadata: policy
            .metadata_user_id
            .as_deref()
            .map(|user_id| MetadataParam { user_id }),
        stop_sequences: request.limits().stop_sequences(),
        plugins: policy.plugins,
        session_id: policy.session_id.as_deref(),
        diagnostics: policy.claude_oauth_diagnostics.then_some(DiagnosticsParam {
            previous_message_id: policy
                .claude_oauth_previous_message_id
                .as_ref()
                .map(|id| id.0.as_str()),
        }),
        stream: true,
    };
    let mut body = serde_json::to_vec(&body)
        .map_err(|e| invalid(format!("failed to serialize Messages request: {e}")))?;
    if let Some(SerializedBodyTransform(transform)) = policy.serialized_body_transform {
        transform(&mut body).map_err(invalid)?;
    }
    let owner_bytes = serde_json::to_vec(&ownership)
        .map_err(|e| invalid(format!("failed to bind tool ownership: {e}")))?;
    let router_identity = messages_router_identity(policy)?;
    let operation_digest = Digest::sha256(
        DigestDomain::RequestPlan,
        3,
        &[
            &plan.digest().identity_bytes(),
            &plan.binding_digest().identity_bytes(),
            policy.api_version.as_bytes(),
            policy.beta_header.as_bytes(),
            &policy.account_binding.identity_bytes(),
            &policy
                .selected_provider_configuration
                .digest()
                .identity_bytes(),
            &policy
                .effective_provider_configuration
                .digest()
                .identity_bytes(),
            &MESSAGES_REPLAY_SCHEMA_REVISION.to_be_bytes(),
            &router_identity,
            &owner_bytes,
            &body,
        ],
    )
    .map_err(|e| invalid(format!("failed to digest Messages request: {e}")))?;
    replay_diagnostics.sort_unstable();
    replay_diagnostics.dedup();
    let replay_safety = classify_replay_safety(&body);
    Ok(LoweredMessagesRequest {
        replay_safety,
        body,
        max_tokens,
        operation_digest,
        tool_ownership: ownership,
        replay_diagnostics,
        historical_projection_diagnostics,
    })
}

fn validate_manual_thinking_loop(
    messages: &[super::MessageParam],
) -> Result<(), MessagesRequestError> {
    let has_tool_result = |message: &super::MessageParam| {
        message.role == MessageRole::User
            && message
                .content
                .iter()
                .any(|block| matches!(block, super::MessageBlock::ToolResult { .. }))
    };
    // Steering text merged into the tool-result user message does not close
    // the loop: that message still carries tool results. Only a later user
    // message with no tool result does.
    if !messages.last().is_some_and(has_tool_result) {
        return Ok(());
    }
    let start = messages
        .iter()
        .rposition(|message| message.role == MessageRole::User && !has_tool_result(message))
        .map_or(0, |index| index + 1);
    let first_assistant = messages[start..]
        .iter()
        .find(|message| message.role == MessageRole::Assistant);
    if first_assistant
        .and_then(|message| message.content.first())
        .is_some_and(|block| {
            matches!(
                block,
                super::MessageBlock::Thinking { .. } | super::MessageBlock::RedactedThinking { .. }
            )
        })
    {
        return Ok(());
    }
    Err(MessagesRequestError {
        kind: super::MessagesRequestErrorKind::ProtectedHistory,
        message: "manual Messages tool-loop continuation requires its original thinking prefix; start a new user turn".into(),
    })
}

/// Top-level Messages fields whose replay can only cost duplicate inference.
/// `context_management` edits transform what the request itself sent.
const COST_ONLY_FIELDS: &[&str] = &[
    "cache_control",
    "context_management",
    "diagnostics",
    "max_tokens",
    "messages",
    "metadata",
    "model",
    "output_config",
    "plugins",
    "provider",
    "session_id",
    "stop_sequences",
    "stream",
    "system",
    "temperature",
    "thinking",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
];

/// Classifies the exact serialized body by allowlist: only client tools
/// (no `type`, or `custom`) without caller overrides, disabled gateway
/// plugins, and the fields above are cost-only. A server tool, a container,
/// an enabled plugin, or any field nobody classified is a server effect.
fn classify_replay_safety(body: &[u8]) -> ReplaySafety {
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return ReplaySafety::ServerEffect;
    };
    let pure = fields.iter().all(|(name, value)| match name.as_str() {
        "tools" => value.as_array().is_some_and(|tools| {
            tools.iter().all(|tool| {
                tool.as_object().is_some_and(|tool| {
                    !tool.contains_key("allowed_callers")
                        && tool
                            .get("type")
                            .is_none_or(|kind| kind.as_str() == Some("custom"))
                })
            })
        }),
        "plugins" => value.as_array().is_some_and(|plugins| {
            plugins
                .iter()
                .all(|plugin| plugin.get("enabled") == Some(&Value::Bool(false)))
        }),
        name => COST_ONLY_FIELDS.contains(&name),
    });
    if pure {
        ReplaySafety::CostOnly
    } else {
        ReplaySafety::ServerEffect
    }
}

fn messages_router_identity(
    policy: &MessagesRequestPolicy,
) -> Result<Vec<u8>, MessagesRequestError> {
    policy.router.as_ref().map_or_else(
        || Ok(Vec::new()),
        |router| {
            serde_json::to_vec(&RouterParam::gateway_managed(router))
                .map_err(|_| invalid("Messages router identity failed"))
        },
    )
}
