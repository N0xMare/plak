//! Validate the selection against the same compat row that lowers the request.
use crate::registry::{CacheKey, Compat, Instructions, ResponsesCompat, StrictField};
use plakous_model::{
    CachePolicy, CompiledProviderConfiguration, Digest, DigestDomain,
    EffectiveProviderConfiguration, FamilyPolicyEnvelope, ModelImplementationIdentity,
    OutputBoundDisposition, OutputFormat, ParallelToolDisposition, ProcessingTierDisposition,
    ProviderConfigurationError, ProviderStorageDisposition, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningSummaryDisposition, ReplayDisposition,
    ResolvedModelDescriptor, ResolvedProviderAuthorityBinding, ResponseStateDisposition,
    RetentionDisposition, SelectedProviderConfiguration, ToolCallerDisposition, ToolChoice,
    ToolExecutionDisposition,
};
use serde::Serialize;
use thiserror::Error;

/// Failure to compile a selected provider configuration through the Responses policy.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ResponsesProviderConfigurationError {
    /// One selected behavior dimension is not the exact behavior admitted by the policy.
    #[error("selected Responses behavior does not match policy dimension `{0}`")]
    PolicyMismatch(&'static str),
    /// The selected parallel-tool behavior is not the one the route admits
    /// for this tool set; `admitted` is the behavior it does admit.
    #[error("selected Responses behavior does not match policy dimension `parallel_tools`")]
    ParallelToolsMismatch {
        /// Whether the route admits parallel tool calls for the selected tools.
        admitted: bool,
    },
    /// Canonical family-policy serialization or identity construction failed.
    #[error("Responses family policy identity construction failed")]
    Identity,
    /// Neutral selected-to-effective compilation rejected the resolved facts.
    #[error(transparent)]
    ProviderConfiguration(#[from] ProviderConfigurationError),
}

use ResponsesProviderConfigurationError as Failure;

#[cfg(any(feature = "openai", feature = "xai"))]
pub(crate) fn compile_provider_configuration(
    selected: &SelectedProviderConfiguration,
    descriptor: ResolvedModelDescriptor,
    authority: ResolvedProviderAuthorityBinding,
    compat: Compat,
) -> Result<CompiledProviderConfiguration, Failure> {
    let implementation = ModelImplementationIdentity::release_owned(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        &descriptor,
        1,
    )?;
    compile(
        selected,
        descriptor,
        implementation,
        authority,
        compat,
        None,
    )
}

pub(crate) fn compile(
    selected: &SelectedProviderConfiguration,
    descriptor: ResolvedModelDescriptor,
    implementation: ModelImplementationIdentity,
    authority: ResolvedProviderAuthorityBinding,
    compat: Compat,
    router_policy: Option<Digest>,
) -> Result<CompiledProviderConfiguration, Failure> {
    let Compat::Responses(flags) = compat else {
        return Err(Failure::PolicyMismatch("model_family"));
    };
    let parallel = flags.instructions == Instructions::CodexDeveloper;
    validate(selected, &flags, parallel)?;
    let family = descriptor
        .model_family()
        .cloned()
        .ok_or(Failure::PolicyMismatch("model_family"))?;
    let bytes = policy_bytes(
        &flags,
        &selected.behavior().processing_tier,
        parallel,
        router_policy,
    )?;
    let envelope = FamilyPolicyEnvelope::new(family, 1, 1, 12, bytes)?;
    let effective = EffectiveProviderConfiguration::compile(
        selected,
        descriptor,
        implementation,
        authority,
        selected.behavior().clone(),
        envelope,
    )?;
    Ok(CompiledProviderConfiguration::new(
        selected.clone(),
        effective,
    )?)
}

fn validate(
    selected: &SelectedProviderConfiguration,
    flags: &ResponsesCompat,
    parallel: bool,
) -> Result<(), Failure> {
    use Failure::PolicyMismatch as mismatch;
    let b = selected.behavior();
    if let ProcessingTierDisposition::ProviderNamed(id) = &b.processing_tier
        && !flags.service_tiers.contains(&id.as_str())
    {
        return Err(mismatch("processing_tier"));
    }
    if let ReasoningEffortDisposition::Enabled(effort) = b.reasoning_effort
        && !flags.reasoning_efforts.contains(&effort)
    {
        return Err(mismatch("reasoning_effort"));
    }
    let reasoning = b.reasoning_effort != ReasoningEffortDisposition::Disabled;
    let summary = match (reasoning, flags.reasoning_summary) {
        (true, Some("auto")) => ReasoningSummaryDisposition::Auto,
        (true, Some("concise")) => ReasoningSummaryDisposition::Concise,
        _ => ReasoningSummaryDisposition::Omit,
    };
    if b.reasoning_summary != summary {
        return Err(mismatch("reasoning_summary"));
    }
    let include =
        if flags.reasoning_include.is_some() && (reasoning || flags.reasoning_include_always) {
            ReasoningIncludeDisposition::EncryptedContent
        } else {
            ReasoningIncludeDisposition::Omit
        };
    if b.reasoning_include != include {
        return Err(mismatch("reasoning_include"));
    }
    let replay = if flags.drop_unreplayable_reasoning {
        ReplayDisposition::DropUnreplayableReasoning
    } else {
        ReplayDisposition::StrictEncrypted
    };
    if b.replay != replay {
        return Err(mismatch("replay"));
    }
    if !matches!(b.cache, CachePolicy::Disabled) {
        return Err(mismatch("cache"));
    }
    if !b.hosted_tools.is_empty() {
        return Err(mismatch("hosted_tools"));
    }
    if b.tools.iter().any(|tool| {
        tool.execution() != ToolExecutionDisposition::Local
            || tool.caller() != ToolCallerDisposition::DirectOnly
    }) {
        return Err(mismatch("tool_ownership"));
    }
    if b.tools.is_empty()
        && matches!(
            b.tool_choice,
            ToolChoice::Required | ToolChoice::Specific(_)
        )
    {
        return Err(mismatch("tool_choice"));
    }
    let admitted = parallel && !b.tools.is_empty();
    if matches!(b.parallel_tools, ParallelToolDisposition::Enabled) != admitted {
        return Err(Failure::ParallelToolsMismatch { admitted });
    }
    if matches!(b.output.format(), OutputFormat::Structured(_)) && !flags.structured_output {
        return Err(mismatch("output"));
    }
    if !matches!(
        (b.output_bound, flags.max_output_tokens),
        (
            OutputBoundDisposition::Enforced(_) | OutputBoundDisposition::DerivedFromRoute(_),
            true
        ) | (OutputBoundDisposition::NoRequestBound, false)
    ) {
        return Err(mismatch("output_bound"));
    }
    let (storage, state) = match (flags.stored_continuation, flags.store_field) {
        (true, true) => (
            ProviderStorageDisposition::ProviderStored,
            ResponseStateDisposition::ProviderStored,
        ),
        (false, true) => (
            ProviderStorageDisposition::DisabledOnWire,
            ResponseStateDisposition::Stateless,
        ),
        (false, false) => (
            ProviderStorageDisposition::OmittedRouteContract,
            ResponseStateDisposition::Stateless,
        ),
        (true, false) => return Err(mismatch("storage")),
    };
    if b.storage != storage {
        return Err(mismatch("storage"));
    }
    if b.response_state != state {
        return Err(mismatch("response_state"));
    }
    let RetentionDisposition::RouteContract { profile, revision } = &b.retention;
    if profile != selected.route().integration_profile()
        || revision != selected.route().integration_revision()
    {
        return Err(mismatch("retention"));
    }
    Ok(())
}

// Field order and spelling feed the persisted effective configuration. The two
// revision-7 fields remain part of that identity even for a fresh preparation.
#[derive(Serialize)]
struct Fields {
    max_output_tokens: &'static str,
    function_strict: &'static str,
    custom_tools: &'static str,
    tool_choice: &'static str,
    storage: &'static str,
    store_field: &'static str,
    prompt_cache: &'static str,
    structured_output: &'static str,
    image_input: bool,
}

#[derive(Serialize)]
struct Options {
    parallel_tool_calls: bool,
    parallel_tool_calls_field: &'static str,
    reasoning_effort: &'static str,
    reasoning_summary: &'static str,
}

#[derive(Serialize)]
struct Execution<'a> {
    service_tier: &'static str,
    #[serde(flatten)]
    fields: &'a Fields,
    tool_result_images: bool,
    #[serde(flatten)]
    options: &'a Options,
    reasoning_include: serde_json::Value,
    replay: &'static str,
    instruction_placement: &'static str,
}

