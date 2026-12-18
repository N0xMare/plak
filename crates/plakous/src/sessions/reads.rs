use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CallId, ExactSource,
    PortableSessionHistory, RuntimeLifecycle, SessionCallDetailOutcome, SessionHistoryPageOutcome,
    SessionHistoryPageRequest, SessionLocator, call_detail, committed_compaction_facts,
    history_page_preflight, project_history_page, require_export_job_terminals,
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
}
