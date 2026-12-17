//! Translate the facade's shared Responses port data at the codec boundary.
use crate::codec::side::{self, Hosted, Query, SideRoute};
pub use crate::codec::side::{
    ImageFlavor, ImageRequest, ImageSource, lowest_effort as lowest_responses_effort,
};
pub use crate::families::responses::{
    ResponsesImageFlavor, ResponsesImageRequest, ResponsesImageSource, ResponsesRetrievalError,
    ResponsesRetrievalErrorKind, ResponsesRetrievalOutcome, ResponsesRetrievalQuery,
    ResponsesRetrievalSource, ResponsesRetrievalUsage,
};
use plakous_model::CancellationToken;
use std::sync::Arc;

pub struct OpenAiRetrieval {
    pub(crate) route: Arc<SideRoute>,
    pub(crate) model: String,
    pub(crate) effort: Option<&'static str>,
    pub(crate) codex: bool,
}

fn error(e: &side::SideError) -> ResponsesRetrievalError {
    use ResponsesRetrievalErrorKind as R;
    use side::SideErrorKind as S;
    let kind = match e.kind {
        S::InvalidRequest => R::InvalidRequest,
        S::Unauthorized => R::Unauthorized,
        S::Rejected => R::Rejected,
        S::Unavailable => R::Unavailable,
        S::InvalidResponse => R::InvalidResponse,
        S::Cancelled => R::Cancelled,
    };
    let mut result =
        ResponsesRetrievalError::new(kind, e.message.as_str()).with_physical_requests(e.physical);
    if let Some(status) = e.status {
        result = result.with_status(status);
    }
    result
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
            return Err(ResponsesRetrievalError::invalid_request(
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
        let result = self
            .route
            .retrieve(&request, cancellation)
            .await
            .map_err(|e| error(&e))?;
        Ok(ResponsesRetrievalOutcome {
            text: result.text,
            sources: result
                .sources
                .into_iter()
                .map(|s| ResponsesRetrievalSource {
                    url: s.url,
                    title: s.title,
                })
                .collect(),
            usage: ResponsesRetrievalUsage {
                input_tokens: result.usage.input_tokens,
                output_tokens: result.usage.output_tokens,
                hosted_requests: result.usage.hosted_requests,
            },
            exchanges: result.exchanges,
        })
    }
}

pub struct OpenAiImages(pub(crate) Arc<SideRoute>);
impl OpenAiImages {
    pub async fn generate(
        &self,
        request: &ImageRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, ResponsesRetrievalError> {
        self.0
            .image(request, cancellation)
            .await
            .map_err(|e| error(&e))
    }
}
