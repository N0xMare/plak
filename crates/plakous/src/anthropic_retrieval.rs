//! The neutral retrieval port over the Anthropic API and Claude OAuth
//! side-request executor.

use crate::retrieval_outcome::{HostedRetrieval, Retrieve, error_of};

use plakous_providers::codec::side::{Query as RetrievalQuery, Retrieved};
use plakous_providers::routes::anthropic_api::AnthropicRetrieval;
use plakous_tools::{
    OperationContext, RetrievalError, RetrievalErrorKind, RetrievalKind, RetrievalRequest,
};

/// Hosted web search and page fetch for Anthropic and Claude.
pub type AnthropicRetrievalPort = HostedRetrieval<AnthropicRetrieval>;

impl Retrieve for AnthropicRetrieval {
    const KINDS: &'static [RetrievalKind] = &[RetrievalKind::WebSearch, RetrievalKind::PageFetch];

    async fn run(
        &self,
        request: RetrievalRequest,
        control: OperationContext,
    ) -> Result<Retrieved, RetrievalError> {
        self.retrieve(query(request)?, control.cancellation())
            .await
            .map_err(|error| error_of(&error))
    }
}

fn query(request: RetrievalRequest) -> Result<RetrievalQuery, RetrievalError> {
    match request {
        RetrievalRequest::WebSearch {
            query,
            allowed_domains,
            blocked_domains,
            max_uses,
        } => Ok(RetrievalQuery::WebSearch {
            query,
            allowed_domains,
            blocked_domains,
            max_uses,
        }),
        RetrievalRequest::PageFetch { url, prompt } => {
            Ok(RetrievalQuery::PageFetch { url, prompt })
        }
        RetrievalRequest::PostSearch { .. } => Err(RetrievalError::new(
            RetrievalErrorKind::Unsupported,
            "this route does not search posts",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_map_onto_the_side_request() {
        assert_eq!(
            query(RetrievalRequest::PageFetch {
                url: "https://example.com/".to_owned(),
                prompt: None,
            }),
            Ok(RetrievalQuery::PageFetch {
                url: "https://example.com/".to_owned(),
                prompt: None,
            })
        );
        let refused = query(RetrievalRequest::PostSearch {
            query: "q".to_owned(),
            handles: Vec::new(),
            from_date: None,
            to_date: None,
        });
        assert_eq!(
            refused.map_err(|error| error.kind()),
            Err(RetrievalErrorKind::Unsupported)
        );
    }
}
