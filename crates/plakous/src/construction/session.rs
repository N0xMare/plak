use std::future::Future;

use crate::agent::AgentBuilder;
use crate::runtime::MaybeSend;
use crate::sessions::{
    AgentSessions, AgentSessionsError, CreateSessionOutcome, CreateSessionRequest,
    SessionOperationId, SessionRuntimeBinding,
};

/// Adds store-backed creation to the same builder used for standalone agents.
pub trait AgentBuilderSessionExt {
    /// Creates and attaches a new session in an existing store.
    ///
    /// This uses the same admission and retry rules as [`AgentSessions::create`].
    /// Use the explicit session requests for seeded history, reopen and recovery.
    ///
    /// # Errors
    ///
    /// Returns the session workflow's validation, ownership or backend error.
    fn create_session(
        self,
        sessions: &AgentSessions,
        operation_id: SessionOperationId,
    ) -> impl Future<Output = Result<CreateSessionOutcome, AgentSessionsError>> + MaybeSend;
}

impl AgentBuilderSessionExt for AgentBuilder {
    async fn create_session(
        self,
        sessions: &AgentSessions,
        operation_id: SessionOperationId,
    ) -> Result<CreateSessionOutcome, AgentSessionsError> {
        sessions
            .create(CreateSessionRequest::new(
                operation_id,
                SessionRuntimeBinding::new(self),
            ))
            .await
    }
}
