//! Translate the facade's shared Responses port data at the codec boundary.
use crate::codec::side::{self, Hosted, Query, SideRoute};
pub use crate::codec::side::{
    ImageFlavor as ResponsesImageFlavor, ImageRequest as ResponsesImageRequest,
    ImageSource as ResponsesImageSource, ResponsesRetrievalQuery,
    Retrieved as ResponsesRetrievalOutcome, SideError as ResponsesRetrievalError,
    SideErrorKind as ResponsesRetrievalErrorKind, SideUsage as ResponsesRetrievalUsage,
    Source as ResponsesRetrievalSource,
};
pub use crate::codec::side::{
    ImageFlavor, ImageRequest, ImageSource, lowest_effort as lowest_responses_effort,
};
use plakous_model::CancellationToken;
use std::sync::Arc;

pub struct OpenAiRetrieval {
    pub(crate) route: Arc<SideRoute>,
    pub(crate) model: String,
    pub(crate) effort: Option<&'static str>,
    pub(crate) codex: bool,
}

impl OpenAiRetrieval {
    pub async fn retrieve(
        &self,
        query: ResponsesRetrievalQuery,
        cancellation: &CancellationToken,
    ) -> Result<ResponsesRetrievalOutcome, ResponsesRetrievalError> {
        let ResponsesRetrievalQuery::WebSearch {
            query,
            allowed_domains,
            blocked_domains,
        } = query
        else {
            return Err(ResponsesRetrievalError::new(
                ResponsesRetrievalErrorKind::InvalidRequest,
                "only web search is available",
            ));
        };
        let hosted = if self.codex {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| {
                ResponsesRetrievalError::new(
                    ResponsesRetrievalErrorKind::Unavailable,
                    "request identity unavailable",
                )
            })?;
            Hosted::CodexSearch(
                uuid::Builder::from_random_bytes(bytes)
                    .into_uuid()
                    .to_string(),
            )
        } else {
            Hosted::OpenAi(self.effort)
        };
        let request = side::RetrievalRequest {
            model: self.model.clone(),
            hosted,
            query: Query::WebSearch {
                query,
                allowed_domains,
                blocked_domains,
                max_uses: 1,
            },
        };
        self.route.retrieve(&request, cancellation).await
    }
}

pub struct OpenAiImages(pub(crate) Arc<SideRoute>);
impl OpenAiImages {
    pub async fn generate(
        &self,
        request: &ImageRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, ResponsesRetrievalError> {
        self.0.image(request, cancellation).await
    }
}
