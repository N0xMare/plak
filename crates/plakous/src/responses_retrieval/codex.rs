use super::{
    Arc, OperationContext, RetrievalFuture, RetrievalKind, RetrievalPort, RetrievalRequest, run,
};

/// One session's Codex subscription hosted web search as a [`RetrievalPort`].
pub struct CodexRetrievalPort(Arc<plakous_providers::routes::codex_oauth::CodexRetrieval>);

impl CodexRetrievalPort {
    /// Wraps the session's side-request executor.
    #[must_use]
    pub fn new(retrieval: plakous_providers::routes::codex_oauth::CodexRetrieval) -> Self {
        Self(Arc::new(retrieval))
    }
}

impl RetrievalPort for CodexRetrievalPort {
    fn kinds(&self) -> &[RetrievalKind] {
        &[RetrievalKind::WebSearch]
    }

    fn retrieve(&self, request: RetrievalRequest, control: OperationContext) -> RetrievalFuture {
        let retrieval = Arc::clone(&self.0);
        run(self.kinds(), request, move |query| async move {
            retrieval.retrieve(query, control.cancellation()).await
        })
    }
}
