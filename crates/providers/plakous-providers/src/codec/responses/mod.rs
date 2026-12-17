//! Responses wire grammar. The route cutover supplies one codec per logical
//! call: the decoder needs the admitted tools and plan identity, neither of
//! which is on the wire or in `DecodeCx`.

#![allow(
    dead_code,
    reason = "Wave 2 adds the codec before the Wave 3 route cutover"
)]

use plakous_model::{ModelProviderRequestId, ResolvedModelDescriptor, ValidatedRequestPlan};

use super::{DecodeCx, LowerCx, LowerError, Lowered, ProviderErrorFacts, StreamDecoder, WireCodec};
use crate::registry::{Api, Compat};

pub(crate) mod compat;
mod lower;
mod replay;
pub(crate) mod stream;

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
