//! The neutral retrieval port over the Anthropic API and Claude OAuth
//! side-request executor.

use std::sync::Arc;

use plakous_providers::anthropic::{
    AnthropicRetrieval, RetrievalQuery, Retrieved, SideError, SideErrorKind,
};
use plakous_tools::{
    OperationContext, RetrievalError, RetrievalErrorKind, RetrievalFuture, RetrievalKind,
    RetrievalOutcome, RetrievalPort, RetrievalRequest, RetrievalSource, RetrievalUsage,
};

const KINDS: [RetrievalKind; 2] = [RetrievalKind::WebSearch, RetrievalKind::PageFetch];

/// One session's Anthropic or Claude hosted web search and page fetch as a
/// [`RetrievalPort`].
pub struct AnthropicRetrievalPort(Arc<AnthropicRetrieval>);

impl AnthropicRetrievalPort {
    /// Wraps the session's side-request executor.
    #[must_use]
    pub fn new(retrieval: AnthropicRetrieval) -> Self {
        Self(Arc::new(retrieval))
    }
}

impl RetrievalPort for AnthropicRetrievalPort {
    fn kinds(&self) -> &[RetrievalKind] {
        &KINDS
    }

    fn retrieve(&self, request: RetrievalRequest, control: OperationContext) -> RetrievalFuture {
        let retrieval = Arc::clone(&self.0);
        Box::pin(async move {
            let query = query(request)?;
            retrieval
                .retrieve(query, control.cancellation())
                .await
                .map(outcome)
                .map_err(|error| error_of(&error))
        })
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

fn outcome(value: Retrieved) -> RetrievalOutcome {
    RetrievalOutcome {
        text: value.text,
        sources: value
            .sources
            .into_iter()
            .map(|source| RetrievalSource {
                url: source.url,
                title: source.title,
            })
            .collect(),
        usage: RetrievalUsage {
            input_tokens: value.usage.input_tokens,
            output_tokens: value.usage.output_tokens,
            hosted_requests: value.usage.hosted_requests,
        },
    }
}

fn error_of(error: &SideError) -> RetrievalError {
    let kind = match error.kind {
        SideErrorKind::InvalidRequest => RetrievalErrorKind::InvalidRequest,
        SideErrorKind::Unauthorized => RetrievalErrorKind::Unauthorized,
        SideErrorKind::Rejected => RetrievalErrorKind::Rejected,
        SideErrorKind::Cancelled => RetrievalErrorKind::Cancelled,
        SideErrorKind::InvalidResponse => RetrievalErrorKind::InvalidResponse,
        SideErrorKind::Unavailable => RetrievalErrorKind::Unavailable,
    };
    RetrievalError::new(kind, error.message.to_string())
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