#[derive(Serialize)]
struct PolicyEnvelope {
    schema_revision: u32,
    compiler_revision: u32,
    execution_revision: u32,
    artifact_schema_revision: u32,
    artifact_codec_revision: u32,
    execution_identity: Digest,
    service_tier: &'static str,
    #[serde(flatten)]
    fields: Fields,
    #[serde(flatten)]
    options: Options,
    reasoning_include: &'static str,
    reasoning_include_selector: &'static str,
    replay: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    router_policy: Option<Digest>,
}

fn policy_bytes(
    f: &ResponsesCompat,
    tier: &ProcessingTierDisposition,
    parallel: bool,
    router_policy: Option<Digest>,
) -> Result<Vec<u8>, Failure> {
    let (service_tier, execution_tier) = if f.service_tiers.is_empty() {
        ("standard-only", "standard-only")
    } else if matches!(tier, ProcessingTierDisposition::ProviderNamed(id) if id.as_str() == "ultrafast")
    {
        ("ultrafast", "codex-ultrafast")
    } else {
        ("priority", "codex-priority")
    };
    let fields = Fields {
        max_output_tokens: if f.max_output_tokens { "emit" } else { "omit" },
        function_strict: match f.function_strict {
            StrictField::True => "include-true",
            StrictField::False => "include-false",
            StrictField::Null => "include-null",
            StrictField::Omit => "omit",
        },
        custom_tools: if f.custom_tools {
            "string-schema"
        } else {
            "reject"
        },
        tool_choice: if f.tool_choice_always {
            "always"
        } else {
            "when-tools-present"
        },
        storage: if f.stored_continuation {
            "provider-stored"
        } else {
            "stateless"
        },
        store_field: if f.store_field { "emit" } else { "omit" },
        prompt_cache: match f.prompt_cache {
            CacheKey::Affinity => "affinity-key",
            CacheKey::GatewaySession => "gateway-session",
            CacheKey::None => "unsupported",
        },
        structured_output: if f.structured_output {
            "strict-json-schema"
        } else {
            "unsupported"
        },
        image_input: router_policy.is_none(),
    };
    let options = Options {
        parallel_tool_calls: parallel,
        parallel_tool_calls_field: if f.parallel_tool_calls_field {
            "when-tools-present"
        } else {
            "omit"
        },
        reasoning_effort: if f.reasoning_efforts == super::compat::XAI.reasoning_efforts {
            "none-through-xhigh"
        } else if f.reasoning_efforts == super::compat::OPENROUTER.reasoning_efforts {
            "low-medium-high"
        } else {
            "all-named"
        },
        reasoning_summary: f.reasoning_summary.unwrap_or("omit"),
    };
    let reasoning_include = match (f.reasoning_include, f.reasoning_include_always) {
        (None, _) => "omit",
        (_, true) => "always",
        (_, false) => "when-enabled",
    };
    let replay = if f.drop_unreplayable_reasoning {
        "drop-unreplayable-reasoning"
    } else {
        "strict"
    };
    let execution = Execution {
        service_tier: execution_tier,
        fields: &fields,
        options: &options,
        tool_result_images: f.tool_result_images,
        reasoning_include: match f.reasoning_include {
            None => serde_json::json!("omit"),
            Some(selector) => serde_json::json!({(reasoning_include):selector}),
        },
        replay,
        instruction_placement: match f.instructions {
            Instructions::TopLevel => "top-level-instructions",
            Instructions::CodexDeveloper => "codex-developer-instructions",
            Instructions::CodexLite => "codex-responses-lite",
            Instructions::InputSystemFirst => "input-system-message-first",
        },
    };
    let bytes = serde_json::to_vec(&execution).map_err(|_| Failure::Identity)?;
    let execution_identity = Digest::sha256(
        DigestDomain::ModelBinding,
        1,
        &[b"responses-request-policy-execution-v8", &bytes],
    )
    .map_err(|_| Failure::Identity)?;
    serde_json::to_vec(&PolicyEnvelope {
        schema_revision: 1,
        compiler_revision: 1,
        execution_revision: 12,
        artifact_schema_revision: 7,
        artifact_codec_revision: 7,
        execution_identity,
        service_tier,
        fields,
        options,
        reasoning_include,
        reasoning_include_selector: f.reasoning_include.unwrap_or_default(),
        replay,
        router_policy,
    })
    .map_err(|_| Failure::Identity)
}
