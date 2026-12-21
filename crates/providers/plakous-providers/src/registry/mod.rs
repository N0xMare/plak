//! The route registry: one static [`RouteSpec`] row per route.
//!
//! The registry knows routes and nothing about wire grammar: a row names its
//! codec ([`Api`]), exact origin and path, authentication, the upstream pins
//! its credential may reach, plain compat flags for the codec and at most
//! three hook functions. It does no I/O. Persisted `RouteId` and `ProtocolId`
//! strings in the rows are frozen so exact reopen keeps working.

pub mod catalog;
pub mod models;
pub mod openrouter;
pub mod pins;

use std::collections::BTreeMap;
use std::fmt;

use plakous_model::{ModelError, ModelPreparationContext, ReasoningEffort};

use crate::auth::custody::KeyHeaderForm;
use crate::codec::LowerError;
use crate::oauth::OAuthProvider;
use crate::transport::{HeaderName, HeaderValue, Headers};
use pins::UpstreamPin;

/// The wire grammar a route speaks, which selects its codec.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Api {
    /// Anthropic Messages.
    Messages,
    /// `OpenAI` Responses.
    Responses,
    /// Chat Completions.
    Chat,
}

/// How a route authenticates.
#[derive(Clone, Copy)]
pub enum AuthSpec {
    /// An API key: `x-api-key: <key>` ([`KeyHeaderForm::Raw`]) or
    /// `authorization: Bearer <key>` ([`KeyHeaderForm::Bearer`]).
    ApiKey {
        /// How the key becomes its header value.
        header: KeyHeaderForm,
    },
    /// An operator-configured compatible endpoint that may take a bearer.
    OptionalBearer,
    /// A subscription login.
    OAuth(&'static dyn OAuthProvider),
}

impl AuthSpec {
    /// The credential header an API key or optional bearer travels in; an
    /// OAuth route's headers come from its pins.
    #[must_use]
    pub const fn key_header(&self) -> Option<&'static str> {
        match self {
            Self::ApiKey {
                header: KeyHeaderForm::Raw,
            } => Some("x-api-key"),
            Self::ApiKey {
                header: KeyHeaderForm::Bearer,
            }
            | Self::OptionalBearer => Some("authorization"),
            Self::OAuth(_) => None,
        }
    }
}

impl fmt::Debug for AuthSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey { header } => formatter
                .debug_struct("ApiKey")
                .field("header", header)
                .finish(),
            Self::OptionalBearer => formatter.write_str("OptionalBearer"),
            Self::OAuth(provider) => formatter
                .debug_tuple("OAuth")
                .field(&provider.kind())
                .finish(),
        }
    }
}

/// Which runtime-owned key, if any, a route sends for provider prompt caching.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheKey {
    /// No cache key is sent.
    None,
    /// The runtime's branch cache affinity, as `prompt_cache_key`.
    Affinity,
    /// The credential gateway's session key.
    GatewaySession,
}

/// How a Responses function tool's `strict` field is written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StrictField {
    /// The field is omitted.
    Omit,
    /// `"strict": true`.
    True,
    /// `"strict": false`.
    False,
    /// `"strict": null`.
    Null,
}

/// Where Responses system instructions go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Instructions {
    /// The top-level `instructions` string.
    TopLevel,
    /// A system message first in `input[]`.
    InputSystemFirst,
    /// Top-level tools and an identified developer message first in `input[]`.
    CodexDeveloper,
    /// Tools and developer instructions inside `input[]` (Codex Responses Lite).
    CodexLite,
}

/// Which Chat delta field carries visible reasoning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningField {
    /// `reasoning`.
    Reasoning,
    /// `reasoning_content`.
    ReasoningContent,
    /// Either; the first one seen binds the stream.
    Either,
    /// None: the endpoint has no reasoning field, so reasoning deltas are
    /// dropped.
    None,
}

/// Messages wire flags that vary by route. Per-request facts come from the
/// plan and the lowering context.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent wire knob, as compat tables are"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MessagesCompat {
    /// Emits `cache_control` breakpoints on content.
    pub prompt_cache: bool,
    /// Emits the top-level automatic `cache_control`.
    pub top_level_prompt_cache: bool,
    /// The `ttl` of emitted breakpoints, when not the provider default.
    pub prompt_cache_ttl: Option<&'static str>,
    /// Omits `thinking` when reasoning is disabled instead of sending `disabled`.
    pub omit_disabled_thinking: bool,
    /// Refuses replay of thinking without an exact-scope signature.
    pub strict_thinking_replay: bool,
    /// The `thinking.display` value, when the route sets one.
    pub thinking_display: Option<&'static str>,
    /// System blocks every request starts with, before the plan's system text.
    pub system_prefixes: &'static [&'static str],
    /// Emits `metadata.user_id` from the account's wire identity.
    pub metadata_user_id: bool,
    /// Emits the `context_management` edit.
    pub context_management: bool,
    /// Emits `diagnostics` with the previous message id.
    pub diagnostics: bool,
    /// Caps `max_tokens` at the model row's request default.
    pub output_cap_from_model_default: bool,
}

