//! Wire codecs: one per wire grammar (Messages, Responses, Chat Completions).
//!
//! A codec lowers a validated plan to sealed request bytes, decodes the
//! response stream to [`ModelEvent`]s and one terminal [`ModelResponse`], and
//! reads provider error bodies. It knows wire grammar and nothing about
//! routes: URLs, headers, credentials and retries belong to the registry and
//! dispatch.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use plakous_model::{
    Digest, ModelError, ModelErrorKind, ModelEvent, ModelPreparationContext, ModelPreparationError,
    ModelPreparationErrorKind, ModelProviderRequestId, ModelResponse, PreparedCacheUse,
    ResolvedModelDescriptor, SafeDiagnostic, ValidatedRequestPlan,
};
use serde::Serialize;
use serde_json::{Map, Value};

pub use crate::dispatch::retry::ReplaySafety;
use crate::registry::{Api, Compat};
use crate::transport::SseMessage;

#[cfg(all(test, any(feature = "messages", feature = "responses")))]
#[path = "../../tests/parity/canon.rs"]
mod canon;
#[cfg(feature = "chat-completions")]
pub mod chat;
#[cfg(feature = "messages")]
pub mod messages;
#[cfg(feature = "responses")]
pub mod responses;
pub mod side;

/// Constructs one attempt's stream decoder bound to the call's lowered plan.
pub type DecoderFactory = Arc<
    dyn Fn(&DecodeCx<'_>, Option<ModelProviderRequestId>) -> Box<dyn StreamDecoder> + Send + Sync,
>;

/// One wire grammar.
pub trait WireCodec: Send + Sync + 'static {
    /// The grammar this codec speaks; a route's [`Compat`] must match it.
    fn api(&self) -> Api;

    /// Lowers `plan` once per logical call: the exact request body, the
    /// call-bound decoder factory and the decoder's recovery state.
    ///
    /// # Errors
    /// Refuses a plan the route cannot carry, before any provider work.
    fn prepare(
        &self,
        plan: &ValidatedRequestPlan,
        cx: &LowerCx<'_>,
    ) -> Result<Prepared, LowerError>;

    /// Rebuilds a stream decoder from [`Prepared::recovery`], without the
    /// original request plan; `None` when the state does not bind to
    /// `descriptor` and the context's account.
    fn recover(
        &self,
        state: &str,
        cx: &DecodeCx<'_>,
        descriptor: &ResolvedModelDescriptor,
        request_id: Option<ModelProviderRequestId>,
    ) -> Option<Box<dyn StreamDecoder>>;

    /// Reads a non-success response body.
    fn provider_error(&self, status: u16, body: &[u8]) -> ProviderErrorFacts;
}

/// The codec for `api` in this build.
#[must_use]
pub const fn for_api(api: Api) -> Option<&'static dyn WireCodec> {
    match api {
        Api::Messages => {
            #[cfg(feature = "messages")]
            {
                Some(&messages::CODEC)
            }
            #[cfg(not(feature = "messages"))]
            {
                None
            }
        }
        Api::Responses => {
            #[cfg(feature = "responses")]
            {
                Some(&responses::ResponsesCodec)
            }
            #[cfg(not(feature = "responses"))]
            {
                None
            }
        }
        Api::Chat => {
            #[cfg(feature = "chat-completions")]
            {
                Some(&chat::CHAT)
            }
            #[cfg(not(feature = "chat-completions"))]
            {
                None
            }
        }
    }
}

/// One lowered logical call: what dispatch sends, how it decodes each
/// physical attempt, and what a relay journal keeps to decode after a restart.
pub struct Prepared {
    /// The sealed request.
    pub lowered: Lowered,
    /// A fresh decoder per physical attempt, bound to this call's plan.
    pub decoder: DecoderFactory,
    /// Non-secret serialized decoder state for [`WireCodec::recover`].
    pub recovery: Option<String>,
}

