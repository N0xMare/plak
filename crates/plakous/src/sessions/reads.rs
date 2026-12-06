use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CallId, ExactSource,
    OutputBoundDisposition, PortableSessionHistory, RuntimeLifecycle, RuntimeWorkingRoot,
    SessionCallDetailOutcome, SessionHistoryPageOutcome, SessionHistoryPageRequest, SessionLocator,
    SessionTranscriptSource, TurnId, call_detail, checkpoint_instruction_sources,
    checkpoint_job_config, checkpoint_registers_tool, committed_compaction_facts,
    history_page_preflight, project_history_page, require_export_job_terminals, runtime_error,
    store_error,
};
#[cfg(feature = "sessions-sqlite")]
use {crate::sessions::store::SqliteSessionStore, std::path::Path};

#[cfg(feature = "sessions-sqlite")]
impl AgentSessions {
    /// Checks whether an exclusive stopped-home owner can abort a child retirement.
    ///
    /// # Errors
    /// Refuses an unreadable runtime store; absence does not authorize abort.
    #[doc(hidden)]
    pub fn child_retirement_can_abort_sqlite(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<bool, AgentSessionsError> {
        SqliteSessionStore::inspect_child_retirement_abort(path, locator.session_id())
            .map_err(store_error)
    }

    /// Read the current durable checkpoint revision of a SQLite branch.
    ///
    /// Only the locator's session and branch identify the read; its checkpoint
    /// may have advanced. This acquires no runtime lease and never performs
    /// recovery or a write. Lease release and pruning do not advance this value.
    ///
    /// # Errors
    /// Returns typed schema, lookup, integrity or backend read failure.
    pub fn inspect_branch_revision_sqlite(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<u64, AgentSessionsError> {
        let (head, _) = SqliteSessionStore::inspect_branch_metadata(path, locator.session_ref())
            .map_err(store_error)?;
        Ok(head.revision().get())
    }

    /// Read directory activity revisions with one read-only SQLite snapshot.
    /// Missing or unreadable branches return `None` independently of other rows.
    /// No runtime, lease, recovery or write is opened.
    ///
    /// # Errors
    /// The shared database snapshot cannot be read or admitted.
    pub fn inspect_branch_revisions_sqlite(
        path: impl AsRef<Path>,
        locators: &[SessionLocator],
    ) -> Result<Vec<Option<u64>>, AgentSessionsError> {
        let selectors = locators
            .iter()
            .map(|locator| locator.session_ref())
            .collect::<Vec<_>>();
        SqliteSessionStore::inspect_branch_revisions(path, &selectors).map_err(store_error)
    }

    /// Pages committed canonical history at one exact SQLite branch head,
    /// including Working heads. This reads no uncommitted stream items, opens
    /// no mutable runtime, takes no lease, and performs no recovery or writes.
    /// Cursor, visibility and page bounds are the same as [`Self::history_page`].
    /// A committed compaction segment projects as kind `compaction` with a short
    /// display phrase; its summary and provider replay envelope are omitted.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, integrity, schema, invalid-input,
    /// or storage failure. Cursor/revision mismatch requests a resnapshot.
    pub fn inspect_history_page_sqlite(
        path: impl AsRef<Path>,
        request: &SessionHistoryPageRequest,
    ) -> Result<SessionHistoryPageOutcome, AgentSessionsError> {
        if let Some(outcome) = history_page_preflight(request)? {
            return Ok(outcome);
        }
        let loaded = SqliteSessionStore::inspect_branch(path, request.locator.session_ref())
            .map_err(store_error)?;
        let exact = ExactSource::validate(request.locator, &loaded)?;
        Ok(project_history_page(
            exact.checkpoint.manifest().canonical().history(),
            request,
            committed_compaction_facts(&exact.checkpoint),
        ))
    }

    /// Reads the committed conversation and named state of one exact quiescent SQLite branch
    /// head so it can seed a new session elsewhere, without opening a mutable
    /// runtime, acquiring a lease, or calling a provider or tool.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, integrity, schema, or storage
    /// failure, and an invalid-input refusal when the head is an unfinished
    /// turn.
    pub fn export_history_sqlite(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<PortableSessionHistory, AgentSessionsError> {
        let exact = Self::read_export_source(path, locator)?;
        Ok(portable_history(&exact))
    }

    /// Reads the revision of an exact live, quiescent head with terminal job
    /// evidence, without loading its canonical history.
    ///
    /// # Errors
    /// As in [`Self::export_history_sqlite`]; individual history objects are not read.
    #[doc(hidden)]
    pub fn inspect_settled_revision_sqlite(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<u64, AgentSessionsError> {
        let (session, head, inspection) =
            SqliteSessionStore::inspect_live_head_metadata(path, locator.session_ref())
                .map_err(store_error)?;
        check_head_locator(locator, head)?;
        require_quiescent(&inspection.lifecycle)?;
        require_export_job_terminals(inspection.has_unsettled_jobs)?;
        Ok(session.revision().get())
    }

    /// Reads the settled revision, exact historical route and model binding,
    /// and canonical segments from one read-only snapshot. No named state is carried.
    ///
    /// # Errors
    /// As in [`Self::export_history_sqlite`].
    #[doc(hidden)]
    pub fn inspect_settled_history_sqlite(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<
        (
            u64,
            super::SessionBindingReport,
            Vec<plakous_model::HistorySegment>,
        ),
        AgentSessionsError,
    > {
        let exact = Self::read_export_source(path, locator)?;
        Ok((
            exact.session_revision.get(),
            super::SessionBindingReport::from_checkpoint(&exact.checkpoint),
            exact
                .checkpoint
                .manifest()
                .canonical()
                .history()
                .segments()
                .to_vec(),
        ))
    }

    /// Process ids (`pN`) of durable job rows that have no terminal evidence.
    ///
    /// A product delete or runner unpair uses this before it changes anything.
    /// The read takes no lease and writes nothing.
    ///
    /// # Errors
    /// Returns the same typed lookup, stale-locator, integrity or storage
    /// failure as [`Self::export_history_sqlite`].
    pub fn unsettled_job_labels(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<Vec<String>, AgentSessionsError> {
        let path = path.as_ref();
        let mut locator = locator;
        let mut followed = false;
        loop {
            let loaded = SqliteSessionStore::inspect_branch(path, locator.session_ref())
                .map_err(store_error)?;
            match ExactSource::validate(locator, &loaded) {
                Ok(exact) => {
                    return Ok(exact
                        .checkpoint
                        .manifest()
                        .jobs()
                        .rows()
                        .iter()
                        .filter(|row| row.terminal.is_none())
                        .map(|row| format!("p{}", row.number))
                        .collect());
                }
                Err(error) if !followed && error.kind() == AgentSessionsErrorKind::StaleLocator => {
                    followed = true;
                    locator = error.current_locator().ok_or(error)?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    fn read_export_source(
        path: impl AsRef<Path>,
        locator: SessionLocator,
    ) -> Result<ExactSource, AgentSessionsError> {
        let loaded =
            SqliteSessionStore::inspect_branch(path, locator.session_ref()).map_err(store_error)?;
        let exact = ExactSource::validate(locator, &loaded)?;
        require_exportable(&exact)?;
        Ok(exact)
    }
}

fn require_quiescent(lifecycle: &RuntimeLifecycle) -> Result<(), AgentSessionsError> {
    if matches!(lifecycle, RuntimeLifecycle::Quiescent) {
        Ok(())
    } else {
        Err(AgentSessionsError::new(
            AgentSessionsErrorKind::InvalidInput,
            "session head is an unfinished turn; recover it before carrying its history",
        ))
    }
}

pub(super) fn require_exportable(exact: &ExactSource) -> Result<(), AgentSessionsError> {
    let manifest = exact.checkpoint.manifest();
    require_quiescent(manifest.lifecycle())?;
    require_export_job_terminals(
        manifest
            .jobs()
            .rows()
            .iter()
            .any(|row| row.terminal.is_none()),
    )
}

pub(super) fn portable_history(exact: &ExactSource) -> PortableSessionHistory {
    let manifest = exact.checkpoint.manifest();
    let mut history = PortableSessionHistory::new(
        manifest.canonical().history().segments().to_vec(),
        manifest.binding().account().subject().to_owned(),
        manifest.binding().requested_model().clone(),
    );
    history.named_state = manifest.named_state().clone();
    history
}

impl AgentSessions {
    /// Exports portable history and named state from one exact quiescent head.
    /// Does not take a lease, perform recovery, or dispatch work.
    ///
    /// # Errors
    /// Refuses a stale, missing, archived, or unfinished head, or unsettled
    /// job outcomes.
    pub async fn export_history(
        &self,
        locator: SessionLocator,
    ) -> Result<PortableSessionHistory, AgentSessionsError> {
        let exact = self.load_exact(locator, "export_history").await?;
        require_exportable(&exact)?;
        Ok(portable_history(&exact))
    }

    /// Proves that the current head of this branch's line is quiescent and
    /// already published at `cursor`, without reconstructing history.
    ///
    /// A later release or prune does not disqualify the head. A gap or a
    /// suffix that does not fit in one authenticated feed page is unproven.
    ///
    /// # Errors
    /// Returns typed lookup, metadata integrity or backend read failures.
    #[doc(hidden)]
    pub async fn quiescent_head_at_feed_cursor(
        &self,
        branch: SessionLocator,
        cursor: u64,
    ) -> Result<bool, AgentSessionsError> {
        use super::feed::{FeedChange, FeedCursor, FeedPage, FeedPageRequest, FeedSeq};

        let (head, metadata) = self
            .store
            .load_branch_metadata(branch.session_ref(), "quiescent_head_at_feed_cursor")
            .await
            .map_err(store_error)?;
        if !matches!(metadata.lifecycle, RuntimeLifecycle::Quiescent) {
            return Ok(false);
        }
        let seq = FeedSeq::new(cursor);
        let FeedPage::Records { records, tail, .. } = self
            .feed_page(FeedPageRequest::after(FeedCursor::new(
                branch.session_id,
                seq,
            )))
            .await?
        else {
            return Ok(false);
        };
        let checkpoint = head.checkpoint().checkpoint_id();
        if records.last().map_or(seq, |record| record.header().seq) != tail
            || records.iter().any(|record| match record.header().change {
                FeedChange::Created { genesis, .. } => genesis == checkpoint,
                FeedChange::Advanced {
                    checkpoint: published,
                    ..
                } => published == checkpoint,
                FeedChange::Branched { target, .. } => target == checkpoint,
                _ => false,
            })
        {
            return Ok(false);
        }
        let line = self
            .store
            .load_line(metadata.topology.line)
            .await
            .map_err(store_error)?;
        Ok(line.head() == head.session() && line.generation() == metadata.topology.line_generation)
    }

    pub(super) async fn head_metadata(
        &self,
        locator: SessionLocator,
        operation: &'static str,
    ) -> Result<plakous_agent::internal::RuntimeCheckpointInspection, AgentSessionsError> {
        let (head, metadata) = self
            .store
            .load_branch_metadata(locator.session_ref(), operation)
            .await
            .map_err(|error| store_error(error).for_session(locator.session_id))?;
        check_head_locator(locator, head)?;
        Ok(metadata)
    }

    /// Whether the head at this locator is quiescent: no turn or session
    /// workflow is unsettled on it.
    ///
    /// A host deleting the sessions a finished agent tree left behind uses this
    /// to confirm a child's runtime session is at rest rather than trusting the
    /// tree's record of it.
    ///
    /// # Errors
    ///
    /// Returns the same typed lookup, stale-locator, integrity or backend
    /// failure an open would.
    pub async fn head_is_quiescent(
        &self,
        head: SessionLocator,
    ) -> Result<bool, AgentSessionsError> {
        Ok(matches!(
            self.load_exact(head, "quiescence_check")
                .await?
                .checkpoint
                .manifest()
                .lifecycle(),
            RuntimeLifecycle::Quiescent
        ))
    }

    /// Reads the running ordinary turn of an exact head without acquiring a
    /// lease. Quiescent heads and session workflow roots have no ordinary turn.
    ///
    /// # Errors
    /// Returns typed exact-head lookup, stale-locator, metadata integrity or backend failure.
    pub async fn head_running_turn(
        &self,
        head: SessionLocator,
    ) -> Result<Option<TurnId>, AgentSessionsError> {
        Ok(
            match self.head_metadata(head, "retention_seed").await?.lifecycle {
                RuntimeLifecycle::Working {
                    root: RuntimeWorkingRoot::Turn { turn_id, .. },
                    ..
                } => Some(turn_id),
                _ => None,
            },
        )
    }

    /// The process budgets bound to the session's stored runtime environment.
    ///
    /// Read these before compiling tool descriptions or composition attachments
    /// for an exact reopen. Current product defaults are not resume authority.
    ///
    /// # Errors
    /// Returns typed lookup, stale-locator, integrity, compatibility or backend
    /// failures, without substituting defaults for invalid stored values.
    pub async fn created_job_config(
        &self,
        locator: SessionLocator,
    ) -> Result<plakous_tools::JobConfig, AgentSessionsError> {
        let exact = self.load_exact(locator, "reopen_binding").await?;
        checkpoint_job_config(&exact.checkpoint)
            .map_err(|error| runtime_error(&error).for_session(locator.session_id))
    }

    /// Reads construction-bound tool data without acquiring runtime ownership.
    /// This is a host-layer reconstruction seam, not a supported embedder API.
    ///
    /// # Errors
    /// Returns exact-head, integrity or descriptor failures.
    #[doc(hidden)]
    pub async fn created_tool_presentation(
        &self,
        locator: SessionLocator,
    ) -> Result<super::FrozenSessionPresentation, AgentSessionsError> {
        let exact = self.load_exact(locator, "reopen_binding").await?;
        super::FrozenSessionPresentation::from_checkpoint(&exact.checkpoint)
    }

    /// Verifies and loads the exact recorded evaluator before runtime compilation.
    /// No current sidecar locator participates, and this read never changes a head.
    ///
    /// # Errors
    /// Returns typed exact-lookup failures or incompatibility when the recorded
    /// executable, canonical path, hash or engine contract no longer agrees.
    #[cfg(feature = "composition")]
    pub async fn created_composition_artifact(
        &self,
        locator: SessionLocator,
    ) -> Result<Option<crate::local_composition::LocalCompositionEngineArtifact>, AgentSessionsError>
    {
        let exact = self.load_exact(locator, "reopen_binding").await?;
        plakous_agent::internal::facade_support::checkpoint_composition_artifact(&exact.checkpoint)
            .and_then(|stored| {
                stored
                    .as_ref()
                    .map(crate::local_composition::restore_stored_artifact)
                    .transpose()
            })
            .map_err(|error| runtime_error(&error).for_session(locator.session_id))
    }

    /// The instruction sources (`AGENTS.md` and the like) the session at this
    /// exact locator was compiled from, without opening it.
    ///
    /// # Errors
    /// Returns typed lookup, stale-locator, integrity, compatibility or backend
    /// failures.
    pub async fn created_instruction_sources(
        &self,
        locator: SessionLocator,
    ) -> Result<Vec<plakous_agent::ResolvedContextSourceFact>, AgentSessionsError> {
        let exact = self.load_exact(locator, "instruction_sources").await?;
        checkpoint_instruction_sources(&exact.checkpoint)
            .map_err(|error| runtime_error(&error).for_session(locator.session_id))
    }

    /// Whether the session at this exact locator froze a tool registration
    /// named `name`, and the instruction sources it was compiled from, from
    /// one exact load and without opening it. A host whose optional tools
    /// depend on a live setting reads this before an exact reopen, so the
    /// reopen rebuilds exactly the tools the session sealed.
    ///
    /// # Errors
    /// Returns typed lookup, stale-locator, integrity, compatibility or backend
    /// failures.
    pub async fn created_tool_registration_and_sources(
        &self,
        locator: SessionLocator,
        name: &plakous_model::ToolName,
    ) -> Result<(bool, Vec<plakous_agent::ResolvedContextSourceFact>), AgentSessionsError> {
        let exact = self.load_exact(locator, "reopen_binding").await?;
        let registered = checkpoint_registers_tool(&exact.checkpoint, name)
            .map_err(|error| runtime_error(&error).for_session(locator.session_id))?;
        let sources = checkpoint_instruction_sources(&exact.checkpoint)
            .map_err(|error| runtime_error(&error).for_session(locator.session_id))?;
        Ok((registered, sources))
    }

    /// The per-request output bound the session at this locator was created with.
    ///
    /// A route that derives its output bound from its own attestation moves the
    /// figure when the provider's catalog moves, and that figure is
    /// identity-bearing: it reaches the configuration identity, and from there
    /// the persisted harness plan, tool projection target, request prefix and
    /// admission evidence. Those artefacts cannot be re-signed on reopen, and
    /// the request prefix has to satisfy the persisted projection and the live
    /// adapter at once, so a reopened session has to be compiled with the bound
    /// it was created under rather than with today's. The caller reads it here,
    /// before it compiles anything.
    ///
    /// The disposition is returned whole, not just the figure: a session
    /// created before this route derived anything spelled the same figure
    /// `Enforced`, and the two spellings digest differently.
    ///
    /// # Errors
    ///
    /// Returns the same typed lookup, stale-locator, integrity or backend
    /// failure an open would.
    pub async fn created_request_output_bound(
        &self,
        locator: SessionLocator,
    ) -> Result<OutputBoundDisposition, AgentSessionsError> {
        Ok(self
            .load_exact(locator, "reopen_binding")
            .await?
            .checkpoint
            .manifest()
            .provider_configuration()
            .effective()
            .behavior()
            .output_bound)
    }

    /// The provider semantic evidence the session at this locator was created
    /// with: the canonical bytes its configuration identity binds.
    ///
    /// A route that binds admitted model facts into that evidence reads them
    /// here before it compiles a reopen, so a moved fact is refused with its
    /// own reason instead of an identity mismatch.
    ///
    /// # Errors
    ///
    /// Returns the same typed lookup, stale-locator, integrity or backend
    /// failure an open would.
    pub async fn created_provider_semantic_evidence(
        &self,
        locator: SessionLocator,
    ) -> Result<Vec<u8>, AgentSessionsError> {
        Ok(self
            .load_exact(locator, "reopen_binding")
            .await?
            .checkpoint
            .manifest()
            .provider_configuration()
            .effective()
            .authority()
            .semantic_evidence()
            .canonical_bytes()
            .to_vec())
    }

    /// Pages presentation items from exact canonical history without opening a
    /// mutable driver or store write. A committed compaction segment projects
    /// as kind `compaction`; its summary and provider replay envelope are omitted.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, invalid-input, or backend failure.
    pub async fn history_page(
        &self,
        request: SessionHistoryPageRequest,
    ) -> Result<SessionHistoryPageOutcome, AgentSessionsError> {
        if let Some(outcome) = history_page_preflight(&request)? {
            return Ok(outcome);
        }
        let exact = self.load_exact(request.locator, "history_page").await?;
        Ok(project_history_page(
            exact.checkpoint.manifest().canonical().history(),
            &request,
            committed_compaction_facts(&exact.checkpoint),
        ))
    }

    /// Reads one tool call's input and result from the exact checkpoint's
    /// committed canonical history by call id, without opening a mutable
    /// driver or store write. Each side is redacted with the shared preview
    /// redactor and bounded at [`MAX_CALL_DETAIL_SIDE_BYTES`](super::MAX_CALL_DETAIL_SIDE_BYTES). Parsed arguments
    /// are pretty-printed only up to the redaction window; the unread tail is
    /// not copied. Only this session's history is searched: a call that is
    /// absent (compacted, pruned, not carried, not committed yet, or another
    /// session's) is [`SessionCallDetailOutcome::NotInCanonicalHistory`].
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, integrity, or backend failure.
    pub async fn call_detail(
        &self,
        locator: SessionLocator,
        call_id: CallId,
    ) -> Result<SessionCallDetailOutcome, AgentSessionsError> {
        let exact = self.load_exact(locator, "call_detail").await?;
        Ok(call_detail::project_call_detail(
            exact.checkpoint.manifest().canonical().history(),
            call_id,
        ))
    }

    /// Tests whether each id has both a call and a result in this exact head's
    /// committed canonical history, preserving request order and duplicates.
    /// Authenticates the head in one load, including an empty batch, without
    /// opening a driver or rendering call previews.
    ///
    /// # Errors
    /// Returns typed lookup, stale-locator, integrity or backend failure.
    pub async fn committed_calls(
        &self,
        locator: SessionLocator,
        ids: Vec<CallId>,
    ) -> Result<Vec<(CallId, bool)>, AgentSessionsError> {
        use plakous_model::{ContentBlock, ConversationItem, HistorySegment};
        use std::collections::BTreeMap;
        let exact = self.load_exact(locator, "wait_recovery_evidence").await?;
        let mut calls: BTreeMap<_, _> = ids.iter().map(|id| (*id, (false, false))).collect();
        for block in exact
            .checkpoint
            .manifest()
            .canonical()
            .history()
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .flat_map(ConversationItem::blocks)
        {
            match block {
                ContentBlock::ToolCall(call) => {
                    if let Some(seen) = calls.get_mut(&call.call_id()) {
                        seen.0 = true;
                    }
                }
                ContentBlock::ToolResult(result) => {
                    if let Some(seen) = calls.get_mut(&result.call_id()) {
                        seen.1 = true;
                    }
                }
                _ => {}
            }
        }
        Ok(ids
            .into_iter()
            .map(|id| {
                let (call, result) = calls[&id];
                (id, call && result)
            })
            .collect())
    }

    /// Reads the committed canonical history of `locator`'s session and
    /// branch at its current head, in one load and without opening a mutable
    /// driver or store write. A head that moved on the same session and
    /// branch is read where it is now; one on another session or branch is
    /// refused as stale.
    ///
    /// # Errors
    ///
    /// Returns typed lookup, stale-locator, integrity, or backend failure.
    pub async fn transcript_source(
        &self,
        locator: SessionLocator,
    ) -> Result<SessionTranscriptSource, AgentSessionsError> {
        let loaded = self
            .store
            .load_branch(locator.session_ref(), "transcript_read")
            .await
            .map_err(|error| store_error(error).for_session(locator.session_id))?;
        let (current, exact) = match ExactSource::validate(locator, &loaded) {
            Ok(exact) => (locator, exact),
            Err(error) => match error.current_locator() {
                Some(current)
                    if error.kind() == AgentSessionsErrorKind::StaleLocator
                        && current.session_id == locator.session_id
                        && current.branch_id == locator.branch_id =>
                {
                    (current, ExactSource::validate(current, &loaded)?)
                }
                _ => return Err(error),
            },
        };
        Ok(SessionTranscriptSource::new(
            current,
            exact.checkpoint.manifest().canonical().history().clone(),
            exact.checkpoint.manifest().ledger().clone(),
        ))
    }
}

pub(super) fn check_head_locator(
    requested: SessionLocator,
    head: plakous_agent::internal::BranchHead,
) -> Result<(), AgentSessionsError> {
    let current = SessionLocator::new(
        head.session().session_id(),
        head.session().branch_id(),
        head.checkpoint().checkpoint_id(),
    );
    if current != requested {
        return Err(AgentSessionsError::stale(current));
    }
    Ok(())
}
