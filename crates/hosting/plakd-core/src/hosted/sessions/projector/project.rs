//! The one pure projector (spec 02 §2.6). It applies feed records to a
//! session's views, reading only the facade reads a record names, and reads
//! no clock, configuration, environment or event: the same records over the
//! same intents produce the same views, page by page or all at once.

use plakd_wire_types::views::presentation::{ActivityKind, ActivityState, row_bytes};
use plakd_wire_types::views::transcript::{ProcessNotice, ProcessOutcome};
#[cfg(test)]
use plakous::sessions::feed::FeedSeq;
use plakous::sessions::feed::{
    FeedCallerLineage, FeedCancelCause, FeedChange, FeedCommandKind, FeedFact, FeedHeadKind,
    FeedLocator, FeedOperationKind, FeedOperationState, FeedRecord, FeedTurnOutcome,
    FeedWorkflowKind, FeedWorkflowOutcome,
};

use super::compaction_call_id;
use super::intents::ProductIntents;
use super::reads::{
    CallRead, CallTarget, ProjectorReads, ReadActor, ReadItem, ReadPart, ReadRequest, ReadValue,
    ResultRead, TerminalRead, derives_rows, item_reads, operation_read, record_checkpoint,
};
use super::views::{
    Anchored, CallView, Delivery, Lane, LineageStep, OpenTurn, Origin, PauseCause, ProcessTrack,
    RowKey, SessionViews, WorkflowCompletion, WorkflowSettlement,
};
use crate::hosted::projection_text::{
    abandoned_turn_operator_detail, abandoned_turn_operator_line, compact_terminal_subject,
    completed_tool_state, compose_counts_subject, host_owns_subject, projected_tool_subject,
};
use crate::hosted::projection_tool_rows::{projected_tool_row as tool_row, settle_tool_row};
use crate::hosted::sessions::{
    MAX_TRANSCRIPT_BYTES, MAX_TRANSCRIPT_LINES, NoticeScope, ToolItem, TranscriptRow, bound_row,
};

mod commands;
mod effects;
mod nested;
mod tools;
mod turns;
mod workflows;
mod writes;

use super::ViewWrites;
pub use nested::apply_nested;
pub use writes::append_notice;
use writes::{bound_transcript, counted_notices, put_row};

/// The first ordinal of a model round's prose, keyed at the record of the
/// round's provider decision: after any row that record derives itself.
const ROUND_PROSE_ORDINAL: u32 = 1 << 31;

/// The row a pruned read derives instead of the items a compaction removed.
pub const NOT_RETAINED_ROW: &str = "earlier output not retained";

/// Why a projector run could not apply its records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectError {
    /// A read the record names was not performed; run [`super::plan_reads`]
    /// and load it first.
    MissingRead(ReadRequest),
    /// A record of another runtime session.
    ForeignSession,
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingRead(request) => {
                write!(formatter, "projector read not loaded: {request:?}")
            }
            Self::ForeignSession => formatter.write_str("feed record of another runtime session"),
        }
    }
}

impl std::error::Error for ProjectError {}

/// One projector run's result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Projection {
    /// The views after the run.
    pub views: SessionViews,
    /// The writes that turn the stored views into them.
    pub writes: ViewWrites,
    /// Fenced turns whose abandonment this run applied, emitted only after
    /// it wins its CAS.
    pub abandonments: Vec<ProjectedAbandonment>,
}

/// The abandonment of a fenced root turn, from its terminal record: the
/// commit that closed it carries no fact of its own.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectedAbandonment {
    /// Runtime session named by the closing record.
    pub session_id: plakous::model::SessionId,
    /// The fenced turn.
    pub turn_id: plakous::model::TurnId,
    /// What the closure abandoned.
    pub report: plakous::agent::AbandonedTurnReport,
}

