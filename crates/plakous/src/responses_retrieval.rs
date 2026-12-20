//! The neutral retrieval port over the OpenAI API, Codex, xAI API and
//! SuperGrok side-request executors.

use crate::retrieval_outcome::{HostedRetrieval, Retrieve, error_of};

use plakous_tools::{
    OperationContext, RetrievalError, RetrievalErrorKind, RetrievalKind, RetrievalRequest,
};

use plakous_providers::codec::side::{ResponsesRetrievalQuery, Retrieved};

#[cfg(any(feature = "openai", feature = "codex"))]
use plakous_providers::routes::openai_api::OpenAiRetrieval;
/// Hosted web search for OpenAI.
#[cfg(any(feature = "openai", feature = "codex"))]
pub type OpenAiRetrievalPort = HostedRetrieval<OpenAiRetrieval>;
/// The Codex subscription's executor is the OpenAI API's, so is its port.
#[cfg(feature = "codex")]
pub use OpenAiRetrievalPort as CodexRetrievalPort;

#[cfg(any(feature = "openai", feature = "codex"))]
impl Retrieve for OpenAiRetrieval {
    const KINDS: &'static [RetrievalKind] = &[RetrievalKind::WebSearch];

    async fn run(
        &self,
        request: RetrievalRequest,
        control: OperationContext,
    ) -> Result<Retrieved, RetrievalError> {
        self.retrieve(query(Self::KINDS, request)?, control.cancellation())
            .await
            .map_err(|error| error_of(&error))
    }
}

#[cfg(any(feature = "xai", feature = "grok"))]
use plakous_providers::routes::xai_api::XaiRetrieval;
/// Hosted web and X search for xAI and SuperGrok.
#[cfg(any(feature = "xai", feature = "grok"))]
pub type XaiRetrievalPort = HostedRetrieval<XaiRetrieval>;

#[cfg(any(feature = "xai", feature = "grok"))]
impl Retrieve for XaiRetrieval {
    const KINDS: &'static [RetrievalKind] = &[RetrievalKind::WebSearch, RetrievalKind::PostSearch];

    async fn run(
        &self,
        request: RetrievalRequest,
        control: OperationContext,
    ) -> Result<Retrieved, RetrievalError> {
        self.retrieve(query(Self::KINDS, request)?, control.cancellation())
            .await
            .map_err(|error| error_of(&error))
    }
}

fn query(
    kinds: &[RetrievalKind],
    request: RetrievalRequest,
) -> Result<ResponsesRetrievalQuery, RetrievalError> {
    if !kinds.contains(&request.kind()) {
        return Err(RetrievalError::new(
            RetrievalErrorKind::Unsupported,
            "this route does not serve this retrieval",
        ));
    }
    match request {
        RetrievalRequest::WebSearch {
            query,
            allowed_domains,
            blocked_domains,
            ..
        } => Ok(ResponsesRetrievalQuery::WebSearch {
            query,
            allowed_domains,
            blocked_domains,
        }),
        RetrievalRequest::PostSearch {
            query,
            handles,
            from_date,
            to_date,
        } => Ok(ResponsesRetrievalQuery::PostSearch {
            query,
            handles,
            from_date,
            to_date,
        }),
        RetrievalRequest::PageFetch { .. } => Err(RetrievalError::new(
            RetrievalErrorKind::Unsupported,
            "this route does not fetch pages",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plakous_providers::codec::side::{SideError, SideErrorKind};

    #[test]
    fn requests_and_errors_map_onto_the_side_request() {
        assert_eq!(
            query(
                &[RetrievalKind::PostSearch],
                RetrievalRequest::PostSearch {
                    query: "q".to_owned(),
                    handles: vec!["h".to_owned()],
                    from_date: None,
                    to_date: Some("2026-10-14".to_owned()),
                }
            ),
            Ok(ResponsesRetrievalQuery::PostSearch {
                query: "q".to_owned(),
                handles: vec!["h".to_owned()],
                from_date: None,
                to_date: Some("2026-10-14".to_owned()),
            })
        );
        let fetch = RetrievalRequest::PageFetch {
            url: "https://example.com/".to_owned(),
            prompt: None,
        };
        assert_eq!(
            query(&[RetrievalKind::PageFetch], fetch.clone()).map_err(|error| error.kind()),
            Err(RetrievalErrorKind::Unsupported)
        );
        let refused = query(&[RetrievalKind::WebSearch], fetch);
        assert_eq!(
            refused.map_err(|error| error.kind()),
            Err(RetrievalErrorKind::Unsupported)
        );
        let mapped = error_of(&SideError::new(
            SideErrorKind::Unauthorized,
            "side request authority is not current",
        ));
        assert_eq!(mapped.kind(), RetrievalErrorKind::Unauthorized);
        assert_eq!(mapped.message(), "side request authority is not current");
    }
}