/// What a codec reads besides the plan when it lowers.
#[derive(Clone, Copy, Debug)]
pub struct LowerCx<'a> {
    /// The route's flags for this codec.
    pub compat: &'a Compat,
    /// The resolved model.
    pub descriptor: &'a ResolvedModelDescriptor,
    /// The runtime's preparation context: cache affinity, continuation.
    pub context: &'a ModelPreparationContext,
    /// The wire model id.
    pub model: &'a str,
    /// The configured output maximum.
    pub max_output: NonZeroU32,
    /// Non-secret account identity values under provider-owned keys.
    pub wire_identity: &'a BTreeMap<String, String>,
    /// The gateway routing members the route adds to every body.
    pub routing: Option<&'a Routing>,
}

/// Gateway routing members a route adds to every request body: `OpenRouter`'s
/// `provider` preferences and the plugins it turns off. They only steer
/// routing, so replaying them costs nothing beyond inference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Routing {
    /// The `provider` member.
    pub provider: RouterPreferences,
    /// Plugin ids written as `plugins: [{"id": ..., "enabled": false}]`;
    /// empty writes no `plugins` member.
    pub disabled_plugins: &'static [&'static str],
}

impl Routing {
    /// The `plugins` member, when the route turns any plugin off.
    pub(crate) fn plugins(&self) -> Option<Vec<DisabledPlugin>> {
        (!self.disabled_plugins.is_empty()).then(|| {
            self.disabled_plugins
                .iter()
                .map(|&id| DisabledPlugin { id, enabled: false })
                .collect()
        })
    }
}

/// `OpenRouter` routing preferences, written in their wire order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct RouterPreferences {
    /// Whether the gateway may fall back to another provider.
    pub allow_fallbacks: bool,
    /// Whether every provider must accept every request parameter.
    pub require_parameters: bool,
    /// The provider data-collection policy, such as `deny`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_collection: Option<&'static str>,
    /// Whether only zero-data-retention providers may serve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zdr: Option<bool>,
}

/// One entry of the `plugins` member.
#[derive(Serialize)]
pub(crate) struct DisabledPlugin {
    id: &'static str,
    enabled: bool,
}

/// One lowered request, sealed: dispatch never rebuilds it between physical
/// attempts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lowered {
    /// The exact body bytes.
    pub body: Vec<u8>,
    /// What replaying these exact bytes can cost.
    pub replay_safety: ReplaySafety,
    /// The output maximum the body enforces; `None` when it carries no
    /// output field.
    pub output_limit: Option<NonZeroU32>,
    /// The provider cache facility the body uses.
    pub cache_use: PreparedCacheUse,
    /// Images the body carries.
    pub image_count: u32,
}

/// What a decoder reads besides the stream.
#[derive(Clone, Copy, Debug)]
pub struct DecodeCx<'a> {
    /// The route's flags for this codec.
    pub compat: &'a Compat,
    /// The persisted protocol id replay envelopes carry.
    pub protocol: &'a str,
    /// The wire model id the request named.
    pub model: &'a str,
    /// The account binding replay envelopes are scoped to, when the route
    /// has an account.
    pub account: Option<Digest>,
    /// The output maximum the request enforced.
    pub output_limit: Option<NonZeroU32>,
}

/// Decodes one response stream. Deltas are observations; only
/// [`StreamDecoder::finish`] decides the result.
pub trait StreamDecoder: Send {
    /// Decodes one framed SSE message into zero or more events.
    ///
    /// # Errors
    /// Fails on a malformed frame or a provider error event.
    fn push(&mut self, frame: SseMessage, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError>;

    /// The single authoritative aggregate, after the stream ends.
    ///
    /// # Errors
    /// Fails when the stream ended without its terminal event.
    fn finish(self: Box<Self>) -> Result<ModelResponse, DecodeError>;

    /// What the last pushed frame showed of the stream's progress, for the
    /// dispatch loop's stall bound and activity events; `None` for a grammar
    /// neither covers.
    fn progress(&self) -> Option<Progress> {
        None
    }
}

/// What one frame shows of a stream's progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Progress {
    /// A keepalive, or an event the decoder does not know.
    Keepalive,
    /// A known event that leaves the stall bound as it was.
    Event,
    /// Answer text or a refusal streams; the stall bound runs.
    Answer,
    /// Tool input streams, projected or not; the stall bound runs.
    ToolInput,
    /// Another output item started, such as reasoning; the bound pauses.
    OtherItem,
}

