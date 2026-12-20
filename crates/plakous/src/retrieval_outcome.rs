//! One normalization from every protocol family's isolated side request.

use std::sync::Arc;

use plakous_providers::codec::side;
use plakous_tools::{
    OperationContext, RetrievalError, RetrievalErrorKind, RetrievalFuture, RetrievalKind,
    RetrievalOutcome, RetrievalPort, RetrievalRequest, RetrievalSource, RetrievalUsage,
};

/// Hosted retrieval bound to a session's side-request executor.
pub struct HostedRetrieval<E>(Arc<E>);

impl<E> HostedRetrieval<E> {
    /// Wraps the session's side-request executor.
    #[must_use]
    pub fn new(executor: E) -> Self {
        Self(Arc::new(executor))
    }
}

pub(crate) trait Retrieve: Send + Sync + 'static {
    const KINDS: &'static [RetrievalKind];

    fn run(
        &self,
        request: RetrievalRequest,
        control: OperationContext,
    ) -> impl Future<Output = Result<side::Retrieved, RetrievalError>> + Send;
}

impl<E: Retrieve> RetrievalPort for HostedRetrieval<E> {
    fn kinds(&self) -> &[RetrievalKind] {
        E::KINDS
    }

    fn retrieve(&self, request: RetrievalRequest, control: OperationContext) -> RetrievalFuture {
        let executor = Arc::clone(&self.0);
        Box::pin(async move { executor.run(request, control).await.map(outcome) })
    }
}

pub(crate) fn outcome(value: side::Retrieved) -> RetrievalOutcome {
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

pub(crate) fn error_of(error: &side::SideError) -> RetrievalError {
    use side::SideErrorKind as Kind;
    let kind = match error.kind() {
        Kind::InvalidRequest => RetrievalErrorKind::InvalidRequest,
        Kind::Unauthorized => RetrievalErrorKind::Unauthorized,
        Kind::Rejected => RetrievalErrorKind::Rejected,
        Kind::Cancelled => RetrievalErrorKind::Cancelled,
        Kind::InvalidResponse => RetrievalErrorKind::InvalidResponse,
        Kind::Unavailable => RetrievalErrorKind::Unavailable,
    };
    RetrievalError::new(kind, error.message())
}
