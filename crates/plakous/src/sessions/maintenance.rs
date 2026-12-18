use super::{
    AgentSessions, AgentSessionsError, ArchiveSession, ArchiveSessionReport, DeleteSession,
    DeleteSessionReport, PruneHistoryOutcome, PruneHistoryReport, ReclaimReport, SessionId,
    SessionLocator, store_error,
};

impl AgentSessions {
    /// Drains deferred object reclaim in bounded, crash-safe transactions.
    /// Does not prune checkpoints or delete session authority.
    ///
    /// # Errors
    /// Returns a typed backend or integrity failure.
    pub async fn reclaim(&self) -> Result<ReclaimReport, AgentSessionsError> {
        self.store
            .reclaim(plakous_agent::internal::StoreReclaimMode::Drain)
            .await
            .map(ReclaimReport::from_store)
            .map_err(store_error)
    }

    /// Archives one exact released session revision.
    ///
    /// The consumer owns discovery, retention policy, and confirmation. Plakous
    /// owns the exact compare-and-swap transition and returns the revision that
    /// can authorize a later semantic deletion.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, stale-locator, integrity, or backend failure.
    pub async fn archive(
        &self,
        locator: SessionLocator,
    ) -> Result<ArchiveSessionReport, AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(locator.session_id)?;
        let source = self.load_exact(locator, "archive_preflight").await?;
        let request = ArchiveSession::new(locator.session_id, source.session_revision);
        let receipt = self.store.archive(request).await.map_err(store_error)?;
        Ok(ArchiveSessionReport::from_receipt(receipt))
    }

    /// Deletes one exact already-archived session revision.
    ///
    /// Listing, archival, user confirmation, and retention policy remain the
    /// consumer's workflow. An attached private driver always refuses deletion.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, revision, capacity, integrity, or backend
    /// failure without partially deleting authority.
    pub async fn delete(
        &self,
        session_id: SessionId,
        expected_archived_revision: u64,
    ) -> Result<DeleteSessionReport, AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(session_id)?;
        let receipt = self
            .store
            .delete(DeleteSession::new(
                session_id,
                plakous_agent::internal::SessionRevision::from_store(expected_archived_revision),
            ))
            .await
            .map_err(store_error)?;
        Ok(DeleteSessionReport::from_receipt(receipt))
    }

    /// Reclaims superseded history and closed operation rows below the
    /// session's current feed tail. The exact head stays valid.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership failure while the session is attached,
    /// a stale-locator failure naming the current head, or an
    /// integrity or backend failure. Never refused for store capacity.
    pub async fn prune_history(
        &self,
        locator: SessionLocator,
    ) -> Result<PruneHistoryOutcome, AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(locator.session_id)?;
        let rows = self
            .store
            .open(locator.session_id)
            .await
            .map_err(store_error)?;
        super::ExactSource::validate(locator, &rows)?;
        if rows.open_root.is_some() {
            return Ok(PruneHistoryOutcome::RecoveryRequired);
        }
        let receipt = self
            .store
            .prune(plakous_agent::internal::rows::PruneSession {
                session: locator.session_id,
                expected: rows.session.head,
                below: rows.session.feed.tail(),
            })
            .await
            .map_err(store_error)?;
        Ok(PruneHistoryOutcome::Pruned(
            PruneHistoryReport::from_receipt(locator, receipt),
        ))
    }
}