/// Why lowering refused a plan. Never carries request content.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct LowerError {
    kind: ModelPreparationErrorKind,
    message: SafeDiagnostic,
}

impl LowerError {
    /// A refusal of `kind`.
    #[must_use]
    pub fn new(kind: ModelPreparationErrorKind, message: impl AsRef<str>) -> Self {
        Self {
            kind,
            message: SafeDiagnostic::new(message),
        }
    }

    /// The plan is invalid for this route.
    #[must_use]
    pub fn invalid(message: impl AsRef<str>) -> Self {
        Self::new(ModelPreparationErrorKind::InvalidRequest, message)
    }

    /// The route lacks a capability the plan needs.
    #[must_use]
    pub fn unsupported(message: impl AsRef<str>) -> Self {
        Self::new(ModelPreparationErrorKind::UnsupportedCapability, message)
    }

    /// The refusal's kind.
    #[must_use]
    pub const fn kind(&self) -> ModelPreparationErrorKind {
        self.kind
    }
}

impl From<LowerError> for ModelPreparationError {
    fn from(error: LowerError) -> Self {
        Self::rejected(error.kind, error.message.as_str())
    }
}

/// Why decoding failed, as the model error the call ends with.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{error}")]
pub struct DecodeError {
    error: ModelError,
    in_band: Option<InBand>,
}

/// Which replay rule a typed in-band provider error falls under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InBand {
    /// Overload or rate limit: replayed even after answer output.
    Overloaded,
    /// A server or internal error: replayed only before answer output or a
    /// tool call.
    ServerError,
    /// A Chat upstream deadline (408, 504): replayed at most once per call.
    Deadline,
}

impl DecodeError {
    /// A frame or event broke the grammar.
    #[must_use]
    pub fn invalid_event(message: impl Into<String>) -> Self {
        ModelError::new(ModelErrorKind::InvalidEvent, message).into()
    }

    /// The stream ended before its terminal event.
    #[must_use]
    pub fn incomplete() -> Self {
        ModelError::incomplete().into()
    }

    /// A typed in-band provider error under `class`'s replay rule.
    #[must_use]
    pub const fn in_band(error: ModelError, class: Option<InBand>) -> Self {
        Self {
            error,
            in_band: class,
        }
    }

    /// The in-band replay rule, when the provider named one.
    #[must_use]
    pub const fn in_band_class(&self) -> Option<InBand> {
        self.in_band
    }

    /// The model error.
    #[must_use]
    pub fn into_model_error(self) -> ModelError {
        self.error
    }
}

impl From<ModelError> for DecodeError {
    fn from(error: ModelError) -> Self {
        Self {
            error,
            in_band: None,
        }
    }
}

/// What a provider error body says, redacted.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProviderErrorFacts {
    /// The provider's error type or code, such as `overloaded_error`.
    pub code: Option<String>,
    /// The provider's message.
    pub message: Option<SafeDiagnostic>,
    /// The body reports input beyond the model's context window.
    pub context_overflow: bool,
}

impl ProviderErrorFacts {
    /// Reads the common `{"error": {"type"|"code", "message"}}` shape, which
    /// all three grammars use. Anything else yields no facts.
    #[must_use]
    pub fn from_error_body(body: &[u8]) -> Self {
        let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(body) else {
            return Self::default();
        };
        let Some(Value::Object(error)) = root.get("error") else {
            return Self::default();
        };
        let code = ["code", "type"]
            .iter()
            .filter_map(|key| error.get(*key).and_then(Value::as_str))
            .find(|code| is_error_code(code))
            .map(str::to_owned);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(SafeDiagnostic::new);
        Self {
            code,
            message,
            context_overflow: false,
        }
    }
}