/// Responses wire flags that vary by route: today's request policy as plain
/// data. Model-level facts (image input, parallel tool calls) come from the
/// model row.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent wire knob, as compat tables are"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesCompat {
    /// Named `service_tier` values the route admits; empty admits only the default.
    pub service_tiers: &'static [&'static str],
    /// Emits `max_output_tokens`.
    pub max_output_tokens: bool,
    /// How function tools carry `strict`.
    pub function_strict: StrictField,
    /// Lowers a UTF-8 input tool to a `custom` grammar tool; otherwise refuses it.
    pub custom_tools: bool,
    /// Emits `tool_choice` even without tools.
    pub tool_choice_always: bool,
    /// Continues from a stored response by `previous_response_id`.
    pub stored_continuation: bool,
    /// Emits the `store` field.
    pub store_field: bool,
    /// The prompt cache key the route sends.
    pub prompt_cache: CacheKey,
    /// Admits strict JSON-schema structured output.
    pub structured_output: bool,
    /// Admits images inside tool results.
    pub tool_result_images: bool,
    /// Emits `parallel_tool_calls` when tools are present.
    pub parallel_tool_calls_field: bool,
    /// Reasoning efforts the route admits.
    pub reasoning_efforts: &'static [ReasoningEffort],
    /// The `reasoning.summary` value, when the route sets one.
    pub reasoning_summary: Option<&'static str>,
    /// The `include[]` entry that returns encrypted reasoning, when used.
    pub reasoning_include: Option<&'static str>,
    /// Sends [`Self::reasoning_include`] even when reasoning is disabled.
    pub reasoning_include_always: bool,
    /// Drops reasoning items that cannot be replayed instead of refusing.
    pub drop_unreplayable_reasoning: bool,
    /// Where system instructions go.
    pub instructions: Instructions,
    /// Reports the transport's request id as the response's provider request id.
    pub request_id: bool,
}

/// Chat Completions wire flags that vary by route.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent wire knob, as compat tables are"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChatCompat {
    /// `max_tokens` or `max_completion_tokens`.
    pub output_limit_field: &'static str,
    /// Replays reasoning details exactly; otherwise only visible reasoning text.
    pub exact_reasoning_replay: bool,
    /// The delta field that carries visible reasoning.
    pub reasoning_field: ReasoningField,
    /// Writes disabled reasoning as `reasoning: { enabled: false }`; otherwise omits it.
    pub disabled_reasoning_enabled_false: bool,
    /// `tool_choice: none` omits the tools.
    pub tool_choice_none_omits_tools: bool,
    /// `tool_choice: auto` omits the field.
    pub tool_choice_auto_uses_default: bool,
    /// Emits `strict` on function tools.
    pub tool_strict: bool,
    /// The cache or session key the route sends.
    pub prompt_cache: CacheKey,
}

/// A route's codec flags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compat {
    /// Messages flags.
    Messages(MessagesCompat),
    /// Responses flags.
    Responses(ResponsesCompat),
    /// Chat Completions flags.
    Chat(ChatCompat),
}

impl Compat {
    /// The grammar these flags belong to.
    #[must_use]
    pub const fn api(&self) -> Api {
        match self {
            Self::Messages(_) => Api::Messages,
            Self::Responses(_) => Api::Responses,
            Self::Chat(_) => Api::Chat,
        }
    }
}

/// The persisted identity of a route's prepared calls. These strings are
/// recorded in session journals, so each row keeps today's values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordSpec {
    /// The protocol family id, such as `messages` or `responses`.
    pub family: &'static str,
    /// The lowering (adapter) revision.
    pub lowering_revision: &'static str,
    /// The canonical projection revision.
    pub projection_revision: &'static str,
    /// The wire accounting revision.
    pub accounting_revision: &'static str,
    /// Domain bytes hashed before the body into the wire digest.
    pub wire_domain: &'static [u8],
    /// The wire name of the enforced output maximum, such as `max_tokens`.
    pub output_field: &'static str,
    /// The token cost charged per image, when the route bounds it.
    pub image_maximum: Option<u64>,
    /// Refusal when the descriptor carries no context measurement; `None`
    /// prepares without one.
    pub missing_measurement: Option<&'static str>,
}

