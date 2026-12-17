//! Each wire's persisted identity: its capability notes, semantic evidence
//! and family policy, and the digest of what discovery admitted for it.
//! Every byte here is bound into persisted configurations, so a change
//! refuses exact reopen of existing sessions.

use std::collections::BTreeSet;

use plakous_model::{
    CompiledProviderConfiguration, ContextContract, Digest, DigestDomain,
    EffectiveProviderConfiguration, FamilyPolicyEnvelope, ModelImplementationIdentity,
    ProviderSemanticEvidence, ResolvedModelDescriptor, ResolvedProviderAuthorityBinding,
    RuntimeModelAuthority, SelectedProviderConfiguration,
};
use serde::Serialize;

use super::{
    OPENROUTER_CHAT_COMPLETIONS_PATH, OPENROUTER_CHAT_PROTOCOL_ID, OPENROUTER_MESSAGES_PATH,
    OPENROUTER_MESSAGES_PROTOCOL_ID, OPENROUTER_RESPONSES_PATH, OPENROUTER_RESPONSES_PROTOCOL_ID,
    OpenRouterBuildError, OpenRouterChatModelEvidence, OpenRouterRetentionPolicy,
    OpenRouterRouteIdentity, REVIEWED_AT,
};
use crate::registry::Api;
use crate::registry::openrouter::{Endpoint, ModelEvidence, ReasoningFacts};

/// Each wire's dialect revision.
const fn dialect_revision(api: Api) -> u32 {
    match api {
        Api::Responses => 3,
        Api::Chat | Api::Messages => 1,
    }
}

const ROUTING: &str = "routing=gateway-managed;endpoint-claim=none;cross-protocol-fallback=false";
const OUTPUT_DEFAULT: u32 = 4_096;
const REASONING_OUTPUT_DEFAULT: u32 = 16_384;
const OUTPUT_CEILING: u32 = 32_768;
const OUTPUT_FLOOR: u32 = 4_096;
const OUTPUT_RUNGS: [u32; 4] = [4_096, 8_192, 16_384, 32_768];

/// The capability note and the reviewed instant the wire declares.
pub(super) const fn capability_note(api: Api) -> (&'static str, u64) {
    match api {
        Api::Chat => (
            "reviewed OpenRouter Chat Completions streaming, client function tools, and reasoning grammar; dynamic endpoint facts remain separate prerequisites",
            REVIEWED_AT,
        ),
        Api::Responses => (
            "Custom OpenRouter Responses grammar; GatewayManaged requires all emitted parameters",
            REVIEWED_AT,
        ),
        Api::Messages => ("Custom OpenRouter Messages dialect", 0),
    }
}

/// The wire's profile, protocol and lowering revision.
fn profile(api: Api) -> (&'static str, &'static str, u32, &'static str) {
    match api {
        Api::Chat => (
            OPENROUTER_CHAT_PROTOCOL_ID,
            "openrouter.chat.dynamic-v1",
            1,
            "openrouter-chat-lowering-v3",
        ),
        Api::Responses => (
            OPENROUTER_RESPONSES_PROTOCOL_ID,
            "openrouter.responses.dynamic-custom-v1",
            3,
            "plakous-openrouter-responses-adapter-v2",
        ),
        Api::Messages => (
            OPENROUTER_MESSAGES_PROTOCOL_ID,
            "openrouter.messages.dynamic-custom-v1",
            1,
            "openrouter-messages-lowering-v1",
        ),
    }
}

fn uses_parameter(api: Api, parameter: &str) -> bool {
    matches!(parameter, "tools" | "max_tokens" | "reasoning")
        || (parameter == "stop" && api != Api::Responses)
        || (parameter == "tool_choice" && api != Api::Chat)
}

fn eligible(api: Api, endpoint: &Endpoint, reasoning: bool, tools: bool) -> bool {
    let parameters = &endpoint.supported_parameters;
    let auto = endpoint.tool_choice.unwrap_or_default().auto == Some(true);
    (!tools || parameters.contains("tools"))
        && parameters.contains("max_tokens")
        && (api == Api::Chat || parameters.contains("tool_choice"))
        && (api != Api::Messages || auto)
        && (!reasoning || parameters.contains("reasoning"))
}

/// The reasoning facts as discovery recorded them: an absent flag is false.
#[derive(Serialize)]
struct Reasoning<'a> {
    supported_efforts: Option<&'a [String]>,
    default_effort: Option<&'a str>,
    default_enabled: bool,
    supports_max_tokens: bool,
    mandatory: bool,
}

impl<'a> From<&'a ReasoningFacts> for Reasoning<'a> {
    fn from(facts: &'a ReasoningFacts) -> Self {
        Self {
            supported_efforts: facts.supported_efforts(),
            default_effort: facts.default_effort.as_deref(),
            default_enabled: facts.default_enabled(),
            supports_max_tokens: facts.supports_max_tokens(),
            mandatory: facts.mandatory(),
        }
    }
}

