//! Exact selected-to-effective configuration compiler for the Messages family.

use plakous_model::{
    CachePolicy, CompiledProviderConfiguration, ContextAdmissionRequirement,
    EffectiveProviderConfiguration, FamilyPolicyEnvelope, LocalDurabilityDisposition,
    OutputBoundDisposition, OutputFormat, ParallelToolDisposition, ProviderConfigurationError,
    ProviderStorageDisposition, ReasoningEffortDisposition, ReasoningIncludeDisposition,
    ReasoningSummaryDisposition, ReplayDisposition, ResolvedModelDescriptor,
    ResolvedProviderAuthorityBinding, ResponseStateDisposition, RetentionDisposition,
    SelectedProviderConfiguration, ToolChoice, ToolExecutionDisposition,
};
use serde::Serialize;

/// Messages family-policy schema revision.
pub const MESSAGES_FAMILY_POLICY_SCHEMA_REVISION: u32 = 1;
/// Messages selected-to-effective compiler revision.
pub const MESSAGES_FAMILY_POLICY_COMPILER_REVISION: u32 = 1;
/// Exact baseline request behavior revision.
pub const MESSAGES_REQUEST_POLICY_REVISION: u32 = 3;

#[derive(Serialize)]
struct Policy<'a> {
    api_version: &'a str,
    beta_header: &'a str,
    stream: bool,
    thinking: &'a str,
    cache: &'a str,
    storage: &'a str,
    aggregate_continuation: &'a str,
    managed_cache_artifact: &'a str,
    native_compaction: &'a str,
    item_replay_schema_revision: u32,
}

#[derive(Clone, Copy)]
enum Profile {
    Conservative,
    AdaptiveApi,
    Oauth,
}

/// Compiles the conservative, stateless, thinking-disabled Messages behavior.
pub fn compile_messages_configuration(
    selected: &SelectedProviderConfiguration,
    descriptor: ResolvedModelDescriptor,
    authority: ResolvedProviderAuthorityBinding,
    api_version: &str,
    beta_header: &str,
) -> Result<CompiledProviderConfiguration, MessagesProviderConfigurationError> {
    compile_messages_configuration_inner(
        selected,
        descriptor,
        authority,
        api_version,
        beta_header,
        Profile::Conservative,
    )
}

/// Checks stable adaptive API behavior before a provider reads credentials.
pub fn validate_messages_api_behavior(
    behavior: &plakous_model::ProviderBehaviorConfiguration,
) -> Result<(), MessagesProviderConfigurationError> {
    validate_messages_behavior(behavior, "2023-06-01", "", Profile::AdaptiveApi).map(|_| ())
}

/// Compiles the stable API adaptive-thinking policy with caller-owned capacity.
pub fn compile_messages_api_configuration(
    selected: &SelectedProviderConfiguration,
    descriptor: ResolvedModelDescriptor,
    authority: ResolvedProviderAuthorityBinding,
) -> Result<CompiledProviderConfiguration, MessagesProviderConfigurationError> {
    compile_messages_configuration_inner(
        selected,
        descriptor,
        authority,
        "2023-06-01",
        "",
        Profile::AdaptiveApi,
    )
}

fn compile_messages_configuration_inner(
    selected: &SelectedProviderConfiguration,
    descriptor: ResolvedModelDescriptor,
    authority: ResolvedProviderAuthorityBinding,
    api_version: &str,
    beta_header: &str,
    profile: Profile,
) -> Result<CompiledProviderConfiguration, MessagesProviderConfigurationError> {
    let behavior = selected.behavior();
    let (thinking, cache) =
        validate_messages_behavior(behavior, api_version, beta_header, profile)?;
    let family = descriptor
        .model_family()
        .cloned()
        .ok_or(MessagesProviderConfigurationError::PolicyMismatch)?;
    let bytes = serde_json::to_vec(&Policy {
        api_version,
        beta_header,
        stream: true,
        thinking,
        cache,
        storage: "stateless-omitted-route-contract",
        aggregate_continuation: "absent",
        managed_cache_artifact: "absent",
        native_compaction: "absent",
        item_replay_schema_revision: crate::families::messages::MESSAGES_REPLAY_SCHEMA_REVISION,
    })
    .map_err(|_| MessagesProviderConfigurationError::Identity)?;
    let policy = FamilyPolicyEnvelope::new(
        family,
        MESSAGES_FAMILY_POLICY_SCHEMA_REVISION,
        MESSAGES_FAMILY_POLICY_COMPILER_REVISION,
        MESSAGES_REQUEST_POLICY_REVISION,
        bytes,
    )?;
    let implementation = plakous_model::ModelImplementationIdentity::release_owned(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        &descriptor,
        1,
    )?;
    let effective = EffectiveProviderConfiguration::compile(
        selected,
        descriptor,
        implementation,
        authority,
        behavior.clone(),
        policy,
    )?;
    Ok(CompiledProviderConfiguration::new(
        selected.clone(),
        effective,
    )?)
}

