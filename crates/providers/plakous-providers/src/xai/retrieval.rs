//! Hosted web and X search on the xAI API and SuperGrok routes.
//!
//! [`XaiRetrieval`] runs one isolated Responses side request per call on
//! the session's own executor: the same route, key grant or OAuth login,
//! model and client. Before every physical request it revalidates admission
//! exactly as before a model round; it never falls back to another route or
//! account.

use std::fmt;
use std::sync::Arc;

use crate::exchange::family::Client;
#[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
use crate::families::responses::ResponsesRetrievalDispatch;
use crate::families::responses::{
    ResponsesRetrievalAuthorization, ResponsesRetrievalError, ResponsesRetrievalErrorKind,
    ResponsesRetrievalFlavor, ResponsesRetrievalLimits, ResponsesRetrievalOutcome,
    ResponsesRetrievalQuery, ResponsesRetrievalRequest, ResponsesRetrievalTransport,
    run_responses_retrieval,
};
use plakous_model::CancellationToken;

#[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
use crate::xai::XaiLanguageModel;
use crate::xai::XaiPlatformModel;

/// The route's proven contract-refusal remedy for a side-request refusal.
pub(in crate::xai) type ContractRefusal = fn(u16, &[u8]) -> Option<String>;

/// Routes that send no compiled client-version contract claim no refusal.
pub(in crate::xai) fn no_contract_refusal(_: u16, _: &[u8]) -> Option<String> {
    None
}

enum Executor {
    Api(Arc<XaiPlatformModel>),
    #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
    SuperGrok(Arc<XaiLanguageModel>),
}

/// One session's hosted web and X search on the xAI API or SuperGrok route.
pub struct XaiRetrieval {
    executor: Executor,
    contract_refusal: ContractRefusal,
    effort: Option<&'static str>,
    limits: ResponsesRetrievalLimits,
}

impl XaiRetrieval {
    pub(in crate::xai) fn new(model: Arc<XaiPlatformModel>, effort: Option<&'static str>) -> Self {
        Self {
            executor: Executor::Api(model),
            contract_refusal: no_contract_refusal,
            effort,
            limits: ResponsesRetrievalLimits::default(),
        }
    }

    #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
    pub(in crate::xai) fn supergrok(
        model: Arc<XaiLanguageModel>,
        effort: Option<&'static str>,
    ) -> Self {
        Self {
            executor: Executor::SuperGrok(model),
            contract_refusal: crate::xai::native_auth::supergrok_contract_refusal,
            effort,
            limits: ResponsesRetrievalLimits::default(),
        }
    }

    fn client(&self) -> &Client {
        match &self.executor {
            Executor::Api(model) => model.client(),
            #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
            Executor::SuperGrok(model) => model.client(),
        }
    }

    /// Replaces the exchange bounds and backoff sample.
    #[must_use]
    pub const fn with_limits(mut self, limits: ResponsesRetrievalLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The exact side request for `query`.
    #[must_use]
    pub fn request(&self, query: ResponsesRetrievalQuery) -> ResponsesRetrievalRequest {
        let model = match &self.executor {
            Executor::Api(model) => model.requested_model(),
            #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
            Executor::SuperGrok(model) => model.descriptor().requested_model().as_str(),
        };
        ResponsesRetrievalRequest::new(model, ResponsesRetrievalFlavor::Xai, query)
            .with_effort(self.effort)
    }

    /// Runs one side request.
    ///
    /// # Errors
    ///
    /// Returns the side request's failure after its bounded retries.
    pub async fn retrieve(
        &self,
        query: ResponsesRetrievalQuery,
        cancellation: &CancellationToken,
    ) -> Result<ResponsesRetrievalOutcome, ResponsesRetrievalError> {
        let request = self.request(query);
        run_responses_retrieval(self.client(), self, &request, cancellation, self.limits).await
    }
}

impl ResponsesRetrievalTransport for XaiRetrieval {
    fn authorize<'a>(&'a self, body: &'a [u8]) -> ResponsesRetrievalAuthorization<'a> {
        Box::pin(async move {
            let dispatch = match &self.executor {
                Executor::Api(model) => model.side_request(body).await.map(Into::into),
                #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
                Executor::SuperGrok(model) => {
                    model.side_request(body).await.map(|(request, guard)| {
                        ResponsesRetrievalDispatch::new(request).with_guard(guard)
                    })
                }
            };
            dispatch.map_err(|message| {
                ResponsesRetrievalError::new(
                    ResponsesRetrievalErrorKind::Unauthorized,
                    format!("side request authority is not current: {message}"),
                )
            })
        })
    }

    fn credential_rejected(&self) -> crate::families::responses::ResponsesCredentialRefresh<'_> {
        match &self.executor {
            Executor::Api(_) => Box::pin(std::future::ready(false)),
            #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
            Executor::SuperGrok(model) => Box::pin(model.side_request_rejected()),
        }
    }

    fn contract_refusal(&self, status: u16, body: &[u8]) -> Option<String> {
        (self.contract_refusal)(status, body)
    }
}

impl fmt::Debug for XaiRetrieval {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("XaiRetrieval")
            .field(
                "route",
                &match self.executor {
                    Executor::Api(_) => "xai-api",
                    #[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
                    Executor::SuperGrok(_) => "grok",
                },
            )
            .field("effort", &self.effort)
            .finish_non_exhaustive()
    }
}
