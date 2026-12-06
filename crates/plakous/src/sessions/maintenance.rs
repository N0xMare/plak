use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, ArchiveSession,
    ArchiveSessionReport, ArchivedSessionReport, DeleteSession, DeleteSessionReport,
    DurableSessionAddress, PruneHistoryOutcome, PruneHistoryReport, ReclaimReport, SessionId,
    SessionLocator, store_error,
};

/// Durable evidence at a deterministic spawn-create address.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpawnGenesis {
    /// Neither a session nor retired authority is present.
    Absent,
    /// An authenticated create with only initial checkpoint and lease releases.
    Unstarted {
        /// The exact runtime revision for retirement.
        revision: u64,
    },
    /// The retained state does not prove an unstarted create.
    Other,
}

impl SpawnGenesis {
    fn from_store(evidence: plakous_agent::internal::SpawnGenesis) -> Self {
        match evidence {
            plakous_agent::internal::SpawnGenesis::Absent => Self::Absent,
            plakous_agent::internal::SpawnGenesis::Unstarted(revision) => Self::Unstarted {
                revision: revision.get(),
            },
            plakous_agent::internal::SpawnGenesis::Other => Self::Other,
        }
    }
}

impl AgentSessions {
    /// Inspects a deterministic spawn through the serving session store.
    ///
    /// # Errors
    /// Refuses inaccessible or corrupt evidence.
    #[doc(hidden)]
    pub async fn inspect_spawn_genesis(
        &self,
        operation: &super::SessionOperationId,
    ) -> Result<SpawnGenesis, AgentSessionsError> {
        let genesis = Self::genesis_locator_for(operation)?;
        self.store
            .inspect_spawn_genesis(
                genesis.session_ref(),
                genesis.checkpoint_id(),
                operation.as_str().to_owned(),
            )
            .await
            .map(SpawnGenesis::from_store)
            .map_err(store_error)
    }

    /// Inspects a deterministic spawn in an offline migration image.
    ///
    /// # Errors
    /// Refuses inaccessible or corrupt evidence.
    #[doc(hidden)]
    #[cfg(not(target_arch = "wasm32"))]
    pub fn inspect_spawn_genesis_sqlite(
        path: &std::path::Path,
        operation: &super::SessionOperationId,
    ) -> Result<SpawnGenesis, AgentSessionsError> {
        let genesis = Self::genesis_locator_for(operation)?;
        super::store::SqliteSessionStore::inspect_spawn_genesis(
            path,
            genesis.session_ref(),
            genesis.checkpoint_id(),
            operation.as_str(),
        )
        .map(SpawnGenesis::from_store)
        .map_err(store_error)
    }