/// Applies `records` to `views`. A record at or below the cursor is skipped,
/// so a replayed page changes nothing.
///
/// # Errors
///
/// Refuses a record of another runtime session, or a record whose read was
/// not loaded into `reads`. On error the owned views are dropped; retry from
/// the last committed views, not a partially applied page.
pub fn project(
    mut views: SessionViews,
    intents: &ProductIntents,
    records: &[FeedRecord],
    reads: &dyn ProjectorReads,
) -> Result<Projection, ProjectError> {
    let mut writes = ViewWrites::new(views.cursor);
    let mut abandonments = Vec::new();
    for record in records {
        let header = record.header();
        if header.seq <= views.cursor {
            continue;
        }
        if *views
            .state
            .runtime_session_id
            .get_or_insert(header.session_id)
            != header.session_id
        {
            return Err(ProjectError::ForeignSession);
        }
        let mut projector = TranscriptProjector {
            views: &mut views,
            intents,
            reads,
            record,
            ordinal: 0,
            writes: &mut writes,
            abandonments: &mut abandonments,
            resolved_calls: Vec::new(),
        };
        projector.apply()?;
        // A record can name the same call in both its canonical history and
        // operation facts. Retire tombstones only after all those facts ran.
        for call_id in projector.resolved_calls {
            if views.state.calls.get(&call_id).is_some_and(|call| {
                call.turn_id
                    .as_ref()
                    .is_some_and(|turn| !views.state.open_turns.contains_key(turn))
            }) {
                views.state.calls.remove(&call_id);
            }
        }
        views.cursor = header.seq;
        if views
            .state
            .history_through
            .is_some_and(|through| header.seq.get() >= through)
        {
            views.state.history_through = None;
        }
        bound_transcript(
            &mut views,
            &mut writes,
            &counted_notices(intents, header.seq.get()),
        );
    }
    views.consume_before_retention(intents);
    Ok(Projection {
        views,
        writes,
        abandonments,
    })
}

/// The views of a session whose cursor is behind the feed's retention: the
/// head locator from the current head, counters from zero, the transcript
/// from the head's canonical history tail behind a truncation marker, and the
/// cursor immediately before the retained window, which the normal Records
/// path then applies (including its terminal usage facts).
#[cfg(test)]
#[must_use]
pub(super) fn rebuild_behind_retention(
    lineage: Vec<LineageStep>,
    runtime_session_id: plakous::model::SessionId,
    retained_from: FeedSeq,
    tail: FeedSeq,
    head: FeedLocator,
    history: &[ReadItem],
) -> SessionViews {
    let mut views = SessionViews::empty_with_lineage(lineage);
    views.state.runtime_session_id = Some(runtime_session_id);
    views.state.head = Some(head);
    views.state.retained_from = Some(retained_from.get());
    views.cursor = FeedSeq::new(retained_from.get().saturating_sub(1));
    views.state.history_through = (views.cursor < tail).then_some(tail.get());
    let mut ordinal = 0_u32;
    for (index, item) in history.iter().enumerate() {
        item.project(
            &mut views,
            index as u64,
            None,
            false,
            None,
            |views, row| {
                let key = RowKey::new(tail.get(), Lane::Runtime, ordinal);
                ordinal = ordinal.saturating_add(1);
                put_row(views, key, row);
            },
            |_, _| {},
        );
    }
    views.state.truncated = true;
    bound_transcript(&mut views, &mut ViewWrites::new(tail), &[]);
    views
}

struct TranscriptProjector<'a> {
    views: &'a mut SessionViews,
    intents: &'a ProductIntents,
    reads: &'a dyn ProjectorReads,
    record: &'a FeedRecord,
    ordinal: u32,
    writes: &'a mut ViewWrites,
    abandonments: &'a mut Vec<ProjectedAbandonment>,
    resolved_calls: Vec<String>,
}

impl<'a> TranscriptProjector<'a> {
    fn seq(&self) -> u64 {
        self.record.header().seq.get()
    }

    fn committed_at(&self) -> u64 {
        self.record.header().committed_at_ms
    }

