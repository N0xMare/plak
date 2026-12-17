//! Hosted web and X search, and image generation, on an xAI route's own
//! `codec::side` requests. The xAI API and `SuperGrok` share them.

use std::sync::Arc;

use plakous_model::CancellationToken;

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

/// The xAI image model.
pub const XAI_IMAGE_MODEL: &str = "grok-imagine-image-2.0";

/// One session's hosted web and X search on its route, login or key, model
/// and client.
pub struct XaiRetrieval {
    pub(crate) route: Arc<SideRoute>,
    pub(crate) model: String,
    pub(crate) effort: Option<&'static str>,
}

impl XaiRetrieval {
    /// Runs one web or X search.
    ///
    /// # Errors
    /// Returns the side request's failure.
    pub async fn retrieve(
        &self,
        query: ResponsesRetrievalQuery,
        cancellation: &CancellationToken,
    ) -> Result<ResponsesRetrievalOutcome, ResponsesRetrievalError> {
        let query = match query {
            ResponsesRetrievalQuery::WebSearch {
                query,
                allowed_domains,
                blocked_domains,
            } => Query::WebSearch {
                query,
                allowed_domains,
                blocked_domains,
                max_uses: 1,
            },
            ResponsesRetrievalQuery::PostSearch {
                query,
                handles,
                from_date,
                to_date,
            } => Query::PostSearch {
                query,
                handles,
                from_date,
                to_date,
            },
        };
        let request = side::RetrievalRequest {
            model: self.model.clone(),
            hosted: Hosted::Xai(self.effort),
            query,
        };
        self.route.retrieve(&request, cancellation).await
    }
}

/// One session's image generation on its route, login or key and client.
pub struct XaiImages(pub(crate) Arc<SideRoute>);

impl XaiImages {
    /// Generates or edits one image.
    ///
    /// # Errors
    /// Returns the side request's failure.
    pub async fn generate(
        &self,
        request: &ImageRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, ResponsesRetrievalError> {
        self.0.image(request, cancellation).await
    }
}
