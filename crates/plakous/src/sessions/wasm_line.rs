use plakous_model::LineId;

use super::reads::{portable_history, require_exportable};
use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CreateSessionOutcome,
    CreateSessionRequest, PortableSessionHistory, SessionLocator,
};

pub(super) fn seed_conflict() -> AgentSessionsError {
    AgentSessionsError::new(
        AgentSessionsErrorKind::IdentityConflict,
        "line genesis does not match its recorded seed",
    )
}

impl AgentSessions {
    /// Reads the source line and portable history together at one exact head
    /// for a hosted fork or new-line rebind.
    ///
    /// # Errors
    /// Refuses the same heads as [Self::export_history].
    #[doc(hidden)]
    pub async fn export_hosted_line(
        &self,
        source: SessionLocator,
    ) -> Result<(LineId, PortableSessionHistory), AgentSessionsError> {
        let exact = self.load_exact(source, "export_hosted_line").await?;
        require_exportable(&exact)?;
        Ok((exact.checkpoint.topology().line, portable_history(&exact)))
    }

    /// Seeds a separately stored hosted fork or new-line rebind. The supplied
    /// history and source must match the commitment the owning tree recorded
    /// (see [`PortableSessionHistory::line_seed_digest`]), never a value
    /// recomputed from the sender's document.
    ///
    /// # Errors
    /// Refuses missing/mismatched authorization or a request that cannot create.
    #[doc(hidden)]
    pub async fn create_seeded_hosted_line(
        &self,
        request: CreateSessionRequest,
        source_line: LineId,
        source: SessionLocator,
    ) -> Result<CreateSessionOutcome, AgentSessionsError> {
        let recorded = self.hosted_line_seed.as_deref().ok_or_else(seed_conflict)?;
        let history = request.history.as_ref().ok_or_else(seed_conflict)?;
        // Destination-dependent replay validation is not part of the commitment.
        if history.validate_replay {
            return Err(seed_conflict());
        }
        let supplied = history.line_seed_digest(source_line, source)?;
        if supplied != recorded || request.line.is_some() {
            return Err(seed_conflict());
        }
        self.create_inner(request.with_line_provenance(format!("hosted:{source_line}:{source}")))
            .await
    }

    /// Reads the source line and portable history together at one exact head
    /// for a hosted fork or new-line rebind.
    ///
    /// # Errors
    /// Refuses the same heads as [Self::export_history].
    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    #[doc(hidden)]
    pub async fn export_wasm_line(
        &self,
        source: SessionLocator,
    ) -> Result<(LineId, PortableSessionHistory), AgentSessionsError> {
        self.export_hosted_line(source).await
    }

    /// Seeds a separately stored hosted fork or new-line rebind. The supplied
    /// history and source must match the commitment the owning tree recorded
    /// (see [`PortableSessionHistory::line_seed_digest`]), never a value
    /// recomputed from the sender's document.
    ///
    /// # Errors
    /// Refuses missing/mismatched authorization or a request that cannot create.
    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    #[doc(hidden)]
    pub async fn create_seeded_wasm_line(
        &self,
        request: CreateSessionRequest,
        source_line: LineId,
        source: SessionLocator,
    ) -> Result<CreateSessionOutcome, AgentSessionsError> {
        self.create_seeded_hosted_line(request, source_line, source)
            .await
    }
}