    fn apply(&mut self) -> Result<(), ProjectError> {
        let header = *self.record.header();
        if matches!(header.change, FeedChange::Archived { .. }) {
            self.views.state.archived = true;
            return Ok(());
        }
        if self.views.state.applies_own(&header) {
            if self.views.state.lineage.is_empty() {
                self.views.state.lineage.push(LineageStep {
                    branch_id: header.branch_id,
                    from_seq: 0,
                });
            }
            self.apply_own()?;
        }
        Ok(())
    }

    /// A record on this session's branch: its change and every fact.
    fn apply_own(&mut self) -> Result<(), ProjectError> {
        let header = *self.record.header();
        if let Some(checkpoint_id) = record_checkpoint(self.record) {
            self.views.state.head = Some(FeedLocator {
                session_id: header.session_id,
                branch_id: header.branch_id,
                checkpoint_id,
            });
            self.views.state.head_working = matches!(
                header.change,
                FeedChange::Advanced {
                    head: FeedHeadKind::Working,
                    ..
                }
            );
            self.views.state.released = false;
        } else if matches!(header.change, FeedChange::LeaseReleased { .. }) {
            self.views.state.released = true;
        }
        let mut history = Vec::new();
        let mut terminal = false;
        for fact in self.record.facts() {
            match fact {
                FeedFact::TurnTerminal { .. } => terminal = true,
                FeedFact::HistoryAppended {
                    turn_id: Some(turn),
                    ..
                } => history.push(*turn),
                _ => {}
            }
            self.apply_fact(fact)?;
        }
        // A fenced turn's closure appends history after its terminal, with
        // neither an open turn nor another terminal fact of its own.
        if !terminal
            && let Some(turn) = history
                .into_iter()
                .find(|turn| !self.views.state.open_turns.contains_key(&turn.to_string()))
        {
            self.project_recovery_abandonment(turn)?;
        }
        if !terminal && record_checkpoint(self.record).is_some() && !self.views.state.head_working {
            self.end_recovery_pause();
        }
        Ok(())
    }

