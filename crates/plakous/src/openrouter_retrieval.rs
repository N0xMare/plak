//! The neutral retrieval port over the OpenRouter side-request executor.

use crate::retrieval_outcome::{HostedRetrieval, Retrieve, error_of};

use plakous_providers::routes::openrouter::OpenRouterRetrieval;
use plakous_tools::{
    OperationContext, RetrievalError, RetrievalErrorKind, RetrievalKind, RetrievalRequest,
};

/// Hosted web search for OpenRouter.
pub type OpenRouterRetrievalPort = HostedRetrieval<OpenRouterRetrieval>;

impl Retrieve for OpenRouterRetrieval {
    const KINDS: &'static [RetrievalKind] = &[RetrievalKind::WebSearch];

    async fn run(
        &self,
        request: RetrievalRequest,
        control: OperationContext,
    ) -> Result<plakous_providers::codec::side::Retrieved, RetrievalError> {
        let RetrievalRequest::WebSearch {
            query,
            allowed_domains,
            blocked_domains,
            ..
        } = request
        else {
            return Err(RetrievalError::new(
                RetrievalErrorKind::Unsupported,
                "this route only searches the web",
            ));
        };
        let request = self.request(&query, allowed_domains, blocked_domains);
        self.retrieve(&request, control.cancellation())
            .await
            .map_err(|error| error_of(&error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retrieval_outcome::outcome;
    use plakous_providers::codec::side::{
        Retrieved, SideError, SideErrorKind as SideKind, SideUsage, Source,
    };

    #[test]
    fn outcomes_and_errors_map_onto_the_neutral_port() {
        let mapped = outcome(Retrieved {
            exchanges: 1,
            text: "answer".to_owned(),
            sources: vec![Source {
                url: "https://example.com/".to_owned(),
                title: None,
            }],
            usage: SideUsage {
                input_tokens: 3,
                output_tokens: 2,
                hosted_requests: 1,
            },
        });
        assert_eq!(mapped.text, "answer");
        assert_eq!(mapped.sources[0].url, "https://example.com/");
        assert_eq!(mapped.usage.hosted_requests, 1);
        let refused = error_of(&SideError::new(
            SideKind::Rejected,
            "the provider refused the side request (HTTP 400)",
        ));
        assert_eq!(refused.kind(), RetrievalErrorKind::Rejected);
        assert_eq!(
            refused.message(),
            "the provider refused the side request (HTTP 400)"
        );
    }
}