#[derive(Serialize)]
struct Envelope {
    available: bool,
    minimum_prompt: Option<u64>,
    minimum_completion: Option<u64>,
    minimum_context: Option<u64>,
    endpoints: BTreeSet<EndpointFacts>,
    output_default: u32,
    output_ceiling: u32,
    output_half_window_cap: u64,
    output_floor: u32,
    output_rungs: [u32; 4],
    output_bound: u64,
    input_ceiling: u64,
    maximum_projected_input: Option<u64>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct EndpointFacts {
    parameters: BTreeSet<String>,
    tool_choice: [bool; 4],
    implicit_caching: bool,
    reasoning: bool,
}

fn projected_input(evidence: &ModelEvidence, endpoints: &[&Endpoint], output: u64) -> Option<u64> {
    if endpoints.is_empty() {
        return None;
    }
    let mut input = evidence.context_length.saturating_sub(output);
    for endpoint in endpoints {
        if endpoint
            .max_completion_tokens
            .is_none_or(|bound| bound < output)
        {
            return None;
        }
        let context = endpoint.context_length.map(|c| c.saturating_sub(output));
        let prompt = match (endpoint.max_prompt_tokens, context) {
            (Some(prompt), Some(context)) => prompt.min(context),
            (Some(bound), None) | (None, Some(bound)) => bound,
            (None, None) => return None,
        };
        input = input.min(prompt);
    }
    (input > 0).then_some(input)
}

fn envelope(evidence: &ModelEvidence, api: Api, reasoning: bool, tools: bool) -> Envelope {
    let endpoints: Vec<_> = (evidence.endpoints.iter())
        .filter(|endpoint| eligible(api, endpoint, reasoning, tools))
        .collect();
    let reasons = (endpoints.iter()).any(|e| e.supported_parameters.contains("reasoning"));
    let output_default = if reasoning || reasons {
        REASONING_OUTPUT_DEFAULT
    } else {
        OUTPUT_DEFAULT
    };
    let half = evidence.context_length / 2;
    let budget = (endpoints.iter())
        .filter_map(|endpoint| endpoint.max_completion_tokens)
        .min()
        .unwrap_or(u64::from(output_default))
        .min(u64::from(OUTPUT_CEILING))
        .min(half);
    let output_bound = (OUTPUT_RUNGS.iter().rev())
        .find(|rung| u64::from(**rung) <= budget)
        .map_or(budget, |rung| u64::from(*rung))
        .max(u64::from(OUTPUT_FLOOR));
    let minimum =
        |bound: fn(&Endpoint) -> Option<u64>| endpoints.iter().map(|e| bound(e)).min().flatten();
    let explicit = api != Api::Chat;
    Envelope {
        available: !endpoints.is_empty(),
        minimum_prompt: minimum(|e| e.max_prompt_tokens),
        minimum_completion: minimum(|e| e.max_completion_tokens),
        minimum_context: minimum(|e| e.context_length),
        endpoints: (endpoints.iter())
            .map(|endpoint| {
                let choice = endpoint.tool_choice.unwrap_or_default();
                let mode = |mode: Option<bool>| explicit && mode == Some(true);
                EndpointFacts {
                    parameters: (endpoint.supported_parameters.iter())
                        .filter(|parameter| uses_parameter(api, parameter))
                        .cloned()
                        .collect(),
                    tool_choice: [
                        mode(choice.none),
                        mode(choice.auto),
                        mode(choice.required),
                        mode(choice.function),
                    ],
                    implicit_caching: endpoint.supports_implicit_caching == Some(true),
                    reasoning: endpoint.supported_parameters.contains("reasoning"),
                }
            })
            .collect(),
        output_default,
        output_ceiling: OUTPUT_CEILING,
        output_half_window_cap: half,
        output_floor: OUTPUT_FLOOR,
        output_rungs: OUTPUT_RUNGS,
        output_bound,
        input_ceiling: evidence.context_length.saturating_sub(output_bound),
        maximum_projected_input: projected_input(evidence, &endpoints, output_bound),
    }
}

/// The digest of what discovery admitted for `api`, under both reasoning
/// dispositions.
fn admission(
    evidence: &OpenRouterChatModelEvidence,
    api: Api,
) -> Result<Digest, OpenRouterBuildError> {
    let model = &evidence.evidence;
    let (protocol, profile, revision, lowering) = profile(api);
    let facts = serde_json::to_vec(&(
        evidence.model(),
        (protocol, profile, revision),
        lowering,
        model.context_length,
        model.reasoning.as_ref().map(Reasoning::from),
        (model.supported_parameters.iter())
            .filter(|parameter| uses_parameter(api, parameter))
            .collect::<Vec<_>>(),
        envelope(model, api, false, true),
        envelope(model, api, true, true),
        (api == Api::Chat).then(|| {
            (
                envelope(model, api, false, false),
                envelope(model, api, true, false),
            )
        }),
    ))
    .map_err(|_| OpenRouterBuildError::Configuration)?;
    Ok(Digest::sha256(
        DigestDomain::ProviderSemanticEvidence,
        1,
        &[b"plakous-openrouter/wire-admission-v3", &facts],
    )?)
}

fn json(value: &impl Serialize) -> Result<Vec<u8>, OpenRouterBuildError> {
    serde_json::to_vec(value).map_err(|_| OpenRouterBuildError::Configuration)
}

/// What the configuration binds besides the descriptor and behavior.
pub(super) struct Binding<'a> {
    pub identity: &'a OpenRouterRouteIdentity,
    pub evidence: &'a OpenRouterChatModelEvidence,
    pub context: &'a ContextContract,
    pub descriptor: &'a ResolvedModelDescriptor,
    pub runtime: &'a RuntimeModelAuthority,
    pub implementation: ModelImplementationIdentity,
}

