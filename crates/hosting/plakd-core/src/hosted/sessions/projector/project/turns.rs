use crate::hosted::sessions::projector::{LastRootOutcome, LastRootTurn};

use super::{
    Anchored, Applier, FeedCancelCause, FeedFact, FeedTurnOutcome, NoticeScope, PauseCause,
    ProjectError, ProjectedAbandonment, ReadRequest, ReadValue, RowKey, TerminalRead,
    TranscriptRow, abandoned_turn_operator_detail, abandoned_turn_operator_line,
    completed_tool_state, record_checkpoint,
};

impl Applier<'_> {
    pub(super) fn turn_terminal(
        &mut self,
        turn_id: plakous::model::TurnId,
        command_id: &str,
        outcome: FeedTurnOutcome,
        steering_unapplied: bool,
    ) -> Result<(), ProjectError> {
        let turn = turn_id.to_string();
        self.project_last_terminal(&turn, command_id, outcome);
        let open_turn = self.views.state.open_turns.remove(&turn);
        // The operator's interrupt: a requested cancel, or any cancel of a
        // turn an accepted operator cancel named (its in-flight work may be
        // settled by an abandonment closure; the live row is the marker).
        let interrupted = match outcome {
            FeedTurnOutcome::Cancelled {
                cause: FeedCancelCause::Requested,
            } => true,
            FeedTurnOutcome::Cancelled { .. } => {
                open_turn.as_ref().is_some_and(|turn| turn.cancel_requested)
            }
            _ => false,
        };
        let completed = matches!(outcome, FeedTurnOutcome::Completed { .. });
        self.settle_turn_calls(&turn, interrupted, completed);
        let anchor = self.seq();
        match outcome {
            FeedTurnOutcome::Completed {
                finish: plakous::model::FinishReason::Length,
            } => {
                let bound = match self.terminal_read(turn_id)? {
                    TerminalRead::Truncated(bound) => bound,
                    _ => None,
                };
                self.push(TranscriptRow::warning(
                    NoticeScope::Turn,
                    crate::hosted::projection_text::truncation_note(bound),
                ));
            }
            FeedTurnOutcome::Failed {
                model_kind,
                context,
                ..
            } => {
                let host_wake = open_turn.as_ref().is_some_and(|turn| turn.host_wake);
                self.failed_turn(turn_id, anchor, host_wake, context.is_some(), model_kind)?;
            }
            FeedTurnOutcome::Cancelled { .. } if interrupted => {
                self.push(TranscriptRow::Interrupted);
            }
            FeedTurnOutcome::Cancelled {
                cause:
                    FeedCancelCause::Abandoned {
                        claim,
                        cause,
                        model_round_completed,
                        tool_round_completed,
                    },
            } => {
                let mut line = abandoned_turn_operator_detail(
                    claim,
                    cause,
                    tool_round_completed,
                    model_round_completed,
                )
                .to_owned();
                if steering_unapplied {
                    line.push_str(crate::hosted::projection_text::STEERING_NOT_APPLIED_CLAUSE);
                }
                self.push(TranscriptRow::warning(NoticeScope::Recovery, line));
            }
            FeedTurnOutcome::RecoveryRequired => {
                if !self.project_recovery_abandonment(turn_id)? {
                    self.push(
                        TranscriptRow::error(
                            NoticeScope::Recovery,
                            crate::hosted::projection_text::RECOVERY_PENDING_NOTE,
                        )
                        .with_remedy(
                            plakous_host_protocol::notice_remedy::NoticeRemedy::RecoverSession {},
                        ),
                    );
                }
                self.views.state.pause = Some(Anchored {
                    anchor,
                    value: Some(PauseCause::RecoveryRequired { turn_id: turn }),
                });
                self.views.state.directory_attention_mut().pause_at_ms = Some(Anchored {
                    anchor,
                    value: self.committed_at(),
                });
            }
            _ => {}
        }
        // Spec 02 §4.2: a completed turn says so in one recovery notice, an
        // abandonment in its own line; a recorded failure or cancel says
        // nothing more.
        if steering_unapplied && matches!(outcome, FeedTurnOutcome::Completed { .. }) {
            self.push(TranscriptRow::info(
                NoticeScope::Recovery,
                crate::hosted::projection_text::RECOVERED_COMPLETED_STEERING_NOTICE,
            ));
        }
        Ok(())
    }

    fn project_last_terminal(&mut self, turn: &str, command_id: &str, outcome: FeedTurnOutcome) {
        let outcome = match outcome {
            FeedTurnOutcome::Completed { .. } => LastRootOutcome::Completed,
            FeedTurnOutcome::Failed { .. } => LastRootOutcome::Failed,
            FeedTurnOutcome::RecoveryRequired => LastRootOutcome::RecoveryRequired,
            _ => LastRootOutcome::Cancelled,
        };
        match &mut self.views.state.last_root_turn {
            Some(last) if last.turn_id == turn => {
                command_id.clone_into(&mut last.command_id);
                last.outcome = Some(outcome);
            }
            // Retention may leave the terminal but not the admission. Keep
            // the exact command without overwriting a different turn.
            slot @ None if crate::hosted::sessions::projector::is_root_loss_command(command_id) => {
                *slot = Some(LastRootTurn {
                    turn_id: turn.to_owned(),
                    command_id: command_id.to_owned(),
                    outcome: Some(outcome),
                    prompt: None,
                    committed_after_prompt: false,
                    history_seen: false,
                });
            }
            _ => {}
        }
    }

    /// A failed turn's error row, and the pause and wake suppression its
    /// typed failure implies.
    fn failed_turn(
        &mut self,
        turn_id: plakous::model::TurnId,
        anchor: u64,
        host_wake: bool,
        context_limit: bool,
        model_kind: Option<plakous::model::ModelErrorKind>,
    ) -> Result<(), ProjectError> {
        let text = match self.terminal_read(turn_id)? {
            TerminalRead::Failed(error) => error,
            _ => "agent turn failed".to_owned(),
        };
        self.push(TranscriptRow::error(NoticeScope::Turn, text));
        if context_limit {
            self.views.state.pause = Some(Anchored {
                anchor,
                value: Some(PauseCause::ContextCapacity {
                    turn_id: turn_id.to_string(),
                }),
            });
            self.views.state.directory_attention_mut().pause_at_ms = Some(Anchored {
                anchor,
                value: self.committed_at(),
            });
        }
        // Spec 03 §8: a root whose route reported its quota exhausted would
        // only fail again, so mail does not wake it, whatever started the
        // turn; the next operator prompt ends the suppression.
        if (context_limit && host_wake)
            || model_kind == Some(plakous::model::ModelErrorKind::QuotaExceeded)
        {
            self.views.state.wake = Some(Anchored {
                anchor,
                value: true,
            });
        }
        if model_kind == Some(plakous::model::ModelErrorKind::QuotaExceeded) {
            self.views.state.directory_attention_mut().quota_at_ms =
                Some((self.record.header().branch_id, self.committed_at()));
        }
        Ok(())
    }

    /// Spec 02 §4.2: the commit that closes a fenced root turn carries no
    /// fact of its own. Its note on the turn's history, in a record with no
    /// `TurnTerminal`, after the turn's own terminal took it off the open
    /// turns, marks the record; the notice is derived from the abandonment
    /// the turn's `RecoveryRequired` terminal record now carries, unless the
    /// terminal already published it.
    pub(super) fn fenced_abandonment(&mut self) -> Result<(), ProjectError> {
        let facts = self.record.facts();
        if facts
            .iter()
            .any(|fact| matches!(fact, FeedFact::TurnTerminal { .. }))
        {
            return Ok(());
        }
        let Some(turn_id) = facts.iter().find_map(|fact| match fact {
            FeedFact::HistoryAppended {
                turn_id: Some(turn),
                ..
            } if !self.views.state.open_turns.contains_key(&turn.to_string()) => Some(*turn),
            _ => None,
        }) else {
            return Ok(());
        };
        self.project_recovery_abandonment(turn_id).map(drop)
    }

    /// The report can already be present when the reopen finalizes the
    /// recorded terminal decision and abandons its unfinished work together.
    fn project_recovery_abandonment(
        &mut self,
        turn_id: plakous::model::TurnId,
    ) -> Result<bool, ProjectError> {
        if self.views.state.last_projected_abandonment == Some(turn_id) {
            return Ok(true);
        }
        let Some(checkpoint) = record_checkpoint(self.record) else {
            return Ok(false);
        };
        let header = *self.record.header();
        let ReadValue::Abandoned(Some(report)) = self.read(ReadRequest::Abandoned {
            branch: header.branch_id,
            checkpoint,
            turn_id,
        })?
        else {
            return Ok(false);
        };
        let report = report.clone();
        self.views.state.last_projected_abandonment = Some(turn_id);
        self.push(TranscriptRow::warning(
            NoticeScope::Recovery,
            abandoned_turn_operator_line(&report),
        ));
        if self.views.state.branch() == Some(header.branch_id) {
            self.abandonments.push(ProjectedAbandonment {
                session_id: header.session_id,
                turn_id,
                report,
            });
        }
        Ok(true)
    }

    fn settle_turn_calls(&mut self, turn: &str, interrupted: bool, completed: bool) {
        let open: Vec<(String, RowKey, bool)> = self
            .views
            .state
            .calls
            .iter()
            .filter(|(_, call)| call.turn_id.as_deref() == Some(turn) && !call.settled)
            .map(|(id, call)| (id.clone(), call.key, call.operated))
            .collect();
        for (call_id, key, operated) in open {
            if let Some(call) = self.views.state.calls.get_mut(&call_id) {
                call.settled = true;
            }
            if let Some(TranscriptRow::Tool(mut tool)) = self.views.rows.get(&key).cloned() {
                tool.state = if interrupted {
                    "cancelled".to_owned()
                } else if completed && !operated {
                    completed_tool_state(&tool.name, Some((true, "")))
                } else {
                    "interrupted".to_owned()
                };
                self.replace(key, TranscriptRow::Tool(tool));
            }
        }
        // Provisional terminal presentation must retain both the row key and
        // counted bit, including a tombstone for an already truncated row.
        self.views.state.calls.retain(|_, call| {
            !call.counted
                || call.turn_id.as_deref() != Some(turn)
                || self.views.rows.get(&call.key).is_none_or(|row| {
                    row.as_tool().is_some_and(|tool| {
                        matches!(tool.state.as_str(), "interrupted" | "cancelled")
                    })
                })
        });
    }

    fn terminal_read(&self, turn_id: plakous::model::TurnId) -> Result<TerminalRead, ProjectError> {
        let Some(checkpoint) = record_checkpoint(self.record) else {
            return Ok(TerminalRead::NotRetained);
        };
        match self.read(ReadRequest::Terminal {
            branch: self.record.header().branch_id,
            checkpoint,
            turn_id,
        })? {
            ReadValue::Terminal(terminal) => Ok(terminal.clone()),
            _ => Ok(TerminalRead::NotRetained),
        }
    }
}
