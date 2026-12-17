use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CallId, ExactSource,
    OutputBoundDisposition, PortableSessionHistory, RuntimeLifecycle, RuntimeWorkingRoot,
    SessionCallDetailOutcome, SessionHistoryPageOutcome, SessionHistoryPageRequest, SessionLocator,
    SessionTranscriptSource, TurnId, call_detail, checkpoint_instruction_sources,
    checkpoint_job_config, checkpoint_registers_tool, committed_compaction_facts,
    history_page_preflight, project_history_page, require_export_job_terminals, runtime_error,
    store_error,
};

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
    let state = &exact.checkpoint;
    require_quiescent(state.lifecycle())?;
    require_export_job_terminals(state.jobs().rows().iter().any(|row| row.terminal.is_none()))
}

pub(super) fn portable_history(exact: &ExactSource) -> PortableSessionHistory {
    let state = &exact.checkpoint;
    let mut history = PortableSessionHistory::new(
        state.canonical().history().segments().to_vec(),
        state.binding().account().subject().to_owned(),
        state.binding().requested_model().clone(),
    );
    history.named_state = state.named_state().clone();
    history
}

impl AgentSessions {
    /// Exports portable history and named state from one exact quiescent head.
    /// Does not perform recovery or dispatch work.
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
                .lifecycle(),
            RuntimeLifecycle::Quiescent
        ))
    }

    /// Reads the running ordinary turn of an exact head. Quiescent heads and
    /// session workflow roots have no ordinary turn.
    ///
    /// # Errors
    /// Returns typed exact-head lookup, stale-locator, metadata integrity or backend failure.
    pub async fn head_running_turn(
        &self,
        head: SessionLocator,
    ) -> Result<Option<TurnId>, AgentSessionsError> {
        Ok(
            match self
                .load_exact(head, "retention_seed")
                .await?
                .checkpoint
                .lifecycle()
            {
                RuntimeLifecycle::Working {
                    root: RuntimeWorkingRoot::Turn { turn_id, .. },
                    ..
                } => Some(*turn_id),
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
            exact.checkpoint.canonical().history(),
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
            exact.checkpoint.canonical().history(),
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
            .open(locator.session_id)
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
            exact.checkpoint.canonical().history().clone(),
            exact.checkpoint.ledger().clone(),
        ))
    }
}
