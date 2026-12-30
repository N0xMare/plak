use plakd_wire_types::v14::RowOrigin;
use plakd_wire_types::views::transcript::PROMPT_NOT_ADMITTED;
use plakous::model::HistorySegmentKind as Kind;

use super::{
    Anchored, Delivery, FeedCommandKind, Lane, NoticeScope, OpenTurn, Origin, PauseCause,
    ROUND_PROSE_ORDINAL, ReadActor, ReadItem, ReadPart, RowKey, TranscriptProjector, TranscriptRow,
    control_error_label, host_owns_subject, session_wide, tool_row,
};
use crate::hosted::sessions::projector::LastRootTurn;
use crate::hosted::sessions::projector::{
    RootContinuationCause, RootContinuationDecision, RootStopAnchor,
};

impl TranscriptProjector<'_> {
    pub(super) fn command_rejected(
        &mut self,
        command_id: &str,
        kind: FeedCommandKind,
        error: plakous::agent::ControlErrorKind,
    ) {
        let error = control_error_label(error);
        self.views.state.deliveries.insert(
            command_id.to_owned(),
            Delivery::Rejected {
                error: error.clone(),
            },
        );
        if matches!(kind, FeedCommandKind::Root { .. } | FeedCommandKind::Steer) {
            let row = TranscriptRow::warning(
                NoticeScope::Queue,
                format!("{PROMPT_NOT_ADMITTED}: {}", error.replace('_', " ")),
            );
            self.push_from(RowOrigin::message(command_id).map(Origin::of), row);
            if session_wide(&error) {
                self.views.state.pause = Some(Anchored {
                    anchor: self.seq(),
                    value: Some(PauseCause::SessionRefusal {
                        command_id: command_id.to_owned(),
                        error,
                    }),
                });
            }
        }
    }

    pub(super) fn command_accepted(
        &mut self,
        command_id: &str,
        kind: FeedCommandKind,
        turn_id: Option<plakous::model::TurnId>,
    ) {
        self.views
            .state
            .deliveries
            .insert(command_id.to_owned(), Delivery::Accepted);
        match kind {
            FeedCommandKind::Root { origin } => {
                let host_wake = origin == plakous::model::TurnOrigin::HostWake;
                self.views.state.counters.root_turns += 1;
                if let Some(turn_id) = turn_id {
                    // What proves the turn of an older limit goes with the
                    // last root turn.
                    let limited = self.views.state.limited_turn().map(str::to_owned);
                    if let Some(times) = &mut self.views.state.directory_attention {
                        times.quota_turn = limited;
                    }
                    // A host wake has no operator prompt to resubmit.
                    self.views.state.last_root_turn = Some(LastRootTurn {
                        turn_id: turn_id.to_string(),
                        command_id: command_id.to_owned(),
                        outcome: None,
                        prompt: None,
                        committed_after_prompt: false,
                        history_seen: host_wake,
                    });
                    self.writes.open_turns.insert(turn_id.to_string());
                    self.views.state.open_turns.insert(
                        turn_id.to_string(),
                        OpenTurn {
                            command_id: command_id.to_owned(),
                            host_wake,
                            round_anchor: None,
                            cancel_requested: false,
                            attempt: None,
                            steers: Some(Vec::new()),
                        },
                    );
                }
                // A loss continuation resumes the interrupted work, including
                // its permission to wake for children. Ordinary host wakes
                // must not clear an operator's suppression.
                // Later intents still join after this fact; only a pause
                // between the decision and this acceptance vetoes the rearm.
                let loss_resume = self.intents.root_continuations.iter().find(|intent| {
                    intent.anchor < self.seq()
                        && matches!(
                            &intent.value.decision,
                            RootContinuationDecision::NewTurn {
                                command_id: resumed, ..
                            } if resumed == command_id
                        )
                        && !self.intents.wake_suppressions.iter().any(|suppression| {
                            suppression.anchor < self.seq()
                                && (suppression.anchor, suppression.ordinal)
                                    > (intent.anchor, intent.ordinal)
                        })
                });
                if !host_wake || loss_resume.is_some() {
                    let anchor = self.seq();
                    self.views.state.wake = Some(Anchored {
                        anchor,
                        value: false,
                    });
                }
                // Consent for a lost fenced turn clears that turn's own
                // RecoveryRequired pause, not a newer host refusal.
                let resumes_fence = loss_resume.is_some_and(|intent| {
                    intent.value.cause == RootContinuationCause::OwnerLost
                        && self.views.state.pause.as_ref().is_some_and(|paused| {
                            matches!(
                                (&intent.value.anchor, &paused.value),
                                (RootStopAnchor::Turn { turn_id: lost },
                                 Some(PauseCause::RecoveryRequired { turn_id })) if lost == turn_id
                            ) && !self.intents.pause_causes.iter().any(|cause| {
                                cause.anchor >= paused.anchor
                                    && cause.anchor < self.seq()
                                    && self
                                        .views
                                        .state
                                        .active_host_pause(self.intents, &cause.value)
                            })
                        })
                });
                // Neither a wake nor a continuation ends a usage limit by
                // starting; only its completion does.
                if !host_wake {
                    self.views.state.directory_attention = None;
                }
                if !host_wake || resumes_fence {
                    let anchor = self.seq();
                    self.views.state.pause = Some(Anchored {
                        anchor,
                        value: None,
                    });
                }
            }
            FeedCommandKind::Steer => {
                let turn = turn_id.map(|turn| turn.to_string()).unwrap_or_default();
                if let Some(open) = self.views.state.open_turns.get_mut(&turn)
                    && let Some(steers) = &mut open.steers
                {
                    steers.push(command_id.to_owned());
                    self.writes.open_turns.insert(turn);
                }
            }
            FeedCommandKind::Cancel => {
                let open = turn_id.map(|turn| turn.to_string());
                let host_wake = open.is_some_and(|id| {
                    let Some(turn) = self.views.state.open_turns.get_mut(&id) else {
                        return false;
                    };
                    self.writes.open_turns.insert(id);
                    turn.cancel_requested = true;
                    turn.host_wake
                });
                if host_wake {
                    self.views.state.wake = Some(Anchored {
                        anchor: self.seq(),
                        value: true,
                    });
                }
            }
            _ => {}
        }
    }

    /// Fold a whole history range, including the prompt and round evidence,
    /// without cloning its chunks or buffering derived rows.
    pub(super) fn history(
        &mut self,
        turn_id: Option<&str>,
        first_ordinal: u64,
        segment: Kind,
        chunks: Option<Vec<&[ReadItem]>>,
    ) {
        // The host's notes of ended processes can come before the prompt.
        let unprompted = self
            .views
            .state
            .last_root_turn
            .as_ref()
            .is_some_and(|last| turn_id == Some(&last.turn_id) && !last.history_seen);
        let first = unprompted && segment == Kind::RecentIntent;
        let mut prompt = None;
        let mut committed =
            chunks.is_none() || !matches!(segment, Kind::Conversation | Kind::RecentIntent);
        let sent_at_ms = turn_id
            .and_then(|turn| self.views.state.open_turns.get(turn))
            .and_then(|turn| self.intents.submission(&turn.command_id))
            .map(|submission| submission.submitted_at_ms);
        // The message that the prompt is.
        let prompted = self
            .views
            .state
            .last_root_turn
            .as_ref()
            .filter(|_| first)
            .and_then(|last| message(&last.command_id, &last.turn_id));
        let reply = self.reply(turn_id);
        // The command that opened the turn, whose text is its first item.
        let opener = turn_id.and_then(|turn| self.views.state.open_turns.get(turn));
        let opener = opener.map(|open| open.command_id.clone());
        let opener = opener.as_deref();
        if chunks.is_none() && segment == Kind::Steering {
            self.next_steer(turn_id, false);
        }
        let mut round_anchor = None;
        let mut prose = ROUND_PROSE_ORDINAL;
        for (index, item) in chunks.unwrap_or_default().into_iter().flatten().enumerate() {
            let assistant = item.actor == ReadActor::Assistant;
            committed |= assistant || !item.harness_authored;
            if assistant
                && round_anchor.is_none()
                && let Some(turn) = turn_id
            {
                round_anchor = self
                    .views
                    .state
                    .open_turns
                    .get_mut(turn)
                    .and_then(|open| open.round_anchor.take());
                if round_anchor.is_some() {
                    self.writes.open_turns.insert(turn.to_owned());
                }
            }
            let steers = segment == Kind::Steering
                && item.actor == ReadActor::User
                && !item.harness_authored;
            let steer = steers.then(|| self.next_steer(turn_id, true)).flatten();
            let origin = match (&steer, turn_id) {
                (Some(steer), Some(turn)) => message(steer, turn),
                _ if assistant => reply.clone(),
                _ => prompted.clone().filter(|_| index == 0 && !steers),
            };
            // A wake's words are the host's, but its mail has rows like any.
            let intents = self.intents;
            let mail = if steers {
                // A notice at the end of a steer is the user's: it stays.
                let whole = || Some((item.first_text()?, Vec::new()));
                intents.mail_in(steer.as_deref(), item).or_else(whole)
            } else if segment == Kind::RecentIntent && index == 0 {
                opener.and_then(|id| intents.mail_in(Some(id), item))
            } else {
                None
            };
            // The user's words alone, not the host's brief around them; the
            // mail the command also carried keeps its rows.
            if let Some(message) = item
                .user_text()
                .and_then(|text| self.intents.user_message(self.views, text))
            {
                let text = message.words.clone();
                let sent_at_ms = Some(message.sent_at_ms);
                self.push(if segment == Kind::Steering {
                    TranscriptRow::Steer { text, sent_at_ms }
                } else {
                    TranscriptRow::User { text, sent_at_ms }
                });
                for line in mail.map_or_default(|(_, lines)| lines) {
                    self.push(TranscriptRow::info(NoticeScope::Tree, line));
                }
                continue;
            }
            let ordinal = first_ordinal.saturating_add(index as u64);
            prompt = item.project(
                self,
                ordinal,
                sent_at_ms,
                first && index == 0,
                mail,
                |this, row| match (row, round_anchor) {
                    // Of a reply's other rows none streamed.
                    (TranscriptRow::User { text, .. }, _) if segment == Kind::Steering => {
                        let row = TranscriptRow::Steer {
                            text,
                            sent_at_ms: None,
                        };
                        this.push_from(origin.clone(), row);
                    }
                    (row, Some(anchor)) if assistant => {
                        let key = RowKey::new(anchor, Lane::Runtime, prose);
                        prose = prose.saturating_add(1);
                        let named = matches!(row, TranscriptRow::Assistant { .. });
                        this.replace(key, row);
                        this.name(key, origin.clone().filter(|_| named));
                    }
                    (row @ (TranscriptRow::User { .. } | TranscriptRow::Assistant { .. }), _) => {
                        this.push_from(origin.clone(), row);
                    }
                    (row, _) => this.push(row),
                },
                |this, part| this.history_tool(turn_id, part),
            );
        }
        if let Some(last) = &mut self.views.state.last_root_turn {
            if first {
                last.history_seen = true;
                last.prompt = prompt;
            } else if !unprompted {
                last.committed_after_prompt |= committed;
            }
        }
    }

    /// Takes the command of the steer that turn `turn` applies next: they
    /// apply in the order they were accepted. Unless its item was `read` the
    /// order is lost, and so it is when none was noted.
    fn next_steer(&mut self, turn: Option<&str>, read: bool) -> Option<String> {
        let turn = turn?;
        let open = self.views.state.open_turns.get_mut(turn)?;
        let steers = open.steers.as_mut()?;
        self.writes.open_turns.insert(turn.to_owned());
        if !read || steers.is_empty() {
            open.steers = None;
            return None;
        }
        Some(steers.remove(0))
    }

    fn history_tool(&mut self, turn_id: Option<&str>, part: &ReadPart) {
        match part {
            ReadPart::Call {
                call_id,
                canonical,
                exposed,
                arguments,
                parent_call_id,
                cell_id,
                subject,
            } => {
                let direct = cell_id.is_none();
                self.call_key(call_id, turn_id.map(str::to_owned), direct, || {
                    let mut tool = tool_row(call_id, canonical, exposed, arguments.as_deref());
                    tool.parent_call_id.clone_from(parent_call_id);
                    tool.cell_id.clone_from(cell_id);
                    if subject.is_some()
                        && !(tool.subject.is_some() && host_owns_subject(canonical, exposed))
                    {
                        tool.subject.clone_from(subject);
                    }
                    tool
                });
            }
            ReadPart::Result { call_id, result } => self.hosted_result(call_id, result),
            _ => {}
        }
    }
}

/// The message that command `id` carries, which started or joined `turn`.
fn message(id: &str, turn: &str) -> Option<Origin> {
    let turn = Some(turn.to_owned());
    RowOrigin::message(id).map(|of| Origin { of, turn })
}
