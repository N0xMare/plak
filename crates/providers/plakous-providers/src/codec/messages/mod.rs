//! Anthropic Messages: the codec the Anthropic API, Claude OAuth and
//! `OpenRouter` Messages routes share.
//!
//! [`prepare`] lowers a plan to sealed bytes and returns the [`Binding`] the
//! call's decoder needs: the plan digest, the facts every replay envelope is
//! bound to, and lowering diagnostics. [`stream::MessagesDecoder`] reads one
//! attempt's stream. Route differences are [`Dialect`] plus the route's
//! `MessagesCompat` flags.

use std::collections::BTreeMap;

use plakous_model::{
    DataClassification, Digest, EffectiveProviderConfigurationId, ModelDiagnostic, ModelErrorKind,
    ModelId, ProtocolId, ReplayEnvelope, ReplayKindId, ReplayScope,
    SelectedProviderConfigurationId, SemanticJsonV1, ToolExecutionOwner, ToolName,
    ValidatedRequestPlan,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use super::{
    DecodeCx, DecodeError, LowerCx, LowerError, Lowered, ProviderErrorFacts, StreamDecoder,
    WireCodec,
};
use crate::registry::Api;
use crate::transport::SseMessage;

mod compat;
#[cfg(feature = "anthropic")]
pub(crate) mod configuration;
mod lower;
pub(crate) mod stream;

pub use compat::{ANTHROPIC, Dialect};
pub(crate) use lower::prepare;
pub use stream::MessagesDecoder;

/// The Messages codec.
pub static CODEC: MessagesCodec = MessagesCodec;

/// Opaque replay kind of a thinking signature. Persisted.
const SIGNATURE_REPLAY_KIND: &str = "messages.thinking_signature";
/// Opaque replay kind of a redacted thinking block. Persisted.
const REDACTED_REPLAY_KIND: &str = "messages.redacted_thinking";
/// Opaque replay kind of a native block kept byte for byte. Persisted.
const NATIVE_REPLAY_KIND: &str = "messages.native_block";
/// Opaque marker for a response whose only content was skipped. Persisted.
const SKIPPED_BLOCKS_REPLAY_KIND: &str = "messages.skipped_blocks";
/// Schema revision of every Messages replay envelope. Persisted.
const REPLAY_SCHEMA_REVISION: u32 = 4;
/// Error bodies above this size are not parsed.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// The Messages wire codec.
#[derive(Debug)]
pub struct MessagesCodec;

impl WireCodec for MessagesCodec {
    fn api(&self) -> Api {
        Api::Messages
    }

    fn lower(&self, plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<Lowered, LowerError> {
        prepare(plan, cx).map(|(lowered, _)| lowered)
    }

    fn lower_with_decoder(
        &self,
        plan: &ValidatedRequestPlan,
        cx: &LowerCx<'_>,
    ) -> Result<(Lowered, Option<super::DecoderFactory>), LowerError> {
        let (lowered, factory, _) = self.lower_for_dispatch(plan, cx)?;
        Ok((lowered, factory))
    }

    fn lower_for_dispatch(
        &self,
        plan: &ValidatedRequestPlan,
        cx: &LowerCx<'_>,
    ) -> Result<(Lowered, Option<super::DecoderFactory>, Option<String>), LowerError> {
        let (lowered, binding) = prepare(plan, cx)?;
        let recovery = serde_json::to_string(&binding).ok();
        let factory: super::DecoderFactory = std::sync::Arc::new(move |_dcx, request_id| {
            Box::new(MessagesDecoder::new(
                binding.clone(),
                std::sync::Arc::new(plakous_model::SystemClock),
                std::sync::Arc::new(plakous_model::SystemIdGenerator),
                request_id,
            ))
        });
        Ok((lowered, Some(factory), recovery))
    }

    fn recover_decoder(
        &self,
        state: &str,
        cx: &DecodeCx<'_>,
        descriptor: &plakous_model::ResolvedModelDescriptor,
        request_id: Option<plakous_model::ModelProviderRequestId>,
    ) -> Option<Box<dyn StreamDecoder>> {
        let binding: Binding = serde_json::from_str(state).ok()?;
        if binding.protocol != *descriptor.protocol()
            || binding.requested_model != *descriptor.requested_model()
            || descriptor.semantic_binding_digest().ok() != Some(binding.semantic_descriptor)
            || cx.account != Some(binding.account)
        {
            return None;
        }
        Some(Box::new(MessagesDecoder::new(
            binding,
            std::sync::Arc::new(plakous_model::SystemClock),
            std::sync::Arc::new(plakous_model::SystemIdGenerator),
            request_id,
        )))
    }

    /// `DecodeCx` carries neither the plan digest nor the replay facts a
    /// Messages response must be bound to, so this decoder refuses; build
    /// [`stream::MessagesDecoder`] from the [`Binding`] [`prepare`] returned.
    fn decoder(&self, _: &DecodeCx<'_>) -> Box<dyn StreamDecoder> {
        Box::new(Unbound)
    }

    fn provider_error(&self, _status: u16, body: &[u8]) -> ProviderErrorFacts {
        if body.len() > MAX_ERROR_BODY_BYTES {
            return ProviderErrorFacts::default();
        }
        let mut facts = ProviderErrorFacts::from_error_body(body);
        facts.context_overflow = facts.code.as_deref() == Some("invalid_request_error")
            && facts.message.as_ref().is_some_and(|message| {
                plakous_model::provider_rejection_is_context_overflow(None, message.as_str())
            });
        facts
    }
}

/// A decoder without the call's binding: it refuses every frame.
struct Unbound;

impl StreamDecoder for Unbound {
    fn push(
        &mut self,
        _: SseMessage,
        _: &mut Vec<plakous_model::ModelEvent>,
    ) -> Result<(), DecodeError> {
        Err(unbound())
    }

    fn finish(self: Box<Self>) -> Result<plakous_model::ModelResponse, DecodeError> {
        Err(unbound())
    }
}

fn unbound() -> DecodeError {
    DecodeError::invalid_event("the Messages decoder was started without its call binding")
}

/// What one Messages call is bound to: the plan its response answers, the
/// facts every replay envelope carries and is checked against, and the
/// diagnostics lowering produced for the stream to report first.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// The route's grammar extensions.
    pub dialect: Dialect,
    /// The persisted protocol id envelopes carry.
    pub protocol: ProtocolId,
    /// The wire model id.
    pub requested_model: ModelId,
    /// The provider-reported model the descriptor pins, when it pins one.
    pub expected_reported_model: Option<ModelId>,
    /// The descriptor's stable behavior binding.
    pub semantic_descriptor: Digest,
    /// The account replay is scoped to.
    pub account: Digest,
    /// The selected provider configuration.
    pub selected: SelectedProviderConfigurationId,
    /// The effective provider configuration.
    pub effective: EffectiveProviderConfigurationId,
    /// The beta set written into new envelopes. Replay does not compare it:
    /// the codec does not see a route's headers.
    pub beta_header: String,
    /// The request plan the response answers.
    pub plan: Digest,
    /// The runtime owner of each advertised client tool; an absent name is
    /// Plak-local.
    pub owners: BTreeMap<ToolName, ToolExecutionOwner>,
    /// Lowering notices the decoder emits before the response starts.
    pub diagnostics: Vec<ModelDiagnostic>,
}

/// The persisted payload of a Messages replay envelope, revision 4.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BoundPayload {
    requested_model: ModelId,
    actual_model: ModelId,
    semantic_descriptor_binding: Digest,
    account_binding: Digest,
    selected_provider_configuration: SelectedProviderConfigurationId,
    effective_provider_configuration: EffectiveProviderConfigurationId,
    replay_schema_revision: u32,
    api_version: String,
    beta_header: String,
    value: Box<RawValue>,
}

