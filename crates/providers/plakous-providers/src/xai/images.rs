//! Image generation and editing on the xAI API and SuperGrok routes.
//!
//! [`XaiImages`] sends one `/v1/images/*` request per call on the session's
//! own executor: the same route, key grant or OAuth login, and client. Before
//! every physical request it revalidates admission exactly as before a model
//! round; it never falls back to another route or account.

use std::fmt;
use std::sync::Arc;

use crate::families::responses::{
    RESPONSES_IMAGE_EXCHANGE_TIMEOUT, ResponsesImageAuthorization, ResponsesImageEndpoint,
    ResponsesImageFlavor, ResponsesImageRequest, ResponsesImageTransport, ResponsesRetrievalError,
    ResponsesRetrievalErrorKind, ResponsesRetrievalLimits, run_responses_image,
};
use plakous_model::CancellationToken;

#[cfg(feature = "xai-native-auth")]
use crate::families::responses::ResponsesRetrievalDispatch;
#[cfg(feature = "xai-native-auth")]
use crate::xai::XaiLanguageModel;
use crate::xai::XaiPlatformModel;
use crate::xai::retrieval::ContractRefusal;

/// The image model the xAI API route generates with.
pub const XAI_IMAGE_MODEL: &str = "grok-imagine-image-2.0";
/// The xAI API generation path.
pub const XAI_IMAGE_GENERATIONS_PATH: &str = "/v1/images/generations";
/// The xAI API edit path.
pub const XAI_IMAGE_EDITS_PATH: &str = "/v1/images/edits";
enum Executor {
    Api(Arc<XaiPlatformModel>),
    #[cfg(feature = "xai-native-auth")]
    SuperGrok(Arc<XaiLanguageModel>),
}

/// One session's image generation on the xAI API or SuperGrok route.
pub struct XaiImages {
    executor: Executor,
    contract_refusal: ContractRefusal,
    limits: ResponsesRetrievalLimits,
}

impl XaiImages {
    const fn with_executor(executor: Executor, contract_refusal: ContractRefusal) -> Self {
        Self {
            executor,
            contract_refusal,
            limits: ResponsesRetrievalLimits {
                exchange_timeout: RESPONSES_IMAGE_EXCHANGE_TIMEOUT,
                jitter: None,
            },
        }
    }

    pub(in crate::xai) const fn new(model: Arc<XaiPlatformModel>) -> Self {
        Self::with_executor(
            Executor::Api(model),
            crate::xai::retrieval::no_contract_refusal,
        )
    }

    #[cfg(feature = "xai-native-auth")]
    pub(in crate::xai) const fn supergrok(model: Arc<XaiLanguageModel>) -> Self {
        Self::with_executor(
            Executor::SuperGrok(model),
            crate::xai::native_auth::supergrok_contract_refusal,
        )
    }

    fn client(&self) -> &crate::exchange::family::Client {
        match &self.executor {
            Executor::Api(model) => model.client(),
            #[cfg(feature = "xai-native-auth")]
            Executor::SuperGrok(model) => model.client(),
        }
    }

    /// Replaces the exchange bounds and backoff sample.
    #[must_use]
    pub const fn with_limits(mut self, limits: ResponsesRetrievalLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The exact request for `prompt`.
    #[must_use]
    pub fn request(&self, prompt: impl Into<String>) -> ResponsesImageRequest {
        ResponsesImageRequest::new(XAI_IMAGE_MODEL, ResponsesImageFlavor::Xai, prompt)
    }

    /// Runs one images request and returns the image bytes.
    ///
    /// # Errors
    ///
    /// Returns the request's failure after its bounded retries.
    pub async fn generate(
        &self,
        request: &ResponsesImageRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, ResponsesRetrievalError> {
        run_responses_image(self.client(), self, request, cancellation, self.limits).await
    }
}

impl ResponsesImageTransport for XaiImages {
    fn authorize<'a>(
        &'a self,
        endpoint: ResponsesImageEndpoint,
        body: &'a [u8],
    ) -> ResponsesImageAuthorization<'a> {
        let path = match endpoint {
            ResponsesImageEndpoint::Generations => XAI_IMAGE_GENERATIONS_PATH,
            ResponsesImageEndpoint::Edits => XAI_IMAGE_EDITS_PATH,
        };
        Box::pin(async move {
            let dispatch = match &self.executor {
                Executor::Api(model) => model
                    .side_request_to(path, "application/json", body)
                    .await
                    .map(Into::into),
                #[cfg(feature = "xai-native-auth")]
                Executor::SuperGrok(model) => model
                    .side_request_to(path, "application/json", body)
                    .await
                    .map(|(request, guard)| {
                        ResponsesRetrievalDispatch::new(request).with_guard(guard)
                    }),
            };
            dispatch.map_err(|message| {
                ResponsesRetrievalError::new(
                    ResponsesRetrievalErrorKind::Unauthorized,
                    format!("images request authority is not current: {message}"),
                )
            })
        })
    }

    fn credential_rejected(&self) -> crate::families::responses::ResponsesCredentialRefresh<'_> {
        match &self.executor {
            Executor::Api(_) => Box::pin(std::future::ready(false)),
            #[cfg(feature = "xai-native-auth")]
            Executor::SuperGrok(model) => Box::pin(model.side_request_rejected()),
        }
    }

    fn contract_refusal(&self, status: u16, body: &[u8]) -> Option<String> {
        (self.contract_refusal)(status, body)
    }
}

impl fmt::Debug for XaiImages {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("XaiImages")
            .field(
                "route",
                &match self.executor {
                    Executor::Api(_) => "xai-api",
                    #[cfg(feature = "xai-native-auth")]
                    Executor::SuperGrok(_) => "grok",
                },
            )
            .field("model", &XAI_IMAGE_MODEL)
            .finish_non_exhaustive()
    }
}