/// A provider error code is short printable ASCII; anything else is not
/// carried, so a body cannot smuggle content through the code.
fn is_error_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// Serializes a request body.
///
/// # Errors
/// Fails only when `value` cannot be represented as JSON.
pub fn to_body(value: &impl Serialize) -> Result<Vec<u8>, LowerError> {
    serde_json::to_vec(value).map_err(|_| {
        LowerError::new(
            ModelPreparationErrorKind::Projection,
            "the request body could not be serialized",
        )
    })
}

/// What replaying the exact `body` can cost, by a grammar's allowlist: it is
/// an object, every member is in `cost_only`, every tool passes `client_tool`
/// and every plugin is disabled. Anything else, including a member or tool
/// type nobody classified, is a server effect.
#[cfg(any(feature = "messages", feature = "chat-completions"))]
pub(crate) fn replay_safety(
    body: &[u8],
    cost_only: &[&str],
    client_tool: fn(&Value) -> bool,
) -> ReplaySafety {
    let Ok(members) = serde_json::from_slice::<Map<String, Value>>(body) else {
        return ReplaySafety::ServerEffect;
    };
    let pure = members.iter().all(|(name, value)| match name.as_str() {
        "tools" => value
            .as_array()
            .is_some_and(|tools| tools.iter().all(client_tool)),
        "plugins" => value.as_array().is_some_and(|plugins| {
            plugins
                .iter()
                .all(|plugin| plugin.get("enabled") == Some(&Value::Bool(false)))
        }),
        name => cost_only.contains(&name),
    });
    if pure {
        ReplaySafety::CostOnly
    } else {
        ReplaySafety::ServerEffect
    }
}

/// One finished streamed tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssembledToolCall {
    /// The provider's call id.
    pub id: String,
    /// The tool name.
    pub name: String,
    /// The raw input: JSON arguments, or a custom tool's text.
    pub input: String,
}

impl AssembledToolCall {
    /// The input as a JSON object; empty input is `{}`.
    ///
    /// # Errors
    /// Fails when the input is not a JSON object.
    pub fn arguments(&self) -> Result<Map<String, Value>, DecodeError> {
        if self.input.trim().is_empty() {
            return Ok(Map::new());
        }
        match serde_json::from_str(&self.input) {
            Ok(Value::Object(object)) => Ok(object),
            _ => Err(DecodeError::invalid_event(
                "tool call arguments are not a JSON object",
            )),
        }
    }
}

/// Streamed tool calls keyed by the grammar's index (Messages content block,
/// Responses output index, Chat `tool_calls[].index`).
#[derive(Clone, Debug, Default)]
pub struct ToolCallAssembler {
    open: BTreeMap<u64, AssembledToolCall>,
}

impl ToolCallAssembler {
    /// Opens the call at `index`.
    ///
    /// # Errors
    /// Fails when a call is already open at `index`.
    pub fn start(&mut self, index: u64, id: String, name: String) -> Result<(), DecodeError> {
        if self.open.contains_key(&index) {
            return Err(DecodeError::invalid_event(
                "a tool call index was opened twice",
            ));
        }
        self.open.insert(
            index,
            AssembledToolCall {
                id,
                name,
                input: String::new(),
            },
        );
        Ok(())
    }

    /// Appends an input fragment to the call at `index`.
    ///
    /// # Errors
    /// Fails when no call is open at `index`.
    pub fn append(&mut self, index: u64, fragment: &str) -> Result<(), DecodeError> {
        let call = self
            .open
            .get_mut(&index)
            .ok_or_else(|| DecodeError::invalid_event("a tool call delta names no open call"))?;
        call.input.push_str(fragment);
        Ok(())
    }

    /// Whether a call is open at `index`.
    #[must_use]
    pub fn is_open(&self, index: u64) -> bool {
        self.open.contains_key(&index)
    }

    /// Closes the call at `index`.
    ///
    /// # Errors
    /// Fails when no call is open at `index`.
    pub fn finish(&mut self, index: u64) -> Result<AssembledToolCall, DecodeError> {
        self.open
            .remove(&index)
            .ok_or_else(|| DecodeError::invalid_event("a tool call end names no open call"))
    }

    /// Closes every open call, in index order.
    pub fn drain(&mut self) -> Vec<AssembledToolCall> {
        std::mem::take(&mut self.open).into_values().collect()
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
