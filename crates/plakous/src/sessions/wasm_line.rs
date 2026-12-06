use plakous_model::{Digest, DigestDomain, LineId, hex_lower};

use super::reads::{portable_history, require_exportable};
use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, ArchiveSession,
    ArchiveSessionReport, CreateSessionOutcome, CreateSessionRequest, PortableSessionHistory,
    SessionLocator, SessionOperationId, store_error,
};

pub(super) fn seed_conflict() -> AgentSessionsError {
    AgentSessionsError::new(
        AgentSessionsErrorKind::IdentityConflict,
        "line genesis does not match its recorded seed",
    )
}

impl PortableSessionHistory {
    /// Commits to the destination create operation and the exact source line,
    /// head, and portable history (including replay binding and named state).
    /// The owning tree records this value before authorizing line creation.
    ///
    /// # Errors
    /// Returns an error if the seed identity cannot be encoded.
    #[doc(hidden)]
    pub fn wasm_line_seed(
        &self,
        operation: &SessionOperationId,
        source_line: LineId,
        source: SessionLocator,
    ) -> Result<String, AgentSessionsError> {
        let segments: Vec<_> = self
            .segments()
            .iter()
            .flat_map(|segment| *segment.identity().bytes())
            .collect();
        // Named state is already validated and contains canonical JSON bytes.
        let named = self.named_state.values();
        let mut fields: Vec<&[u8]> = Vec::with_capacity(named.len() * 2 + 7);
        let line = source_line.to_string();
        let head = source.to_string();
        fields.extend([
            b"hosted-line-seed".as_slice(),
            operation.as_str().as_bytes(),
            line.as_bytes(),
            head.as_bytes(),
            self.replay_account().as_bytes(),
            self.replay_model().as_str().as_bytes(),
            segments.as_slice(),
        ]);
        for (key, value) in named {
            fields.extend([key.as_bytes(), value.as_ref()]);
        }
        Digest::sha256(DigestDomain::Blob, 1, &fields)
            .map(|id| hex_lower(id.bytes()))
            .map_err(|_| seed_conflict())
    }
}

impl AgentSessions {
    /// Reads the source line and portable history together at one exact head
    /// for a hosted fork or new-line rebind.
    ///
    /// # Errors
    /// Refuses the same heads as [Self::export_history].
    #[doc(hidden)]
    pub async fn export_wasm_line(
        &self,
        source: SessionLocator,
    ) -> Result<(LineId, PortableSessionHistory), AgentSessionsError> {
        let exact = self.load_exact(source, "export_wasm_line").await?;
        require_exportable(&exact)?;
        Ok((
            exact.checkpoint.manifest().topology().line,
            portable_history(&exact),
        ))
    }

    /// Seeds a separately stored hosted fork or new-line rebind. The supplied
    /// history and source must match the destination's recorded commitment.
    ///
    /// # Errors
    /// Refuses missing/mismatched authorization or a request that cannot create.
    #[doc(hidden)]
    pub async fn create_seeded_wasm_line(
        &self,
        request: CreateSessionRequest,
        source_line: LineId,
        source: SessionLocator,
    ) -> Result<CreateSessionOutcome, AgentSessionsError> {
        let recorded = self.wasm_line_seed.as_deref().ok_or_else(seed_conflict)?;
        let history = request.history.as_ref().ok_or_else(seed_conflict)?;
        let supplied = history.wasm_line_seed(&request.operation_id, source_line, source)?;
        if supplied != recorded || request.line.is_some() {
            return Err(seed_conflict());
        }
        self.create_inner(request.with_line_provenance(format!("hosted:{source_line}:{source}")))
            .await
    }

    /// Archives or recovers the archive receipt for the exact revision
    /// recorded by the host before sending the archive request.
    ///
    /// # Errors
    /// Refuses an unexpected revision, an attached session, unsettled jobs,
    /// or store failure.
    #[doc(hidden)]
    pub async fn archive_wasm_line(
        &self,
        session: plakous_model::SessionId,
        expected_revision: u64,
    ) -> Result<ArchiveSessionReport, AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(session)?;
        let receipt = self
            .store
            .archive(ArchiveSession::new(
                session,
                plakous_agent::internal::SessionRevision::from_store(expected_revision),
            ))
            .await
            .map_err(store_error)?;
        Ok(ArchiveSessionReport::from_receipt(receipt))
    }
}