    /// Reads the revision to bind a child-retirement intent without changing runtime state.
    ///
    /// # Errors
    /// Refuses a stale, owned, unsettled or pinned runtime, or backend failure.
    #[doc(hidden)]
    pub async fn child_retirement_revision(
        &self,
        locator: SessionLocator,
    ) -> Result<u64, AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(locator.session_id)?;
        self.store
            .probe_child_retirement(locator.session_ref(), locator.checkpoint_id)
            .await
            .map(plakous_agent::internal::SessionRevision::get)
            .map_err(store_error)
    }

    /// Resumes one exact retirement across either the archive or delete commit.
    /// It does not follow a moved branch or discover a new archived revision.
    ///
    /// # Errors
    /// Returns typed ownership, exact-head, unsettled-work or storage refusal.
    #[doc(hidden)]
    pub async fn retire_child_session(
        &self,
        locator: SessionLocator,
        expected_revision: u64,
    ) -> Result<(), AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(locator.session_id)?;
        let expected = plakous_agent::internal::SessionRevision::from_store(expected_revision);
        let archived = expected.checked_next().ok_or_else(|| {
            AgentSessionsError::new(
                AgentSessionsErrorKind::InvalidInput,
                "retirement revision exhausted",
            )
        })?;
        let request = ArchiveSession::new(locator.session_id, expected)
            .retiring(locator.branch_id, locator.checkpoint_id);
        let delete = DeleteSession::new(locator.session_id, archived);
        match self.store.archive(request).await {
            Ok(_) => self.store.delete(delete).await,
            Err(plakous_agent::internal::SessionStoreError::NotFound) => {
                self.store.recover_delete(delete).await
            }
            Err(error) => return Err(store_error(error)),
        }
        .map_err(store_error)?;
        Ok(())
    }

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

    /// Runs passive backend checkpoint maintenance after a consumer is promptable.
    ///
    /// # Errors
    /// Returns a typed backend failure, without changing runtime authority.
    pub async fn passive_checkpoint(&self) -> Result<(), AgentSessionsError> {
        self.store.flush().await.map(|_| ()).map_err(store_error)
    }

    /// Archives one exact released session revision.
    ///
    /// The consumer owns discovery, retention policy, and confirmation. Plakous
    /// owns the exact compare-and-swap transition and returns the revision that
    /// can authorize a later semantic deletion. Archived sessions are listed by
    /// [`Self::archived_sessions`]; a consumer that also archives for reasons
    /// other than deletion must not finish every listed session as a delete.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, stale-locator, integrity, or backend failure.
    pub async fn archive(
        &self,
        locator: SessionLocator,
    ) -> Result<ArchiveSessionReport, AgentSessionsError> {
        self.archive_at(locator, false).await
    }

    /// Archives one exact released session even when a head job row has no
    /// terminal evidence.
    ///
    /// The processes are left running. The caller names them. This is the
    /// operator override for a runner that can never record a terminal.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, stale-locator, integrity, or backend failure.
    /// A running-jobs refusal is not one of them.
    pub async fn archive_abandoning_jobs(
        &self,
        locator: SessionLocator,
    ) -> Result<ArchiveSessionReport, AgentSessionsError> {
        self.archive_at(locator, true).await
    }

    async fn archive_at(
        &self,
        locator: SessionLocator,
        abandon_jobs: bool,
    ) -> Result<ArchiveSessionReport, AgentSessionsError> {
        let _reservation = self.drivers.reserve_session(locator.session_id)?;
        let source = self.load_exact(locator, "archive_preflight").await?;
        let mut request = ArchiveSession::new(locator.session_id, source.session_revision);
        if abandon_jobs {
            request = request.abandoning_jobs();
        }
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

    /// Deletes the session `session_id` if it is retained only as an archived
    /// session: an archive that was accepted but whose deletion did not
    /// complete. Returns `None` when the store retains no session under this
    /// identity, live or archived, which is the case once it was deleted.
    ///
    /// # Errors
    ///
    /// Returns `InvalidInput` when the session is retained but not archived,
    /// or a typed ownership, integrity, or backend failure.
    pub async fn delete_archived(
        &self,
        session_id: SessionId,
    ) -> Result<Option<DeleteSessionReport>, AgentSessionsError> {
        let page_size = std::num::NonZeroUsize::MIN.saturating_add(15);
        let mut query =
            plakous_agent::internal::SessionQuery::new(page_size).include_archived(true);
        let head = loop {
            let page = self.store.list(query).await.map_err(store_error)?;
            if let Some(summary) = page
                .items()
                .iter()
                .find(|summary| summary.head().session_id() == session_id)
            {
                break summary.head();
            }
            match page.next_after() {
                Some(after) => query = query.after(after),
                None => return Ok(None),
            }
        };
        if !head.is_archived() {
            return Err(AgentSessionsError::new(
                AgentSessionsErrorKind::InvalidInput,
                "session is retained but not archived",
            ));
        }
        self.delete(session_id, head.revision().get())
            .await
            .map(Some)
    }

    /// Reclaims the superseded checkpoint history of one released session at
    /// its exact head. The head, its parent, create and fork checkpoints,
    /// checkpoints other sessions depend on, and terminal results the head
    /// still names are kept; the locator stays valid. Repeating it reclaims
    /// nothing more.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership failure while the session is attached or
    /// leased, a stale-locator failure naming the current head, or an
    /// integrity or backend failure. Never refused for store capacity.
    pub async fn prune_history(
        &self,
        locator: SessionLocator,
    ) -> Result<PruneHistoryOutcome, AgentSessionsError> {
        const OPERATION: &str = "session-history-prune";
        let _reservation = self.drivers.reserve_session(locator.session_id)?;
        let line = self
            .load_exact(locator, "prune")
            .await?
            .checkpoint
            .manifest()
            .topology()
            .line;
        let address = DurableSessionAddress::new(
            locator.session_id,
            locator.branch_id,
            locator.checkpoint_id,
        );
        match self.runtime.prune_history(OPERATION, address).await {
            Ok(Some(receipt)) => Ok(PruneHistoryOutcome::Pruned(
                PruneHistoryReport::from_receipt(locator, receipt),
            )),
            Ok(None) => Ok(PruneHistoryOutcome::RecoveryRequired),
            Err(error) if error.is_not_line_head() => Ok(if self.line_ended(line).await {
                PruneHistoryOutcome::LineEnded
            } else {
                PruneHistoryOutcome::Superseded
            }),
            Err(error) => Err(self.map_branch_runtime_error(locator, &error).await),
        }
    }

    /// Lists the sessions this host's store holds archived but not deleted,
    /// each with the archived revision [`Self::delete`] needs. A consumer that
    /// archives only as the first half of a deletion can finish every listed
    /// session as an interrupted delete; one that archives for other reasons
    /// must tell them apart itself.
    ///
    /// # Errors
    ///
    /// Returns a typed integrity or backend failure.
    pub async fn archived_sessions(
        &self,
    ) -> Result<Vec<ArchivedSessionReport>, AgentSessionsError> {
        const PAGE: std::num::NonZeroUsize = std::num::NonZeroUsize::new(128).unwrap();
        let mut archived = Vec::new();
        let mut query = plakous_agent::internal::SessionQuery::new(PAGE).include_archived(true);
        loop {
            let page = self.store.list(query).await.map_err(store_error)?;
            archived.extend(
                page.items()
                    .iter()
                    .map(|summary| summary.head())
                    .filter(|head| head.is_archived())
                    .map(|head| {
                        ArchivedSessionReport::new(head.session_id(), head.revision().get())
                    }),
            );
            let Some(after) = page.next_after() else {
                return Ok(archived);
            };
            query = query.after(after);
        }
    }

    /// Recovers the exact accepted deletion after acknowledgement loss.
    ///
    /// # Errors
    ///
    /// Returns a typed not-found, revision-conflict, integrity, or backend
    /// failure.
    pub async fn recover_delete(
        &self,
        session_id: SessionId,
        expected_archived_revision: u64,
    ) -> Result<DeleteSessionReport, AgentSessionsError> {
        let receipt = self
            .store
            .recover_delete(DeleteSession::new(
                session_id,
                plakous_agent::internal::SessionRevision::from_store(expected_archived_revision),
            ))
            .await
            .map_err(store_error)?;
        Ok(DeleteSessionReport::from_receipt(receipt))
    }
}
