//! Responses wire grammar. The route cutover supplies one codec per logical
//! call: the decoder needs the admitted tools and plan identity, neither of
//! which is on the wire or in `DecodeCx`.

use std::sync::Arc;

use plakous_model::{ModelProviderRequestId, ResolvedModelDescriptor, ValidatedRequestPlan};

use super::{
    DecodeCx, DecodeError, DecoderFactory, LowerCx, LowerError, Lowered, ProviderErrorFacts,
    StreamDecoder, WireCodec,
};
use crate::registry::{Api, Compat};

pub mod compat;
mod limits;
pub use limits::{ResponsesStreamLimitError, ResponsesStreamLimits};
#[cfg(any(feature = "openai", feature = "xai", feature = "openrouter"))]
pub(crate) mod configuration;
#[cfg(any(feature = "openai", feature = "xai", feature = "openrouter"))]
pub use configuration::ResponsesProviderConfigurationError;
mod lower;
mod replay;
pub(crate) mod stream;

/// Static wire-codec entry point for the Responses grammar.
pub struct ResponsesCodec;

struct Unbound;

impl StreamDecoder for Unbound {
    fn push(
        &mut self,
        _: crate::transport::SseMessage,
        _: &mut Vec<plakous_model::ModelEvent>,
    ) -> Result<(), DecodeError> {
        Err(DecodeError::invalid_event(
            "the Responses decoder was started without its call binding",
        ))
    }

    fn finish(self: Box<Self>) -> Result<plakous_model::ModelResponse, DecodeError> {
        Err(DecodeError::invalid_event(
            "the Responses decoder was started without its call binding",
        ))
    }
}

impl WireCodec for ResponsesCodec {
    fn api(&self) -> Api {
        Api::Responses
    }

    fn lower(&self, plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<Lowered, LowerError> {
        Responses::new(plan, cx.descriptor).lower(plan, cx)
    }

    fn lower_with_decoder(
        &self,
        plan: &ValidatedRequestPlan,
        cx: &LowerCx<'_>,
    ) -> Result<(Lowered, Option<DecoderFactory>), LowerError> {
        let bound = Responses::new(plan, cx.descriptor);
        let lowered = bound.lower(plan, cx)?;
        let factory: DecoderFactory = Arc::new(move |dcx, request_id| {
            let reports = matches!(dcx.compat, Compat::Responses(c) if c.request_id);
            let codec = match request_id {
                Some(id) if reports => bound.clone().with_request_id(id),
                _ => bound.clone(),
            };
            codec.decoder(dcx)
        });
        Ok((lowered, Some(factory)))
    }

    fn decoder(&self, _cx: &DecodeCx<'_>) -> Box<dyn StreamDecoder> {
        Box::new(Unbound)
    }

    fn provider_error(&self, status: u16, body: &[u8]) -> ProviderErrorFacts {
        compat::provider_error(status, body)
    }
}

#[derive(Clone)]
pub(crate) struct Responses {
    plan: ValidatedRequestPlan,
    descriptor: ResolvedModelDescriptor,
    request_id: Option<ModelProviderRequestId>,
}

impl Responses {
    pub(crate) fn new(plan: &ValidatedRequestPlan, descriptor: &ResolvedModelDescriptor) -> Self {
        Self {
            plan: plan.clone(),
            descriptor: descriptor.clone(),
            request_id: None,
        }
    }

    /// The physical response's request id, when supplied by the transport.
    pub(crate) fn with_request_id(mut self, id: ModelProviderRequestId) -> Self {
        self.request_id = Some(id);
        self
    }
}

impl WireCodec for Responses {
    fn api(&self) -> Api {
        Api::Responses
    }

    fn lower(&self, plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<Lowered, LowerError> {
        let Compat::Responses(flags) = cx.compat else {
            return Err(LowerError::invalid(
                "expected Responses compatibility flags",
            ));
        };
        if self.plan.digest() != plan.digest()
            || self.descriptor != *cx.descriptor
            || cx.descriptor.validate_plan_binding(plan).is_err()
            || cx.model != cx.descriptor.requested_model().as_str()
        {
            return Err(LowerError::invalid("Responses plan or target changed"));
        }
        lower::request(plan.request(), cx, *flags)
    }

    fn decoder(&self, cx: &DecodeCx<'_>) -> Box<dyn StreamDecoder> {
        Box::new(stream::Decoder::new(self.clone(), cx))
    }

    fn provider_error(&self, status: u16, body: &[u8]) -> ProviderErrorFacts {
        compat::provider_error(status, body)
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert fixture values"
)]
mod tests;
