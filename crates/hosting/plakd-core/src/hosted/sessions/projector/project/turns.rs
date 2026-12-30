use crate::hosted::sessions::projector::{LastRootOutcome, LastRootTurn};

use plakd_wire_types::v14::RowOrigin;

use super::{
    Anchored, FeedCancelCause, FeedTurnOutcome, Lane, NoticeScope, Origin, PauseCause,
    ProjectError, ProjectedAbandonment, ROUND_PROSE_ORDINAL, ReadRequest, ReadValue, RowKey,
    TerminalRead, TranscriptProjector, TranscriptRow, abandoned_turn_operator_detail,
    abandoned_turn_operator_line, completed_tool_state, record_checkpoint,
};

impl TranscriptProjector<'_> {
    pub(super) fn turn_terminal(
        &mut self,
        turn_id: plakous::model::TurnId,
        command_id: &str,
        outcome: FeedTurnOutcome,
        steering_unapplied: bool,
    ) -> Result<(), ProjectError> {
        // The user's message to a sub-agent goes to its next turn instead.
        let steering_unapplied = steering_unapplied
            && (self.intents.user_messages.iter()).all(|message| message.shown(self.views));
        let turn = turn_id.to_string();
        self.project_last_terminal(&turn, command_id, outcome);
        let open_turn = self.views.state.open_turns.remove(&turn);
        if open_turn.is_some() {
            self.writes.open_turns.insert(turn.clone());
        }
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
        if completed && let Some(times) = &mut self.views.state.directory_attention {
            times.end_limit();
        }
        self.settle_turn_calls(&turn, interrupted, completed);
        let anchor = self.seq();
        if !completed && outcome != FeedTurnOutcome::Refused {
            let reply = open_turn.as_ref().and_then(|turn| turn.attempt.as_deref());
            self.unfinished_reply(&turn, reply);
        }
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
                );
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
                            plakd_wire_types::notice_remedy::NoticeRemedy::RecoverSession {},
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

    /// The text of `reply`, the last that `turn` asked for, unless the turn's
    /// history has it. Its key is of the record before the terminal, where a
    /// round's prose goes, so the rows of the terminal have the same keys
    /// with and without it.
    fn unfinished_reply(&mut self, turn: &str, reply: Option<&str>) {
        let Some(left) = self
            .reads
            .unfinished()
            .filter(|left| left.turn == turn && Some(left.reply.as_str()) == reply)
        else {
            return;
        };
        let origin = Origin::of(RowOrigin::Reply(left.reply.clone()));
        let stored = self.views.origins.iter().any(|(key, from)| {
            let row = self.views.rows.get(key);
            *from == origin && matches!(row, Some(TranscriptRow::Assistant { .. }))
        });
        if !stored {
            let key = RowKey::new(
                self.seq().saturating_sub(1),
                Lane::Runtime,
                ROUND_PROSE_ORDINAL,
            );
            self.replace(key, TranscriptRow::assistant(left.text.as_str()));
            self.name(key, Some(origin));
        }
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
            let (branch, at) = (self.record.header().branch_id, self.committed_at());
            let times = self.views.state.directory_attention_mut();
            // A wake that fails again does not restart the limit.
            if times.quota_at_ms.is_none() {
                times.quota_at_ms = Some((branch, at));
                times.quota_turn = Some(turn_id.to_string());
            }
        }
        Ok(())
    }

    /// The report can already be present when the reopen finalizes the
    /// recorded terminal decision and abandons its unfinished work together.
    pub(super) fn project_recovery_abandonment(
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
        self.views.state.last_projected_abandonment = Some(turn_id);
        self.push(TranscriptRow::warning(
            NoticeScope::Recovery,
            abandoned_turn_operator_line(report),
        ));
        if self.views.state.branch() == Some(header.branch_id) {
            self.abandonments.push(ProjectedAbandonment {
                session_id: header.session_id,
                turn_id,
                report: report.clone(),
            });
        }
        Ok(true)
    }

    /// A turn that needs recovery leaves work on the head. A later commit that
    /// leaves none closed it.
    pub(super) fn end_recovery_pause(&mut self) {
        let anchor = self.seq();
        if let Some(pause) = &mut self.views.state.pause
            && matches!(pause.value, Some(PauseCause::RecoveryRequired { .. }))
        {
            *pause = Anchored {
                anchor,
                value: None,
            };
        }
    }

    fn settle_turn_calls(&mut self, turn: &str, interrupted: bool, completed: bool) {
        let open: Vec<(RowKey, bool)> = self
            .views
            .state
            .calls
            .iter_mut()
            .filter(|(_, call)| call.turn_id.as_deref() == Some(turn) && !call.settled)
            .map(|(id, call)| {
                call.settled = true;
                self.writes.calls.insert(id.clone());
                (call.key, call.operated)
            })
            .collect();
        for (key, operated) in open {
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
        self.views.state.calls.retain(|id, call| {
            let keep = !call.counted
                || call.turn_id.as_deref() != Some(turn)
                || self.views.rows.get(&call.key).is_none_or(|row| {
                    row.as_tool().is_some_and(|tool| {
                        matches!(tool.state.as_str(), "interrupted" | "cancelled")
                    })
                });
            if !keep {
                self.writes.calls.insert(id.clone());
            }
            keep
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
