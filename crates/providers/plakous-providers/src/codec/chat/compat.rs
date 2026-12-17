//! The Chat flag rows and the persisted `chat.reasoning_detail` V1 replay
//! payload, byte for byte with the old Chat kernel's encoding.

use plakous_model::{
    Digest, EffectiveProviderConfigurationId, ModelId, ProtocolId, ReasoningPolicy,
    SelectedProviderConfigurationId, SemanticJsonV1,
};
use serde::{Deserialize, Serialize};

use crate::codec::LowerError;
use crate::registry::{CacheKey, ChatCompat, Compat, ReasoningField};

/// The replay kind and schema revision of a reasoning detail envelope.
pub const REASONING_DETAIL_KIND: &str = "chat.reasoning_detail";
pub const REPLAY_SCHEMA_REVISION: u32 = 1;

/// The `OpenRouter` Chat row: gateway-managed routing comes from the route's
/// `provider` and `plugins` extensions; `session_id` pins sticky routing.
pub const OPENROUTER: ChatCompat = ChatCompat {
    output_limit_field: "max_tokens",
    exact_reasoning_replay: false,
    reasoning_field: ReasoningField::Either,
    disabled_reasoning_enabled_false: false,
    tool_choice_none_omits_tools: true,
    tool_choice_auto_uses_default: true,
    tool_strict: true,
    prompt_cache: CacheKey::GatewaySession,
};

/// An operator's compatible endpoint; `strict` is its configured
/// `strict_tool_schemas` and `reasoning` its `reasoning_field`.
#[must_use]
pub const fn compatible(strict: bool, reasoning: bool) -> ChatCompat {
    ChatCompat {
        output_limit_field: "max_tokens",
        exact_reasoning_replay: false,
        reasoning_field: if reasoning {
            ReasoningField::Either
        } else {
            ReasoningField::None
        },
        disabled_reasoning_enabled_false: false,
        tool_choice_none_omits_tools: true,
        tool_choice_auto_uses_default: true,
        tool_strict: strict,
        prompt_cache: CacheKey::None,
    }
}

/// The Chat flags of a route's compat; refuses another grammar's flags.
pub fn chat_flags(compat: &Compat) -> Result<&ChatCompat, LowerError> {
    match compat {
        Compat::Chat(flags) => Ok(flags),
        Compat::Messages(_) | Compat::Responses(_) => Err(LowerError::invalid(
            "the route's flags are not Chat Completions flags",
        )),
    }
}

/// Which delta spelling carries visible reasoning, as persisted in replay.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Alias {
    Reasoning,
    ReasoningContent,
    /// The first nonempty spelling binds the response.
    EitherBindFirst,
}

impl Alias {
    #[must_use]
    pub const fn of(field: ReasoningField) -> Self {
        match field {
            ReasoningField::Reasoning => Self::Reasoning,
            ReasoningField::ReasoningContent => Self::ReasoningContent,
            ReasoningField::Either | ReasoningField::None => Self::EitherBindFirst,
        }
    }

    #[must_use]
    pub fn admits(self, bound: Self) -> bool {
        bound != Self::EitherBindFirst && (self == Self::EitherBindFirst || self == bound)
    }
}

/// The exact target a reasoning detail replays to: protocol, requested
/// model, account and both provider configurations.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayTarget {
    pub protocol: ProtocolId,
    pub requested_model: ModelId,
    pub account_binding: Digest,
    pub selected_provider_configuration: SelectedProviderConfigurationId,
    pub effective_provider_configuration: EffectiveProviderConfigurationId,
}

impl ReplayTarget {
    /// The target a request lowered under `cx` replays to.
    pub fn of(request: &plakous_model::ModelRequest, cx: &crate::codec::LowerCx<'_>) -> Self {
        Self {
            protocol: cx.descriptor.protocol().clone(),
            requested_model: cx.descriptor.requested_model().clone(),
            account_binding: cx.context.authority().account_binding(),
            selected_provider_configuration: request.selected_provider_configuration_id(),
            effective_provider_configuration: request.effective_provider_configuration_id(),
        }
    }
}

/// One reasoning detail, byte for byte, with its producing policy, the
/// route's alias policy, the bound spelling and its source position.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DetailReplay {
    pub target: ReplayTarget,
    pub reasoning_policy: ReasoningPolicy,
    pub alias_policy: Alias,
    pub bound_alias: Alias,
    pub exact_json: String,
    pub source_ordinal: u32,
}

/// Largest retained detail in bytes, and most details one message replays.
pub const MAX_DETAIL_BYTES: usize = 1024 * 1024;
pub const MAX_DETAILS: u32 = 4096;

impl DetailReplay {
    /// Whether the detail is well-formed and within its bounds.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        self.alias_policy.admits(self.bound_alias)
            && !self.exact_json.is_empty()
            && self.exact_json.len() <= MAX_DETAIL_BYTES
            && self.source_ordinal < MAX_DETAILS
            && SemanticJsonV1::parse(&self.exact_json).is_ok_and(|value| value.value().is_object())
    }
}