fn validate_messages_behavior(
    behavior: &plakous_model::ProviderBehaviorConfiguration,
    api_version: &str,
    beta_header: &str,
    profile: Profile,
) -> Result<(&'static str, &'static str), MessagesProviderConfigurationError> {
    use plakous_model::ReasoningEffort::{High, Low, Max, Medium, XHigh};

    let exact = behavior.hosted_tools.is_empty()
        && matches!(
            behavior.processing_tier,
            plakous_model::ProcessingTierDisposition::Standard
        )
        && matches!(
            behavior.reasoning_summary,
            ReasoningSummaryDisposition::Omit
        )
        && matches!(
            behavior.reasoning_include,
            ReasoningIncludeDisposition::Omit
        )
        && matches!(behavior.replay, ReplayDisposition::StrictEncrypted)
        && matches!(
            behavior.parallel_tools,
            ParallelToolDisposition::Enabled | ParallelToolDisposition::Disabled
        )
        && matches!(behavior.output.format(), OutputFormat::Text)
        && matches!(
            behavior.storage,
            ProviderStorageDisposition::OmittedRouteContract
        )
        && matches!(behavior.response_state, ResponseStateDisposition::Stateless)
        && matches!(
            behavior.local_durability,
            LocalDurabilityDisposition::Ephemeral
                | LocalDurabilityDisposition::BestEffort
                | LocalDurabilityDisposition::DurableRequired
        )
        && matches!(
            behavior.retention,
            RetentionDisposition::RouteContract { .. }
        )
        && !matches!(
            behavior.tool_choice,
            ToolChoice::Required | ToolChoice::Specific(_)
        )
        && behavior
            .tools
            .iter()
            .all(|tool| tool.execution() == ToolExecutionDisposition::Local)
        && api_version == "2023-06-01";
    if !exact {
        return Err(MessagesProviderConfigurationError::PolicyMismatch);
    }
    let bounded = matches!(behavior.output_bound, OutputBoundDisposition::Enforced(_));
    match profile {
        Profile::Conservative
            if beta_header.is_empty()
                && bounded
                && matches!(
                    behavior.context_evidence_requirement,
                    ContextAdmissionRequirement::ReleaseVerifiedRequired
                )
                && matches!(
                    behavior.reasoning_effort,
                    ReasoningEffortDisposition::Disabled
                )
                && matches!(behavior.cache, CachePolicy::Disabled) =>
        {
            Ok(("disabled", "disabled"))
        }
        Profile::AdaptiveApi
            if beta_header.is_empty()
                && bounded
                && matches!(
                    behavior.context_evidence_requirement,
                    ContextAdmissionRequirement::AnyBounded
                )
                && matches!(
                    behavior.reasoning_effort,
                    ReasoningEffortDisposition::Enabled(Low | Medium | High | XHigh | Max)
                ) =>
        {
            Ok(("adaptive", "ephemeral-1h-breakpoints"))
        }
        Profile::Oauth
            if beta_header.contains("oauth-2025-04-20")
                && beta_header.contains("claude-code-20250219") =>
        {
            let thinking = match behavior.reasoning_effort {
                ReasoningEffortDisposition::Disabled => "disabled",
                ReasoningEffortDisposition::Enabled(_) => "adaptive",
            };
            let cache = match behavior.cache {
                CachePolicy::Enabled { .. } => "ephemeral",
                CachePolicy::Disabled => "disabled",
                _ => return Err(MessagesProviderConfigurationError::PolicyMismatch),
            };
            Ok((thinking, cache))
        }
        _ => Err(MessagesProviderConfigurationError::PolicyMismatch),
    }
}

/// Compiles Claude OAuth Messages behavior: identity/cache/adaptive thinking.
pub fn compile_messages_oauth_configuration(
    selected: &SelectedProviderConfiguration,
    descriptor: ResolvedModelDescriptor,
    authority: ResolvedProviderAuthorityBinding,
    api_version: &str,
    beta_header: &str,
) -> Result<CompiledProviderConfiguration, MessagesProviderConfigurationError> {
    compile_messages_configuration_inner(
        selected,
        descriptor,
        authority,
        api_version,
        beta_header,
        Profile::Oauth,
    )
}

/// Messages configuration compilation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessagesProviderConfigurationError {
    /// The explicit selection differs from the conservative policy.
    PolicyMismatch,
    /// Canonical policy identity failed.
    Identity,
    /// Neutral compilation rejected resolved facts.
    Provider(ProviderConfigurationError),
}

impl From<ProviderConfigurationError> for MessagesProviderConfigurationError {
    fn from(value: ProviderConfigurationError) -> Self {
        Self::Provider(value)
    }
}

impl std::fmt::Display for MessagesProviderConfigurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PolicyMismatch => {
                f.write_str("selected behavior does not match the conservative Messages policy")
            }
            Self::Identity => f.write_str("Messages policy identity failed"),
            Self::Provider(error) => std::fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for MessagesProviderConfigurationError {}

#[cfg(test)]
mod tests;