/// What a hook sees of one prepared request. Never carries credentials.
#[derive(Clone, Copy, Debug)]
pub struct RequestCx<'a> {
    /// The route.
    pub spec: &'static RouteSpec,
    /// The wire model id.
    pub model: &'a str,
    /// The codec's lowered body for `finalize_body`; the final sealed body
    /// for `headers`.
    pub body: &'a [u8],
    /// Non-secret account identity values under provider-owned keys.
    pub wire_identity: &'a BTreeMap<String, String>,
    /// The runtime's preparation context: cache affinity and continuation.
    pub context: &'a ModelPreparationContext,
    /// The validated request plan being lowered.
    pub plan: &'a plakous_model::ValidatedRequestPlan,
    /// Root vs spawned-child session lineage.
    pub lineage: plakous_model::SessionLineage,
}

/// Credential header names a hook may never set.
const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "proxy-authorization",
    "x-api-key",
];

/// Ordered non-secret request headers a route adds.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HeaderList {
    headers: Vec<(HeaderName, HeaderValue)>,
    credentials_at: Option<usize>,
}

impl HeaderList {
    /// No headers.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            headers: Vec::new(),
            credentials_at: None,
        }
    }

    /// Appends `name: value`.
    ///
    /// # Errors
    /// Refuses a credential header name, a route's own credential header, and
    /// a name or value that is not a valid header.
    pub fn push(
        &mut self,
        spec: &RouteSpec,
        name: &'static str,
        value: &str,
    ) -> Result<(), LowerError> {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| LowerError::invalid("a route header name is invalid"))?;
        let reserved = RESERVED_HEADERS.contains(&name.as_str())
            || spec
                .pins
                .iter()
                .any(|pin| pin.credential_headers.contains(&name.as_str()));
        if reserved {
            return Err(LowerError::invalid("a route hook set a credential header"));
        }
        let value = HeaderValue::from_str(value)
            .map_err(|_| LowerError::invalid("a route header value is invalid"))?;
        self.headers.push((name, value));
        Ok(())
    }

    /// Marks where dispatch inserts the custodian's credential headers.
    /// Without this call, credentials are appended after all route headers.
    pub fn credentials_here(&mut self) {
        self.credentials_at = Some(self.headers.len());
    }

    /// Where dispatch inserts credential headers, if positioned explicitly.
    #[must_use]
    pub const fn credentials_position(&self) -> Option<usize> {
        self.credentials_at
    }

    /// The headers in order.
    pub fn iter(&self) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
        self.headers.iter().map(|(name, value)| (name, value))
    }

    /// The number of headers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.headers.len()
    }

    /// Whether no headers were added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }
}

/// Adds a route's non-secret headers to one request.
pub type HeadersHook = fn(&RequestCx<'_>, &mut HeaderList) -> Result<(), LowerError>;
/// Rewrites the sealed body once before it is digested (Claude `cch`).
pub type FinalizeBodyHook = fn(&RequestCx<'_>, Vec<u8>) -> Result<Vec<u8>, LowerError>;
/// Classifies an error response to a request for the named wire model
/// before the shared mapping (`SuperGrok` 426).
pub type ClassifyErrorHook = fn(&str, u16, &Headers, &[u8]) -> Option<ModelError>;

/// The code that is unique to one route. Everything else is data.
#[derive(Clone, Copy, Debug)]
pub struct RouteHooks {
    /// Adds the route's non-secret headers to every inference request.
    pub headers: HeadersHook,
    /// Rewrites the lowered body once, before sealing.
    pub finalize_body: Option<FinalizeBodyHook>,
    /// Classifies a non-success response first; `None` falls through.
    pub classify_error: Option<ClassifyErrorHook>,
    /// A 401 `authentication_error` wrapping an upstream 503 overload is
    /// retried as that 503, never a credential rejection.
    pub wrapped_overload: bool,
    /// The upstream may omit `Content-Type` on its event stream, so a 2xx
    /// without one is read as the stream. Any other media type still fails.
    pub untyped_stream: bool,
    /// Counts the sealed body's input tokens as the route's measurement
    /// certificate defines them; `None` counts one token per body byte.
    pub input_tokens: Option<InputTokensHook>,
}

impl RouteHooks {
    /// A route with no hooks.
    pub const NONE: Self = Self {
        headers: no_headers,
        finalize_body: None,
        classify_error: None,
        wrapped_overload: false,
        untyped_stream: false,
        input_tokens: None,
    };
}

/// Counts a sealed body's input tokens (Codex's reference count).
pub type InputTokensHook = fn(&[u8]) -> Option<u64>;

#[allow(
    clippy::unnecessary_wraps,
    reason = "matches the hook signature routes fill in"
)]
const fn no_headers(_: &RequestCx<'_>, _: &mut HeaderList) -> Result<(), LowerError> {
    Ok(())
}