impl Binding {
    /// Binds one opaque value produced by `actual_model` into an envelope.
    ///
    /// Signatures and redacted data must be exact JSON strings; native
    /// blocks and markers must be JSON objects.
    fn bind(
        &self,
        actual_model: &ModelId,
        kind: &'static str,
        value: Box<RawValue>,
    ) -> Result<ReplayEnvelope, DecodeError> {
        let invalid = |message: &str| DecodeError::invalid_event(message);
        if self
            .expected_reported_model
            .as_ref()
            .is_some_and(|expected| expected != actual_model)
        {
            return Err(invalid(
                "opaque replay does not match the exact target binding",
            ));
        }
        let shaped = if matches!(kind, SIGNATURE_REPLAY_KIND | REDACTED_REPLAY_KIND) {
            serde_json::from_str::<String>(value.get()).is_ok()
        } else {
            serde_json::from_str::<Value>(value.get()).is_ok_and(|value| value.is_object())
        };
        if !shaped {
            return Err(invalid("an opaque replay payload has the wrong JSON shape"));
        }
        // History freezing canonicalizes nested replay JSON (JCS); the
        // envelope is built over those same bytes so its digest survives.
        let bound = serde_json::to_value(BoundPayload {
            requested_model: self.requested_model.clone(),
            actual_model: actual_model.clone(),
            semantic_descriptor_binding: self.semantic_descriptor,
            account_binding: self.account,
            selected_provider_configuration: self.selected,
            effective_provider_configuration: self.effective,
            replay_schema_revision: REPLAY_SCHEMA_REVISION,
            api_version: self.dialect.api_version().to_owned(),
            beta_header: self.beta_header.clone(),
            value,
        })
        .map_err(|_| invalid("failed to bind replay"))?;
        let canonical =
            SemanticJsonV1::from_value(bound).map_err(|_| invalid("failed to bind replay"))?;
        let payload = std::str::from_utf8(canonical.canonical_bytes())
            .ok()
            .and_then(|text| RawValue::from_string(text.to_owned()).ok())
            .ok_or_else(|| invalid("failed to bind replay"))?;
        ReplayEnvelope::new(
            self.protocol.clone(),
            None,
            ReplayScope::ExactModel(actual_model.clone()),
            ReplayKindId::new(kind).map_err(|_| invalid("failed to bind replay"))?,
            REPLAY_SCHEMA_REVISION,
            DataClassification::Sensitive,
            payload,
        )
        .map_err(|_| invalid("failed to bind replay"))
    }
}

