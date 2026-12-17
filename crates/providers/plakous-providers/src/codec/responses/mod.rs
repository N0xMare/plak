//! Responses wire grammar. The route cutover supplies one codec per logical
//! call: the decoder needs the admitted tools and plan identity, neither of
//! which is on the wire or in `DecodeCx`.

use std::collections::BTreeMap;
use std::sync::Arc;

use plakous_model::{
    Digest, ModelProviderRequestId, ResolvedModelDescriptor, ToolExecutionOwner, ToolInputContract,
    ToolName, ValidatedRequestPlan,
};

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
        let (lowered, factory, _) = self.lower_for_dispatch(plan, cx)?;
        Ok((lowered, factory))
    }

    fn lower_for_dispatch(
        &self,
        plan: &ValidatedRequestPlan,
        cx: &LowerCx<'_>,
    ) -> Result<(Lowered, Option<DecoderFactory>, Option<String>), LowerError> {
        let bound = Responses::new(plan, cx.descriptor);
        let lowered = bound.lower(plan, cx)?;
        let recovery =
            cx.descriptor
                .semantic_binding_digest()
                .ok()
                .and_then(|semantic_descriptor| {
                    serde_json::to_string(&Recovery {
                        binding: bound.binding.clone(),
                        semantic_descriptor,
                        account: cx.context.authority().account_binding(),
                    })
                    .ok()
                });
        let factory: DecoderFactory = Arc::new(move |dcx, request_id| {
            let reports = matches!(dcx.compat, Compat::Responses(c) if c.request_id);
            let codec = match request_id {
                Some(id) if reports => bound.clone().with_request_id(id),
                _ => bound.clone(),
            };
            codec.decoder(dcx)
        });
        Ok((lowered, Some(factory), recovery))
    }

    fn recover_decoder(
        &self,
        state: &str,
        cx: &DecodeCx<'_>,
        descriptor: &ResolvedModelDescriptor,
        request_id: Option<ModelProviderRequestId>,
    ) -> Option<Box<dyn StreamDecoder>> {
        let Recovery {
            binding,
            semantic_descriptor,
            account,
        } = serde_json::from_str(state).ok()?;
        if descriptor.semantic_binding_digest().ok() != Some(semantic_descriptor)
            || cx.account != Some(account)
        {
            return None;
        }
        let reports = matches!(cx.compat, Compat::Responses(c) if c.request_id);
        let mut codec = Responses::recovered(binding, descriptor);
        if let Some(id) = request_id.filter(|_| reports) {
            codec = codec.with_request_id(id);
        }
        Some(codec.decoder(cx))
    }

    fn decoder(&self, _cx: &DecodeCx<'_>) -> Box<dyn StreamDecoder> {
        Box::new(Unbound)
    }

    fn provider_error(&self, status: u16, body: &[u8]) -> ProviderErrorFacts {
        compat::provider_error(status, body)
    }
}

/// A v3 journal decoder's state, bound to the descriptor and account it
/// was lowered for.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    binding: PlanBinding,
    semantic_descriptor: Digest,
    account: Digest,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanBinding {
    pub(super) plan: Digest,
    pub(super) tools: BTreeMap<ToolName, ToolMeta>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolMeta {
    pub(super) custom: bool,
    pub(super) owner: ToolExecutionOwner,
    pub(super) canonical: Option<ToolName>,
}

impl PlanBinding {
    fn from_plan(plan: &ValidatedRequestPlan) -> Self {
        let request = plan.request();
        let mut tools = BTreeMap::new();
        if let Some(projection) = request.tool_projection() {
            for entry in projection.definitions() {
                let exposed = entry.exposed_name().clone();
                tools.insert(
                    exposed.clone(),
                    ToolMeta {
                        custom: entry.presentation().custom_format().is_some(),
                        owner: request.local_tool_owner(&exposed),
                        canonical: Some(entry.canonical_name().clone()),
                    },
                );
            }
        } else {
            for tool in request.tools() {
                let name = tool.definition().name().clone();
                tools.insert(
                    name.clone(),
                    ToolMeta {
                        custom: matches!(tool.definition().input(), ToolInputContract::Utf8(_)),
                        owner: request.local_tool_owner(&name),
                        canonical: None,
                    },
                );
            }
        }
        Self {
            plan: plan.digest(),
            tools,
        }
    }

    pub(super) fn tool_owner(&self, name: &ToolName) -> ToolExecutionOwner {
        self.tools
            .get(name)
            .map_or(ToolExecutionOwner::Local, |meta| meta.owner.clone())
    }
}

#[derive(Clone)]
pub(crate) struct Responses {
    plan: Option<ValidatedRequestPlan>,
    binding: PlanBinding,
    descriptor: ResolvedModelDescriptor,
    request_id: Option<ModelProviderRequestId>,
}

impl Responses {
    pub(crate) fn new(plan: &ValidatedRequestPlan, descriptor: &ResolvedModelDescriptor) -> Self {
        Self {
            plan: Some(plan.clone()),
            binding: PlanBinding::from_plan(plan),
            descriptor: descriptor.clone(),
            request_id: None,
        }
    }

    fn recovered(binding: PlanBinding, descriptor: &ResolvedModelDescriptor) -> Self {
        Self {
            plan: None,
            binding,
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
        if self.binding.plan != plan.digest()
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