/// Compiles `selected` for `api` with that wire's semantic evidence and
/// family policy.
pub(super) fn compile(
    api: Api,
    selected: SelectedProviderConfiguration,
    binding: Binding<'_>,
) -> Result<CompiledProviderConfiguration, OpenRouterBuildError> {
    let Binding {
        identity,
        evidence,
        context,
        descriptor,
        runtime,
        implementation,
    } = binding;
    let retention = identity.retention_policy();
    let collection = retention.map(OpenRouterRetentionPolicy::data_collection);
    let admitted = admission(evidence, api)?;
    let revision = dialect_revision(api);
    let (semantic, policy) = match api {
        Api::Responses => {
            let target = Digest::sha256(
                DigestDomain::ModelBinding,
                1,
                &[
                    b"plakous-openrouter/responses-target-v1",
                    OPENROUTER_RESPONSES_PATH.as_bytes(),
                    OPENROUTER_RESPONSES_PROTOCOL_ID.as_bytes(),
                    &revision.to_be_bytes(),
                    identity.fingerprint().as_bytes(),
                    &admitted.identity_bytes(),
                    &context.semantic_identity().identity_bytes(),
                    ROUTING.as_bytes(),
                ],
            )?;
            let semantic = json(&(
                "plakous-openrouter/responses-semantic-v1",
                OPENROUTER_RESPONSES_PATH,
                OPENROUTER_RESPONSES_PROTOCOL_ID,
                revision,
                target,
                ROUTING,
            ))?;
            let authority = ResolvedProviderAuthorityBinding::new(
                descriptor,
                runtime,
                ProviderSemanticEvidence::new(1, semantic)?,
            )?;
            let retention = retention.ok_or(OpenRouterBuildError::MissingRetentionPolicy)?;
            let router = Digest::sha256(
                DigestDomain::ModelBinding,
                1,
                &[
                    b"responses-router-policy-gateway-managed-v1",
                    if retention.data_collection().is_some() {
                        b"data-collection-selected"
                    } else {
                        b"data-collection-absent"
                    },
                    retention.data_collection().unwrap_or_default().as_bytes(),
                    match retention.zdr() {
                        None => b"zdr-absent",
                        Some(true) => b"zdr-true",
                        Some(false) => b"zdr-false",
                    },
                ],
            )
            .map_err(|_| OpenRouterBuildError::Configuration)?;
            return Ok(crate::codec::responses::configuration::compile(
                &selected,
                descriptor.clone(),
                implementation,
                authority,
                super::RESPONSES.compat,
                Some(router),
            )?);
        }
        Api::Chat => (
            json(&(
                "plakous-openrouter/chat-semantic-v1",
                OPENROUTER_CHAT_COMPLETIONS_PATH,
                OPENROUTER_CHAT_PROTOCOL_ID,
                revision,
                evidence.model(),
                "GatewayManaged",
                admitted,
                "reasoning-replay=visible-only",
                "reasoning-alias=either-bind-first",
                collection,
                retention.and_then(OpenRouterRetentionPolicy::zdr),
                false,
            ))?,
            json(&(
                "GatewayManaged",
                "reasoning-replay=visible-only",
                "reasoning-alias=either-bind-first",
                "aggregate-artifact=none",
                "cross-protocol-fallback=false",
            ))?,
        ),
        Api::Messages => {
            let zdr = retention.map(|policy| policy.zdr() == Some(true));
            (
                json(&(
                    "plakous-openrouter/messages-semantic-v1",
                    OPENROUTER_MESSAGES_PATH,
                    OPENROUTER_MESSAGES_PROTOCOL_ID,
                    revision,
                    evidence.model(),
                    admitted,
                    collection,
                    zdr,
                    ROUTING,
                ))?,
                json(&(
                    "messages-router=gateway-managed",
                    collection,
                    zdr,
                    "stream-extensions=openrouter-v1",
                    "client-tools-only",
                    "aggregate-artifact=none",
                ))?,
            )
        }
    };
    let authority = ResolvedProviderAuthorityBinding::new(
        descriptor,
        runtime,
        ProviderSemanticEvidence::new(1, semantic)?,
    )?;
    let family = descriptor.model_family().cloned();
    let family = family.ok_or(OpenRouterBuildError::Configuration)?;
    let policy = FamilyPolicyEnvelope::new(family, 1, 1, revision, policy)?;
    let effective = EffectiveProviderConfiguration::compile(
        &selected,
        descriptor.clone(),
        implementation,
        authority,
        selected.behavior().clone(),
        policy,
    )?;
    Ok(CompiledProviderConfiguration::new(selected, effective)?)
}