/// A native block kept byte for byte, with the text block it cites when
/// it is cited text. The block is a string so envelope canonicalization
/// never touches its bytes. Persisted.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeReplay {
    target: Option<u32>,
    block: String,
}

/// Block kinds the Messages profile deliberately excludes.
fn excluded_block(kind: &str) -> bool {
    matches!(
        kind,
        "fallback"
            | "model_fallback"
            | "multimodal"
            | "image"
            | "document"
            | "audio"
            | "video"
            | "structured_output"
            | "server_tools"
    )
}

/// A block that names a tool, call, caller or container: replaying or
/// skipping it could break a server-side tool exchange.
fn protected_tool_block(kind: &str, value: &Value) -> bool {
    kind.contains("tool")
        || value.get("tool_use_id").is_some()
        || value.get("caller").is_some()
        || value.get("container_id").is_some()
}

/// The model error an in-band or HTTP error type maps to.
fn error_kind(code: Option<&str>, message: &str) -> ModelErrorKind {
    match code {
        Some("overloaded_error" | "api_error") => ModelErrorKind::Unavailable,
        Some("rate_limit_error") => ModelErrorKind::RateLimited,
        Some("authentication_error") => ModelErrorKind::Authentication,
        Some("permission_error") => ModelErrorKind::Authorization,
        Some("request_too_large") => ModelErrorKind::ResourceLimit,
        Some("invalid_request_error")
            if plakous_model::provider_rejection_is_context_overflow(None, message) =>
        {
            ModelErrorKind::ContextLimit
        }
        Some("invalid_request_error") => ModelErrorKind::InvalidRequest,
        _ => ModelErrorKind::Protocol,
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