/// One route: everything that varies by provider but is not code.
#[derive(Debug)]
pub struct RouteSpec {
    /// Persisted `RouteId`, unchanged from today.
    pub route: &'static str,
    /// Persisted `ProtocolId`, unchanged from today.
    pub protocol: &'static str,
    /// The gateway account kind, such as `codex`.
    pub account_kind: &'static str,
    /// The exact origin; empty for a route whose operator supplies it at
    /// connect (the custom compatible endpoint).
    pub origin: &'static str,
    /// The inference path.
    pub path: &'static str,
    /// Authentication.
    pub auth: AuthSpec,
    /// Every URL this route's credential may reach.
    pub pins: &'static [UpstreamPin],
    /// Codec flags; their grammar selects the codec.
    pub compat: Compat,
    /// Route-only code.
    pub hooks: RouteHooks,
    /// Persisted prepared-call identity.
    pub record: RecordSpec,
    /// When the row's upstream facts are due for review, in Unix seconds.
    pub review_due_unix: u64,
}

/// The pinned compatibility facts of one subscription login, which an
/// operator's consent names. The facade owns the consent itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompatibilityProfile {
    /// The profile id.
    pub id: &'static str,
    /// The reviewed source revision.
    pub source_revision: &'static str,
    /// A second reviewed source, when the login joins two.
    pub secondary_source_revision: Option<&'static str>,
    /// The notice revision a consent names.
    pub notice_revision: &'static str,
    /// When the pins were reviewed, in Unix seconds.
    pub reviewed_at: u64,
    /// When the pins are due for review, in Unix seconds; advisory.
    pub review_due_at: u64,
    /// The kill-switch revision.
    pub kill_switch_revision: &'static str,
    /// Whether this build has disabled the profile.
    pub killed: bool,
}

/// Every route this build carries. Each cutover adds its rows in its slot.
pub static ROUTES: &[&RouteSpec] = &[
    // Anthropic API and Claude OAuth.
    #[cfg(feature = "anthropic")]
    &crate::routes::anthropic_api::SPEC,
    #[cfg(feature = "anthropic")]
    &crate::routes::claude_oauth::SPEC,
    // OpenAI API and Codex OAuth.
    #[cfg(feature = "openai")]
    &crate::routes::openai_api::OPENAI_API,
    #[cfg(feature = "openai-native-auth")]
    &crate::routes::codex_oauth::CODEX_OAUTH,
    // xAI API and SuperGrok OAuth.
    #[cfg(feature = "xai")]
    &crate::routes::xai_api::SPEC,
    #[cfg(feature = "xai")]
    &crate::routes::supergrok_oauth::SPEC,
    // OpenRouter Chat, Responses and Messages; custom compatible endpoint.
    #[cfg(feature = "openrouter")]
    &crate::routes::openrouter::CHAT,
    #[cfg(feature = "openrouter")]
    &crate::routes::openrouter::CHAT_REASONING_OFF,
    #[cfg(feature = "openrouter")]
    &crate::routes::openrouter::RESPONSES,
    #[cfg(feature = "openrouter")]
    &crate::routes::openrouter::MESSAGES,
    #[cfg(feature = "openai-compat")]
    &crate::routes::openai_compat::OPENAI_COMPAT[0],
    #[cfg(feature = "openai-compat")]
    &crate::routes::openai_compat::OPENAI_COMPAT[1],
    #[cfg(feature = "openai-compat")]
    &crate::routes::openai_compat::OPENAI_COMPAT[2],
    #[cfg(feature = "openai-compat")]
    &crate::routes::openai_compat::OPENAI_COMPAT[3],
];

/// The row with persisted route id `route`.
#[must_use]
pub fn route(route: &str) -> Option<&'static RouteSpec> {
    ROUTES.iter().copied().find(|spec| spec.route == route)
}
