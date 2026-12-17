//! The Chat Completions codec: `OpenRouter` Chat and compatible endpoints.
//! The stream is read tolerantly (repeated roles, empty deltas, no `[DONE]`,
//! no usage); a missing finish reason is truncation. A decoder needs the
//! plan digest, replay target and an id source, which [`DecodeCx`] lacks:
//! [`ChatScope`] carries them, so [`ChatCodec::stream`] is the real decoder
//! and [`WireCodec::decoder`] refuses at the first frame.

pub mod compat;
mod lower;
mod stream;

use std::sync::Arc;

use plakous_model::{
    Clock, Digest, IdGenerator, ModelEvent, ModelProviderRequestId, ModelResponse, ReasoningPolicy,
    RouteId, SystemClock, SystemIdGenerator, ValidatedRequestPlan,
};

use compat::{Alias, ReplayTarget};

use crate::codec::{
    DecodeCx, DecodeError, LowerCx, LowerError, Lowered, ProviderErrorFacts, StreamDecoder,
    WireCodec,
};
use crate::registry::{Api, ReasoningField};
use crate::transport::SseMessage;

/// The Chat Completions codec.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChatCodec;

/// The one Chat codec.
pub static CHAT: ChatCodec = ChatCodec;

impl ChatCodec {
    /// The scope a decoder for `plan` needs, from its lowering context.
    pub fn scope(plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<ChatScope, LowerError> {
        let flags = compat::chat_flags(cx.compat)?;
        let request = plan.request();
        Ok(ChatScope {
            plan: plan.digest(),
            target: ReplayTarget::of(request, cx),
            route: cx.descriptor.route().clone(),
            reasoning: request.reasoning(),
            alias: Alias::of(flags.reasoning_field),
            exact_details: flags.exact_reasoning_replay,
            visible_reasoning: !matches!(flags.reasoning_field, ReasoningField::None),
            clock: Arc::new(SystemClock),
            ids: Arc::new(SystemIdGenerator),
            request_id: None,
        })
    }

    /// The decoder for one physical attempt of the call `scope` describes.
    #[must_use]
    pub fn stream(cx: &DecodeCx<'_>, scope: ChatScope) -> Box<dyn StreamDecoder> {
        match stream::ChatDecoder::new(cx, scope) {
            Ok(decoder) => Box::new(decoder),
            Err(error) => Box::new(Refused(Some(error))),
        }
    }
}

impl WireCodec for ChatCodec {
    fn api(&self) -> Api {
        Api::Chat
    }

    fn lower(&self, plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<Lowered, LowerError> {
        lower::lower(plan, cx)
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
        let lowered = lower::lower(plan, cx)?;
        let scope = Self::scope(plan, cx)?;
        let recovery = cx
            .descriptor
            .semantic_binding_digest()
            .ok()
            .and_then(|digest| serde_json::to_string(&ChatRecovery::new(&scope, digest)).ok());
        let factory: super::DecoderFactory = Arc::new(move |dcx, request_id| {
            let scoped = match request_id {
                Some(id) => scope.clone().with_request_id(id),
                None => scope.clone(),
            };
            Self::stream(dcx, scoped)
        });
        Ok((lowered, Some(factory), recovery))
    }

    fn recover_decoder(
        &self,
        state: &str,
        cx: &DecodeCx<'_>,
        descriptor: &plakous_model::ResolvedModelDescriptor,
        request_id: Option<ModelProviderRequestId>,
    ) -> Option<Box<dyn StreamDecoder>> {
        let recovered: ChatRecovery = serde_json::from_str(state).ok()?;
        if recovered.route != *descriptor.route()
            || descriptor.semantic_binding_digest().ok() != Some(recovered.semantic_descriptor)
            || cx.account != Some(recovered.target.account_binding)
        {
            return None;
        }
        let mut scope = recovered.into_scope();
        if let Some(id) = request_id {
            scope = scope.with_request_id(id);
        }
        Some(Self::stream(cx, scope))
    }

    fn decoder(&self, _cx: &DecodeCx<'_>) -> Box<dyn StreamDecoder> {
        Box::new(Refused(Some(DecodeError::invalid_event(
            "the Chat decoder needs its call scope",
        ))))
    }

    fn provider_error(&self, status: u16, body: &[u8]) -> ProviderErrorFacts {
        lower::provider_error(status, body)
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct ChatRecovery {
    plan: Digest,
    target: ReplayTarget,
    route: RouteId,
    reasoning: ReasoningPolicy,
    alias: Alias,
    exact_details: bool,
    visible_reasoning: bool,
    semantic_descriptor: Digest,
}

impl ChatRecovery {
    fn new(scope: &ChatScope, semantic_descriptor: Digest) -> Self {
        Self {
            plan: scope.plan,
            target: scope.target.clone(),
            route: scope.route.clone(),
            reasoning: scope.reasoning,
            alias: scope.alias,
            exact_details: scope.exact_details,
            visible_reasoning: scope.visible_reasoning,
            semantic_descriptor,
        }
    }

    fn into_scope(self) -> ChatScope {
        ChatScope {
            plan: self.plan,
            target: self.target,
            route: self.route,
            reasoning: self.reasoning,
            alias: self.alias,
            exact_details: self.exact_details,
            visible_reasoning: self.visible_reasoning,
            clock: Arc::new(SystemClock),
            ids: Arc::new(SystemIdGenerator),
            request_id: None,
        }
    }
}

/// What decoding one call's stream needs beyond [`DecodeCx`].
#[derive(Clone)]
pub struct ChatScope {
    plan: Digest,
    target: ReplayTarget,
    route: RouteId,
    reasoning: ReasoningPolicy,
    alias: Alias,
    exact_details: bool,
    visible_reasoning: bool,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    request_id: Option<ModelProviderRequestId>,
}

impl ChatScope {
    /// Drops visible reasoning deltas (an endpoint without a reasoning field).
    #[must_use]
    pub const fn without_visible_reasoning(mut self) -> Self {
        self.visible_reasoning = false;
        self
    }

    /// The identity sources for entry and call ids.
    #[must_use]
    pub fn with_ids(mut self, clock: Arc<dyn Clock>, ids: Arc<dyn IdGenerator>) -> Self {
        self.clock = clock;
        self.ids = ids;
        self
    }

    /// The response head's request id; otherwise the first chunk's id.
    #[must_use]
    pub fn with_request_id(mut self, request_id: ModelProviderRequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    /// The plan digest the response is bound to.
    #[must_use]
    pub const fn plan(&self) -> Digest {
        self.plan
    }
}

impl std::fmt::Debug for ChatScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("ChatScope");
        debug
            .field("plan", &self.plan)
            .field("target", &self.target);
        debug
            .field("exact_details", &self.exact_details)
            .finish_non_exhaustive()
    }
}

/// A decoder that cannot run: it fails at the first frame, or at the end.
struct Refused(Option<DecodeError>);

impl StreamDecoder for Refused {
    fn push(&mut self, _: SseMessage, _: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let failed = || DecodeError::invalid_event("the Chat decoder already failed");
        Err(self.0.take().unwrap_or_else(failed))
    }

    fn finish(self: Box<Self>) -> Result<ModelResponse, DecodeError> {
        let failed = || DecodeError::invalid_event("the Chat decoder already failed");
        Err(self.0.unwrap_or_else(failed))
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::needless_pass_by_value,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
