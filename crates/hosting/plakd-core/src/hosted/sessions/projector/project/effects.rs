use super::{
    CallRead, CallTarget, FeedCallerLineage, FeedOperationKind, FeedOperationState, ProcessNotice,
    ProcessOutcome, ProcessTrack, ProjectError, TranscriptProjector, TranscriptRow,
    completed_tool_state, host_owns_subject, operation_read, tool_row,
};

impl TranscriptProjector<'_> {
    pub(super) fn operation(
        &mut self,
        operation_id: u64,
        turn_id: Option<String>,
        kind: &FeedOperationKind,
        state: FeedOperationState,
    ) -> Result<(), ProjectError> {
        match kind {
            FeedOperationKind::Effect {
                call_id,
                exposed_name,
                lineage,
                subject,
            } => {
                let (parent_call_id, cell_id) = match lineage {
                    FeedCallerLineage::LocalProgrammatic {
                        parent_call_id,
                        cell_id,
                        ..
                    } => (
                        parent_call_id.map(|id| id.to_string()),
                        Some(cell_id.clone()),
                    ),
                    _ => (None, None),
                };
                self.effect(
                    operation_read(operation_id, kind, state),
                    turn_id,
                    &call_id.to_string(),
                    exposed_name.as_str(),
                    subject.as_deref(),
                    (parent_call_id, cell_id),
                    state,
                )
            }
            FeedOperationKind::ProcessSession { .. } => self.process(operation_id, state),
            FeedOperationKind::ProviderAttempt { attempt_id } => {
                let anchor = match state {
                    FeedOperationState::Completed => Some(self.seq()),
                    // A round saved in one commit appends its response before
                    // it completes, and a refused one appends none; the next
                    // round must not take its anchor.
                    FeedOperationState::Dispatched | FeedOperationState::Finalized => None,
                    _ => return Ok(()),
                };
                if let Some(id) = turn_id
                    && let Some(turn) = self.views.state.open_turns.get_mut(&id)
                {
                    let attempt = Some(attempt_id.to_string());
                    if turn.round_anchor != anchor || turn.attempt != attempt {
                        self.writes.open_turns.insert(id);
                        (turn.round_anchor, turn.attempt) = (anchor, attempt);
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn effect(
        &mut self,
        read: Option<CallTarget>,
        turn_id: Option<String>,
        call_id: &str,
        exposed: &str,
        subject: Option<&str>,
        lineage_parent_cell: (Option<String>, Option<String>),
        state: FeedOperationState,
    ) -> Result<(), ProjectError> {
        let nested = lineage_parent_cell.1.is_some();
        let (owning_parent, owning_cell) = lineage_parent_cell;
        let (canonical, arguments) = match read.map(|target| self.call_read(target)).transpose()? {
            Some(CallRead::Tool {
                canonical,
                arguments,
                ..
            }) => (Some(canonical.as_str()), arguments.as_deref()),
            _ => (None, None),
        };
        let existing = self.views.state.calls.contains_key(call_id);
        let key = self.call_key(call_id, turn_id, !nested, || {
            tool_row(call_id, canonical.unwrap_or(exposed), exposed, arguments)
        });
        self.count(call_id);
        let Some(TranscriptRow::Tool(mut tool)) = self.views.rows.get(&key).cloned() else {
            if let Some(call) = self.views.state.calls.get_mut(call_id) {
                call.operated = true;
                call.settled |= state != FeedOperationState::Dispatched
                    && (state != FeedOperationState::Completed || nested);
            }
            return Ok(());
        };
        if let Some(name) = canonical.or_else(|| (!existing).then_some(exposed)) {
            name.clone_into(&mut tool.name);
        }
        tool.kind = crate::hosted::activity::tool_activity_kind(&tool.name);
        tool.exposed_name = (exposed != tool.name).then(|| exposed.to_owned());
        if let Some(subject) = subject
            && !(tool.subject.is_some() && host_owns_subject(&tool.name, exposed))
        {
            tool.subject = Some(subject.to_owned());
        }
        if owning_parent.is_some() {
            tool.parent_call_id = owning_parent;
        }
        if owning_cell.is_some() {
            tool.cell_id = owning_cell;
        }
        let committed_at = self.committed_at();
        let Some(call) = self.views.state.calls.get_mut(call_id) else {
            return Ok(());
        };
        call.operated = true;
        match state {
            FeedOperationState::Dispatched => {
                tool.started_at_ms.get_or_insert(committed_at);
            }
            FeedOperationState::Completed
            | FeedOperationState::OutcomeUnknown
            | FeedOperationState::ProvenNotDispatched => {
                if tool.started_at_ms.is_some() {
                    tool.finished_at_ms.get_or_insert(committed_at);
                }
                // A history call settles from its committed result; only a
                // nested call, which has none, settles on completion.
                let settles = state != FeedOperationState::Completed || nested;
                if !call.settled && settles {
                    call.settled = true;
                    match state {
                        FeedOperationState::Completed => {
                            tool.state = completed_tool_state(&tool.name, Some((true, "")));
                        }
                        FeedOperationState::ProvenNotDispatched => {
                            "cancelled".clone_into(&mut tool.state);
                        }
                        _ => "interrupted".clone_into(&mut tool.state),
                    }
                }
            }
            _ => {}
        }
        let waited_ms = tool.duration_ms();
        if let Some(wait) = tool.wait.as_mut() {
            wait.waited_ms = waited_ms;
        }
        self.replace(key, TranscriptRow::Tool(tool));
        Ok(())
    }

    fn process(
        &mut self,
        operation_id: u64,
        state: FeedOperationState,
    ) -> Result<(), ProjectError> {
        let committed_at = self.committed_at();
        self.writes.processes.insert(operation_id);
        let track = self
            .views
            .state
            .processes
            .entry(operation_id)
            .or_insert(ProcessTrack {
                dispatched_at_ms: None,
                reported: false,
            });
        match state {
            FeedOperationState::Dispatched => {
                track.dispatched_at_ms.get_or_insert(committed_at);
                return Ok(());
            }
            FeedOperationState::Completed | FeedOperationState::OutcomeUnknown => {}
            _ => return Ok(()),
        }
        if track.reported {
            return Ok(());
        }
        let dispatched_at = track.dispatched_at_ms;
        let CallRead::Job {
            number: Some(number),
            command,
            end: Some(end),
        } = self.call_read(CallTarget::Operation(operation_id))?
        else {
            return Ok(());
        };
        if let Some(track) = self.views.state.processes.get_mut(&operation_id) {
            track.reported = true;
        }
        self.push(TranscriptRow::Process(ProcessNotice {
            job_id: format!("p{number}"),
            outcome: if end.stopped {
                ProcessOutcome::Stopped
            } else {
                ProcessOutcome::Exited {
                    code: end.exit_code,
                }
            },
            duration_ms: dispatched_at.and_then(|start| committed_at.checked_sub(start)),
            subject: command.clone(),
        }));
        Ok(())
    }
}