    fn read(&self, request: ReadRequest) -> Result<&'a ReadValue, ProjectError> {
        self.reads
            .read(&request)
            .ok_or(ProjectError::MissingRead(request))
    }

    fn call_read(&self, target: CallTarget) -> Result<&'a CallRead, ProjectError> {
        let header = self.record.header();
        let Some(checkpoint) = record_checkpoint(self.record) else {
            return Ok(&CallRead::NotRetained);
        };
        match self.read(ReadRequest::Call {
            branch: header.branch_id,
            checkpoint,
            target,
        })? {
            ReadValue::Call(call) => Ok(call),
            _ => Ok(&CallRead::NotRetained),
        }
    }

    fn apply_fact(&mut self, fact: &FeedFact) -> Result<(), ProjectError> {
        match fact {
            FeedFact::SessionCreated { operation_id, .. } => {
                self.views.state.created_operation_id = Some(operation_id.clone());
                Ok(())
            }
            FeedFact::CommandAccepted {
                command_id,
                kind,
                turn_id,
                ..
            } => {
                self.command_accepted(command_id.as_str(), *kind, *turn_id);
                Ok(())
            }
            FeedFact::CommandRejected {
                command_id,
                kind,
                error,
            } => {
                self.command_rejected(command_id.as_str(), *kind, *error);
                Ok(())
            }
            FeedFact::HistoryAppended {
                turn_id,
                segment,
                first_ordinal,
                count,
                first_entry,
                last_entry,
                tool_results,
            } => {
                let mut chunks = None;
                if derives_rows(*segment)
                    && let Some(checkpoint) = record_checkpoint(self.record)
                {
                    // Validate the entire range before emitting even its first row.
                    chunks = Some(Vec::new());
                    for request in item_reads(
                        self.record.header().branch_id,
                        checkpoint,
                        *first_ordinal,
                        *count,
                        *first_entry,
                        *last_entry,
                    ) {
                        match (&mut chunks, self.read(request)?) {
                            (Some(chunks), ReadValue::Items(Some(items))) => {
                                chunks.push(items.as_slice());
                            }
                            _ => chunks = None,
                        }
                    }
                    if chunks.is_none() {
                        self.push(TranscriptRow::info(NoticeScope::Session, NOT_RETAINED_ROW));
                    }
                }
                let turn = turn_id.map(|turn| turn.to_string());
                self.history(turn.as_deref(), *first_ordinal, *segment, chunks);
                for call_id in tool_results {
                    self.tool_result(*call_id, turn.clone())?;
                }
                Ok(())
            }
            FeedFact::OperationAdvanced {
                operation_id,
                turn_id,
                kind,
                state,
            } => self.operation(
                *operation_id,
                turn_id.map(|turn| turn.to_string()),
                kind,
                *state,
            ),
            FeedFact::TurnTerminal {
                turn_id,
                command_id,
                outcome,
                steering_settled_unapplied,
                usage,
                ..
            } => {
                self.turn_terminal(
                    *turn_id,
                    command_id.as_str(),
                    *outcome,
                    *steering_settled_unapplied,
                )?;
                // An inherited terminal stays on its source's ledger.
                if self.views.state.branch() == Some(self.record.header().branch_id) {
                    self.views.state.usage.record(usage);
                }
                Ok(())
            }
            FeedFact::WorkflowAdmitted {
                workflow_id,
                operation_id,
                kind,
            } => {
                self.workflow_admitted(workflow_id.as_bytes(), operation_id.as_ref(), *kind);
                Ok(())
            }
            FeedFact::WorkflowSettled {
                workflow_id,
                operation_id,
                kind,
                outcome,
            } => {
                self.workflow_settled(
                    workflow_id.as_bytes(),
                    operation_id.as_deref(),
                    *kind,
                    *outcome,
                );
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn settle(tool: &mut ToolItem, result: &ResultRead) {
    settle_tool_row(tool, result.succeeded, &result.text);
}

fn workflow_hex(bytes: &[u8]) -> String {
    plakous::model::hex_lower(bytes)
}

const fn compact_pass_label(pass: plakous::sessions::feed::FeedCompactPass) -> &'static str {
    match pass {
        plakous::sessions::feed::FeedCompactPass::Native => "native",
        plakous::sessions::feed::FeedCompactPass::Summary => "summary",
        plakous::sessions::feed::FeedCompactPass::Placeholders => "placeholders",
        plakous::sessions::feed::FeedCompactPass::ReplayOmission => "replay omission",
        plakous::sessions::feed::FeedCompactPass::Residency => "residency",
        _ => "compaction",
    }
}

/// The `snake_case` spelling of a recorded refusal kind.
fn control_error_label(kind: plakous::agent::ControlErrorKind) -> String {
    let debug = format!("{kind:?}");
    let mut label = String::with_capacity(debug.len() + 4);
    for (index, character) in debug.chars().enumerate() {
        if character.is_ascii_uppercase() {
            if index > 0 {
                label.push('_');
            }
            label.push(character.to_ascii_lowercase());
        } else {
            label.push(character);
        }
    }
    label
}

/// A refusal no retry of the same command can pass: it pauses the queue.
fn session_wide(error: &str) -> bool {
    matches!(
        error,
        "storage_pressure" | "ledger_full" | "shutdown" | "internal" | "reclaimed"
    )
}

#[cfg(test)]
mod image_row_tests {
    use super::*;
    use crate::hosted::sessions::projector::MailCommand;

    #[test]
    fn a_user_item_with_images_is_one_row_with_a_chip_line_per_image() {
        let item = ReadItem {
            actor: ReadActor::User,
            harness_authored: false,
            parts: vec![
                ReadPart::Text("what is this?".to_owned()),
                ReadPart::Image(crate::hosted::sessions::image_chip(
                    "image/png",
                    412 * 1024,
                    Some((1280, 720)),
                )),
                ReadPart::Image(crate::hosted::sessions::image_chip(
                    "image/webp",
                    2 * 1024 * 1024,
                    None,
                )),
            ],
        };
        let mut rows = Vec::new();
        let prompt = item.project(&mut rows, 0, Some(7), true, None, Vec::push, |_, _| {
            panic!("unexpected tool")
        });
        assert_eq!(prompt, None);
        assert_eq!(
            rows,
            [TranscriptRow::User {
                text: "what is this?\n[image: png 1280x720 412 KB]\n[image: webp 2.0 MB]"
                    .to_owned(),
                sent_at_ms: Some(7),
            }]
        );
    }

    /// The notice ends the text, and the pictures follow it.
    #[test]
    fn the_notice_of_a_move_is_no_part_of_a_message_with_images() {
        let notice = crate::orchestration::tree::account_notice("claude", "claude/next");
        for (words, shown) in [
            ("look", "look\n[image: png 1x1 1 KB]"),
            ("", "[image: png 1x1 1 KB]"),
        ] {
            let item = ReadItem {
                actor: ReadActor::User,
                harness_authored: false,
                parts: vec![
                    ReadPart::Text(format!("{words}{notice}")),
                    ReadPart::Image("[image: png 1x1 1 KB]".to_owned()),
                ],
            };
            let mut rows = Vec::new();
            item.project(&mut rows, 0, None, true, None, Vec::push, |_, _| {});
            assert_eq!(rows, [TranscriptRow::user(shown)]);
        }
    }

    /// The host's record of the one command, which carries message m1.
    fn sent(text: &str) -> ProductIntents {
        ProductIntents {
            mail: vec![MailCommand {
                command_id: "prompt".to_owned(),
                text: text.to_owned(),
                mail: vec![vec!["m1".to_owned()]],
                steer: false,
            }],
            ..ProductIntents::default()
        }
    }

    fn mail(purpose: &str, body: &str) -> String {
        let frame = crate::hosted::projection_text::CHILD_MAIL_FRAME;
        let body = body.replace('"', "&quot;");
        format!(
            "\n\n{frame}\n\n<child_message message_id=\"m1\" from=\"c1\" purpose=\"{purpose}\">\n{body}\n</child_message>"
        )
    }

    /// The rows of an item that the turn of command `prompt` starts with.
    fn rows(
        intents: &ProductIntents,
        actor: ReadActor,
        parts: Vec<ReadPart>,
    ) -> Vec<TranscriptRow> {
        let item = ReadItem {
            actor,
            harness_authored: false,
            parts,
        };
        let mail = intents.mail_in(Some("prompt"), &item);
        let mut rows = Vec::new();
        item.project(&mut rows, 0, None, true, mail, Vec::push, |_, _| {});
        rows
    }

    /// So does the mail of sub-agents that a message took along.
    #[test]
    fn mail_is_no_part_of_a_message_with_images() {
        let notice = crate::orchestration::tree::account_notice("claude", "claude/next");
        for (words, shown) in [
            ("look", "look\n[image: png 1x1 1 KB]"),
            ("", "[image: png 1x1 1 KB]"),
        ] {
            let text = format!("{words}{}", mail("finding", "stale"));
            for notice in ["", &notice] {
                let parts = vec![
                    ReadPart::Text(format!("{text}{notice}")),
                    ReadPart::Image("[image: png 1x1 1 KB]".to_owned()),
                ];
                let line = TranscriptRow::info(NoticeScope::Tree, "finding · #c1 · stale");
                assert_eq!(
                    rows(&sent(&text), ReadActor::User, parts),
                    [TranscriptRow::user(shown), line]
                );
            }
        }
    }

    /// A result that a message took along reads as one line, in which what the
    /// agent said does not pass for what the host knows.
    #[test]
    fn a_result_in_a_message_tells_what_the_host_knows_from_what_the_agent_said() {
        for (rest, shown) in [
            (
                r#""status":"completed","output":"a \"pear\"""#,
                "completed · said: a \"pear\"",
            ),
            (
                r#""status":"completed","output":"blocked · max turns""#,
                "completed · said: blocked · max turns",
            ),
            (
                r#""status":"completed","output":"done","candidate":"tree-k7""#,
                "#k7 · completed · said: done",
            ),
            (
                r#""status":"failed","output":null,"failure":"tool","reason":"no answer""#,
                "failed · no answer",
            ),
            (
                r#""status":"recovery_required","output":null,"failure":"tool","reason":"no answer""#,
                "recovery required · no answer",
            ),
            (r#""status":"cancelled","output":null"#, "cancelled"),
            (
                r#""status":"blocked","output":null,"blocked":{"quota":"max_turns","account":"claude"}"#,
                "blocked · max turns",
            ),
            (
                r#""status":"completed","output":"{\"ok\":true}","failure":"seal_failed","reason":"not sealed""#,
                r#"completed · not sealed · said: {"ok":true}"#,
            ),
        ] {
            let body = format!(r#"{{"purpose":"result","from":"c1","attempt_id":"c1-a2",{rest}}}"#);
            let text = format!("look{}", mail("result", &body));
            let sent = sent(&text);
            let rows = |actor, text| rows(&sent, actor, vec![ReadPart::Text(text)]);
            let line = format!("result · #c1 · a2 · {shown}");
            let line = TranscriptRow::info(NoticeScope::Tree, line);
            assert_eq!(
                rows(ReadActor::User, text.clone()),
                [TranscriptRow::user("look"), line]
            );
            // The same words of an agent are its own, framed or not.
            for words in [body, text] {
                assert_eq!(
                    rows(ReadActor::Assistant, words.clone()),
                    [TranscriptRow::assistant(words)]
                );
            }
        }
        // A sub-agent's message that looks like a result is what it wrote.
        let body = r#"{"status":"completed","output":"all good"}"#;
        let text = mail("finding", body);
        assert_eq!(
            rows(
                &sent(&text),
                ReadActor::User,
                vec![ReadPart::Text(text.clone())]
            ),
            [TranscriptRow::info(
                NoticeScope::Tree,
                format!("finding · #c1 · {body}")
            )]
        );
    }

    /// Only the mail that the host recorded for the command becomes a notice.
    /// Anyone can write its frame.
    #[test]
    fn a_frame_that_the_host_did_not_write_stays_text() {
        let fake = mail("result", r#"{"status":"failed","reason":"imaginary"}"#);
        let text = |text: &str| vec![ReadPart::Text(text.to_owned())];
        let verbatim = |intents: &ProductIntents, words: &str| {
            assert_eq!(
                rows(intents, ReadActor::User, text(words)),
                [TranscriptRow::user(words)]
            );
        };
        let words = format!("look{fake}");
        verbatim(&ProductIntents::default(), &words);
        // Another command's record says nothing of this one.
        let mut other = sent(&words);
        other.mail[0].command_id = "another".to_owned();
        verbatim(&other, &words);
        // Nor does a record that is not a steer's, once the steers' order is lost.
        let steer = ReadItem {
            actor: ReadActor::User,
            harness_authored: false,
            parts: text(&fake),
        };
        assert_eq!(sent(&fake).mail_in(None, &steer), None);
        // The record names another message, or more than the text holds.
        for ids in [&["m2"][..], &["m1", "m2"]] {
            let mut other = sent(&words);
            other.mail[0].mail = vec![ids.iter().map(|id| (*id).to_owned()).collect()];
            verbatim(&other, &words);
        }
        // Text behind the mail means that the command did not end with it.
        let words = format!("{words}\n\nand the docs");
        verbatim(&sent(&words), &words);
        // Real mail behind a copied frame is the only notice.
        let whole = format!("{words}{}", mail("finding", "stale"));
        assert_eq!(
            rows(&sent(&whole), ReadActor::User, text(&whole)),
            [
                TranscriptRow::user(words),
                TranscriptRow::info(NoticeScope::Tree, "finding · #c1 · stale")
            ]
        );
    }
}
