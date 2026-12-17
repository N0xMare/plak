#![allow(clippy::unwrap_used, reason = "unit tests")]

use std::collections::{BTreeMap, BTreeSet};

use plakous::agent::{AbandonedTurnClaim, AbandonmentCause, AgentErrorKind, CommandId, TurnUsage};
use plakous::model::{
    BranchId, CallId, CheckpointId, FinishReason, HistorySegmentKind, SessionId,
    SessionWorkflowRootId, ToolName, TurnId, TurnOrigin,
};
use plakous::sessions::feed::{
    FeedBranchTransition, FeedCallerLineage, FeedCancelCause, FeedChange, FeedCommandKind,
    FeedCompactPass, FeedCompactReason, FeedFact, FeedHeader, FeedLocator, FeedOperationKind,
    FeedOperationState, FeedRecord, FeedSeq, FeedTurnOutcome, FeedWorkflowKind,
    FeedWorkflowOutcome,
};
use plakous::sessions::{AgentSessions, SessionLocator};
use proptest::prelude::*;

use super::*;
use crate::hosted::sessions::{
    NoticeScope, ProductCompactReason, SessionWorkflowKind, TranscriptRow,
};

#[cfg(test)]
mod perf_commit;
mod wake_continuation;

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn id<T: std::str::FromStr>(n: u64) -> T
where
    T::Err: std::fmt::Debug,
{
    uuid(n).parse().unwrap()
}

/// A synthetic session feed with every read its records name.
struct Feed {
    session: SessionId,
    branch: BranchId,
    seq: u64,
    next_id: u64,
    head: CheckpointId,
    ordinal: u64,
    records: Vec<FeedRecord>,
    reads: ReadCache,
    intents: ProductIntents,
}

/// What one record's facts need read.
#[derive(Default)]
struct Reads {
    items: Vec<(usize, Option<Vec<ReadItem>>)>,
    calls: Vec<(CallTarget, CallRead)>,
    terminals: Vec<(TurnId, TerminalRead)>,
}

impl Feed {
    fn new() -> Self {
        Self::new_for(id(1))
    }

    fn new_for(session: SessionId) -> Self {
        let mut feed = Self {
            session,
            branch: id(2),
            seq: 0,
            next_id: 100,
            head: id(3),
            ordinal: 0,
            records: Vec::new(),
            reads: ReadCache::default(),
            intents: ProductIntents::default(),
        };
        let genesis = feed.head;
        feed.push(
            feed.branch,
            &serde_json::json!({"created": {"genesis": genesis.to_string(), "revision": 1, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}),
            genesis,
            vec![FeedFact::SessionCreated {
                operation_id: "plak:create:s1".to_owned(),
                seeded: false,
            }],
            Reads::default(),
        );
        feed
    }

    fn fresh(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn push(
        &mut self,
        branch: BranchId,
        change: &serde_json::Value,
        checkpoint: CheckpointId,
        facts: Vec<FeedFact>,
        reads: Reads,
    ) {
        self.seq += 1;
        let header: FeedHeader = serde_json::from_value(serde_json::json!({
            "session_id": self.session.to_string(),
            "seq": self.seq,
            "branch_id": branch.to_string(),
            "committed_at_ms": 1_000 * self.seq,
            "change": change,
        }))
        .unwrap();
        let record = FeedRecord::from_store(header, facts);
        for (fact_index, items) in reads.items {
            let FeedFact::HistoryAppended {
                first_ordinal,
                count,
                first_entry,
                last_entry,
                ..
            } = &record.facts()[fact_index]
            else {
                panic!("items read for a non-history fact");
            };
            let mut rest = items;
            for request in reads::item_reads(
                branch,
                checkpoint,
                *first_ordinal,
                *count,
                *first_entry,
                *last_entry,
            ) {
                let ReadRequest::Items { count, .. } = request else {
                    unreachable!("item reads are items");
                };
                let chunk = rest.as_mut().map(|rest| {
                    let tail = rest
                        .split_off((usize::try_from(count).unwrap_or(usize::MAX)).min(rest.len()));
                    std::mem::replace(rest, tail)
                });
                self.reads.insert(request, ReadValue::Items(chunk));
            }
        }
        for (target, call) in reads.calls {
            self.reads.insert(
                ReadRequest::Call {
                    branch,
                    checkpoint,
                    target,
                },
                ReadValue::Call(call),
            );
        }
        for (turn_id, terminal) in reads.terminals {
            self.reads.insert(
                ReadRequest::Terminal {
                    branch,
                    checkpoint,
                    turn_id,
                },
                ReadValue::Terminal(terminal),
            );
        }
        for request in plan_reads(&record) {
            assert!(
                self.reads.read(&request).is_some(),
                "the corpus provides every planned read: {request:?}"
            );
        }
        // An unresolved terminal or a history record that may close one
        // asks for an abandonment report. Tests supply it when present.
        let has_terminal = record
            .facts()
            .iter()
            .any(|fact| matches!(fact, FeedFact::TurnTerminal { .. }));
        for fact in record.facts() {
            let turn_id = match fact {
                FeedFact::HistoryAppended {
                    turn_id: Some(turn_id),
                    ..
                } if !has_terminal => *turn_id,
                FeedFact::TurnTerminal {
                    turn_id,
                    outcome: FeedTurnOutcome::RecoveryRequired,
                    ..
                } => *turn_id,
                _ => continue,
            };
            let request = ReadRequest::Abandoned {
                branch,
                checkpoint,
                turn_id,
            };
            if self.reads.read(&request).is_none() {
                self.reads.insert(request, ReadValue::Abandoned(None));
            }
        }
        self.records.push(record);
    }

    /// One commit on `branch` advancing its head.
    fn advance(&mut self, facts: Vec<FeedFact>, reads: Reads) {
        let branch = self.branch;
        self.advance_on(branch, facts, reads);
    }

    fn advance_on(&mut self, branch: BranchId, facts: Vec<FeedFact>, reads: Reads) {
        let parent = self.head;
        let checkpoint = id(self.fresh());
        self.head = checkpoint;
        let revision = self.seq + 1;
        self.push(
            branch,
            &serde_json::json!({"advanced": {
                "parent": parent.to_string(),
                "checkpoint": checkpoint.to_string(),
                "revision": revision,
                "head": "quiescent",
            }}),
            checkpoint,
            facts,
            reads,
        );
    }

    fn history(
        &mut self,
        turn_id: Option<TurnId>,
        segment: HistorySegmentKind,
        items: Vec<ReadItem>,
        tool_results: Vec<CallId>,
    ) -> (FeedFact, Option<Vec<ReadItem>>) {
        let count = items.len().max(1) as u64;
        let first_ordinal = self.ordinal;
        self.ordinal += count;
        (
            FeedFact::HistoryAppended {
                turn_id,
                segment,
                first_ordinal,
                count,
                first_entry: id(self.fresh()),
                last_entry: id(self.fresh()),
                tool_results,
            },
            Some(items),
        )
    }

    /// One commit appending `items`, whose results answer `results`.
    fn append(
        &mut self,
        turn_id: Option<TurnId>,
        segment: HistorySegmentKind,
        items: Vec<ReadItem>,
        results: Vec<(CallId, CallRead)>,
    ) {
        let tool_results = results.iter().map(|(call, _)| *call).collect();
        let (fact, items) = self.history(turn_id, segment, items, tool_results);
        self.advance(
            vec![fact],
            Reads {
                items: vec![(0, items)],
                calls: results
                    .into_iter()
                    .map(|(call, read)| (CallTarget::Call(call), read))
                    .collect(),
                ..Reads::default()
            },
        );
    }

    /// One commit accepting root command `command_id` with its prompt.
    fn begin_turn(
        &mut self,
        turn_id: TurnId,
        command_id: &str,
        sequence: u64,
        origin: TurnOrigin,
        text: &str,
    ) {
        let (prompt, items) = self.history(
            Some(turn_id),
            HistorySegmentKind::Conversation,
            vec![text_item(ReadActor::User, text)],
            Vec::new(),
        );
        self.advance(
            vec![root_accepted(command_id, turn_id, sequence, origin), prompt],
            Reads {
                items: vec![(1, items)],
                ..Reads::default()
            },
        );
    }
}

fn root_accepted(command_id: &str, turn_id: TurnId, sequence: u64, origin: TurnOrigin) -> FeedFact {
    FeedFact::CommandAccepted {
        command_id: CommandId::new(command_id).unwrap(),
        kind: FeedCommandKind::Root { origin },
        turn_id: Some(turn_id),
        sequence,
        operation_id: None,
    }
}

#[derive(Clone, Copy, Debug)]
enum End {
    Completed,
    Failed,
    QuotaExceeded,
    ContextCapacity,
    Interrupted,
    Abandoned,
    RecoveryRequired,
}

#[derive(Clone, Debug)]
enum Step {
    Turn {
        host_wake: bool,
        submitted: bool,
        tools: u8,
        nested_duplicate: bool,
        steer: bool,
        end: End,
    },
    Compact {
        compacted: bool,
        scheduled: bool,
    },
    Rejected,
    Release,
    Process {
        terminal: bool,
    },
}

fn text_item(actor: ReadActor, text: &str) -> ReadItem {
    ReadItem {
        actor,
        harness_authored: false,
        parts: vec![ReadPart::Text(text.to_owned())],
    }
}

fn assistant_item(parts: Vec<ReadPart>) -> ReadItem {
    ReadItem {
        actor: ReadActor::Assistant,
        harness_authored: false,
        parts,
    }
}

const LS_ARGUMENTS: &str = r#"{"command":"ls -la"}"#;

/// The scripted `bash` call's read, with its result once committed.
fn bash_read(arguments: Option<&str>, result: Option<(bool, &str)>) -> CallRead {
    CallRead::Tool {
        canonical: "process_session_start".to_owned(),
        exposed: "bash".to_owned(),
        arguments: arguments.map(str::to_owned),
        result: result.map(|(succeeded, text)| ResultRead {
            succeeded,
            text: text.to_owned(),
        }),
    }
}

/// The scripted `bash` call's block in its response.
fn bash_call_part(call: CallId) -> ReadPart {
    ReadPart::Call {
        call_id: call.to_string(),
        canonical: "process_session_start".to_owned(),
        exposed: "bash".to_owned(),
        arguments: Some(LS_ARGUMENTS.to_owned()),
        parent_call_id: None,
        cell_id: None,
        subject: None,
    }
}

/// An operator-prompted root turn with `tools` direct calls.
const fn prompt(tools: u8, end: End) -> Step {
    Step::Turn {
        host_wake: false,
        submitted: true,
        tools,
        nested_duplicate: false,
        steer: false,
        end,
    }
}

/// Recomputes the stored row bytes after a test edits rows directly.
fn recount_row_bytes(views: &mut SessionViews) {
    views.state.row_bytes = views
        .rows
        .values()
        .map(|row| plakd_wire_types::views::presentation::row_bytes(row) as u64)
        .sum();
}

/// Fills the transcript line bound with retained rows at `anchor`.
fn fill_to_bound(views: &mut SessionViews, anchor: u64) {
    for ordinal in 0..crate::hosted::sessions::MAX_TRANSCRIPT_LINES {
        views.rows.insert(
            RowKey::new(anchor, Lane::Runtime, u32::try_from(ordinal).unwrap()),
            TranscriptRow::assistant("retained output"),
        );
    }
    recount_row_bytes(views);
}

fn effect(
    operation_id: u64,
    turn_id: TurnId,
    call_id: CallId,
    lineage: FeedCallerLineage,
    state: FeedOperationState,
) -> FeedFact {
    FeedFact::OperationAdvanced {
        operation_id,
        turn_id: Some(turn_id),
        kind: FeedOperationKind::Effect {
            call_id,
            exposed_name: ToolName::new("bash").unwrap(),
            lineage,
            subject: Some("ls -la".to_owned()),
        },
        state,
    }
}

fn apply_step(feed: &mut Feed, step: &Step) {
    match *step {
        Step::Turn {
            host_wake,
            submitted,
            tools,
            nested_duplicate,
            steer,
            end,
        } => turn(
            feed,
            host_wake,
            submitted,
            tools,
            nested_duplicate,
            steer,
            end,
        ),
        Step::Compact {
            compacted,
            scheduled,
        } => {
            let n = feed.fresh();
            let workflow_id =
                SessionWorkflowRootId::new([u8::try_from(n % 250).unwrap() + 1; 32]).unwrap();
            let operation_id = format!("plak:compact:{n}");
            if scheduled {
                feed.intents.workflow_requests.push(WorkflowRequest {
                    operation_id: operation_id.clone(),
                    kind: SessionWorkflowKind::Compact(ProductCompactReason::Scheduled),
                    source_locator: SessionLocator::new(feed.session, feed.branch, feed.head),
                });
            }
            let kind = FeedWorkflowKind::Compact {
                reason: FeedCompactReason::Endpoint,
            };
            feed.advance(
                vec![FeedFact::WorkflowAdmitted {
                    workflow_id,
                    operation_id: Some(operation_id.clone()),
                    kind,
                }],
                Reads::default(),
            );
            let locator = FeedLocator {
                session_id: feed.session,
                branch_id: feed.branch,
                checkpoint_id: feed.head,
            };
            let outcome = if compacted {
                FeedWorkflowOutcome::Compacted {
                    source: locator,
                    target: locator,
                    pass: FeedCompactPass::Summary,
                    selected_segments: 3,
                    tokens_before: 199_700,
                    tokens_after: 12_400,
                }
            } else {
                FeedWorkflowOutcome::NoEligibleRange
            };
            let (summary, _) = feed.history(
                None,
                HistorySegmentKind::Compaction,
                vec![ReadItem {
                    actor: ReadActor::Other,
                    harness_authored: true,
                    parts: vec![ReadPart::Compaction],
                }],
                Vec::new(),
            );
            feed.advance(
                vec![
                    summary,
                    FeedFact::WorkflowSettled {
                        workflow_id,
                        operation_id: Some(operation_id),
                        kind,
                        outcome,
                    },
                ],
                Reads::default(),
            );
        }
        Step::Rejected => {
            let n = feed.fresh();
            feed.advance(
                vec![FeedFact::CommandRejected {
                    command_id: CommandId::new(format!("cmd-{n}")).unwrap(),
                    kind: FeedCommandKind::Root {
                        origin: TurnOrigin::UserPrompt,
                    },
                    error: plakous::agent::ControlErrorKind::StoragePressure,
                }],
                Reads::default(),
            );
        }
        Step::Release => {
            let head = feed.head;
            let branch = feed.branch;
            feed.push(
                branch,
                &serde_json::json!({"lease_released": {"head": head.to_string(), "fence": 7}}),
                head,
                Vec::new(),
                Reads::default(),
            );
        }
        Step::Process { terminal } => {
            process_session(feed, terminal.then_some("echo done"));
        }
    }
}

/// A process session job 7 dispatched, and when `command` is named, exited
/// with code 0 running it.
fn process_session(feed: &mut Feed, command: Option<&str>) {
    let operation_id = feed.fresh();
    let fact = |state| FeedFact::OperationAdvanced {
        operation_id,
        turn_id: None,
        kind: FeedOperationKind::ProcessSession {
            job_number: Some(7),
        },
        state,
    };
    feed.advance(vec![fact(FeedOperationState::Dispatched)], Reads::default());
    let Some(command) = command else {
        return;
    };
    feed.advance(
        vec![fact(FeedOperationState::Completed)],
        Reads {
            calls: vec![(
                CallTarget::Operation(operation_id),
                CallRead::Job {
                    number: Some(7),
                    command: Some(command.to_owned()),
                    end: Some(JobEnd {
                        stopped: false,
                        exit_code: Some(0),
                    }),
                },
            )],
            ..Reads::default()
        },
    );
}

#[allow(clippy::fn_params_excessive_bools, reason = "one scripted turn")]
fn turn(
    feed: &mut Feed,
    host_wake: bool,
    submitted: bool,
    tools: u8,
    nested_duplicate: bool,
    steer: bool,
    end: End,
) {
    let n = feed.fresh();
    let turn_id: TurnId = id(n);
    let command_id = format!("cmd-{n}");
    if submitted && !host_wake {
        feed.intents.submissions.push(Submission {
            command_id: command_id.clone(),
            kind: SubmissionKind::RootStart,
            queue_item_id: format!("item-{n}"),
            queue_item_revision: 1,
            target_turn_id: None,
            canonical_command: format!("prompt {n}"),
            submitted_at_ms: 40 + n,
        });
    }
    let origin = if host_wake {
        TurnOrigin::HostWake
    } else {
        TurnOrigin::UserPrompt
    };
    feed.begin_turn(turn_id, &command_id, n, origin, &format!("prompt {n}"));
    let calls: Vec<(u64, CallId)> = (0..tools)
        .map(|_| {
            let call = feed.fresh();
            (feed.fresh(), id(call))
        })
        .collect();
    let mut parts = vec![
        ReadPart::Reasoning(format!("thinking {n}")),
        ReadPart::Text(format!("answer {n}")),
    ];
    let mut reads = Reads::default();
    for (operation, call) in &calls {
        parts.push(bash_call_part(*call));
        reads.calls.push((
            CallTarget::Operation(*operation),
            bash_read(Some(LS_ARGUMENTS), None),
        ));
    }
    let (response, response_items) = feed.history(
        Some(turn_id),
        HistorySegmentKind::Conversation,
        vec![assistant_item(parts)],
        Vec::new(),
    );
    reads.items.push((0, response_items));
    let mut facts = vec![response];
    for (operation, call) in &calls {
        facts.push(effect(
            *operation,
            turn_id,
            *call,
            FeedCallerLineage::Direct,
            FeedOperationState::Dispatched,
        ));
    }
    // A Code Cell nested call shows twice: its edge and its execution
    // effect, under one call id.
    let nested = nested_duplicate.then(|| {
        let call: CallId = id(feed.fresh());
        (call, feed.fresh(), feed.fresh(), feed.fresh())
    });
    let nested_effects = |state, facts: &mut Vec<FeedFact>, reads: &mut Reads| {
        let Some((call, cell_operation, edge, execution)) = nested else {
            return;
        };
        let lineage = FeedCallerLineage::LocalProgrammatic {
            evaluation_operation_id: cell_operation,
            parent_call_id: None,
            cell_id: "cell-1".to_owned(),
            request_sequence: 1,
            depth: 1,
        };
        for operation in [edge, execution] {
            facts.push(effect(operation, turn_id, call, lineage.clone(), state));
            reads.calls.push((
                CallTarget::Operation(operation),
                CallRead::Nested {
                    name: "read_file".to_owned(),
                    arguments: Some(r#"{"path":"a.rs"}"#.to_owned()),
                },
            ));
        }
    };
    nested_effects(FeedOperationState::Dispatched, &mut facts, &mut reads);
    feed.advance(facts, reads);
    if steer {
        let operation = feed.fresh();
        feed.advance(
            vec![FeedFact::CommandAccepted {
                command_id: CommandId::new(format!("steer-{n}")).unwrap(),
                kind: FeedCommandKind::Steer,
                turn_id: Some(turn_id),
                sequence: n + 1,
                operation_id: Some(operation),
            }],
            Reads::default(),
        );
    }
    let mut reads = Reads::default();
    let mut facts = Vec::new();
    if matches!(end, End::Completed | End::Failed) && !calls.is_empty() {
        let (results, items) = feed.history(
            Some(turn_id),
            HistorySegmentKind::ToolExchange,
            vec![ReadItem {
                actor: ReadActor::Other,
                harness_authored: false,
                parts: Vec::new(),
            }],
            calls.iter().map(|(_, call)| *call).collect(),
        );
        facts.push(results);
        reads.items.push((0, items));
        for (index, (operation, call)) in calls.iter().enumerate() {
            let output = format!("output {index}");
            let tool = bash_read(Some(LS_ARGUMENTS), Some((index % 2 == 0, &output)));
            reads.calls.push((CallTarget::Call(*call), tool.clone()));
            reads.calls.push((CallTarget::Operation(*operation), tool));
            facts.push(effect(
                *operation,
                turn_id,
                *call,
                FeedCallerLineage::Direct,
                FeedOperationState::Completed,
            ));
        }
    }
    nested_effects(FeedOperationState::Completed, &mut facts, &mut reads);
    if matches!(end, End::Completed) {
        let mut answers = vec![(
            HistorySegmentKind::Conversation,
            ReadActor::Assistant,
            format!("done {n}"),
        )];
        if steer {
            let steer = (
                HistorySegmentKind::Steering,
                ReadActor::User,
                format!("steer {n}"),
            );
            answers.insert(0, steer);
        }
        for (segment, actor, text) in answers {
            let (fact, items) = feed.history(
                Some(turn_id),
                segment,
                vec![text_item(actor, &text)],
                Vec::new(),
            );
            reads.items.push((facts.len(), items));
            facts.push(fact);
        }
    }
    let failed = |reads: &mut Reads, text: String, model_kind, context| {
        reads.terminals.push((turn_id, TerminalRead::Failed(text)));
        FeedTurnOutcome::Failed {
            kind: AgentErrorKind::Model,
            model_kind,
            context,
        }
    };
    let outcome = match end {
        End::Completed => FeedTurnOutcome::Completed {
            finish: FinishReason::Stop,
        },
        End::Failed => failed(
            &mut reads,
            format!("agent turn failed: boom {n}"),
            None,
            None,
        ),
        End::QuotaExceeded => failed(
            &mut reads,
            format!("agent turn failed: weekly limit {n}"),
            Some(plakous::model::ModelErrorKind::QuotaExceeded),
            None,
        ),
        End::ContextCapacity => failed(
            &mut reads,
            "context capacity exceeded".to_owned(),
            None,
            Some(
                serde_json::from_value(serde_json::json!({
                    "withheld": false,
                    "remedy": "compact",
                }))
                .unwrap(),
            ),
        ),
        End::Interrupted => FeedTurnOutcome::Cancelled {
            cause: FeedCancelCause::Requested,
        },
        End::Abandoned => FeedTurnOutcome::Cancelled {
            cause: FeedCancelCause::Abandoned {
                claim: AbandonedTurnClaim::ModelRequest,
                cause: AbandonmentCause::ProcessLost,
                model_round_completed: false,
                tool_round_completed: false,
            },
        },
        End::RecoveryRequired => FeedTurnOutcome::RecoveryRequired,
    };
    facts.push(FeedFact::TurnTerminal {
        turn_id,
        command_id: CommandId::new(command_id).unwrap(),
        outcome,
        closed_exchange: true,
        steering_settled_unapplied: false,
        usage: TurnUsage::default(),
    });
    feed.advance(facts, reads);
}

fn feed_of(steps: &[Step]) -> Feed {
    let mut feed = Feed::new();
    for step in steps {
        apply_step(&mut feed, step);
    }
    feed
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (any::<bool>(), any::<bool>(), 0_u8..4, any::<bool>(), any::<bool>(), 0_u8..5).prop_map(
            |(host_wake, submitted, tools, nested_duplicate, steer, end)| Step::Turn {
                host_wake,
                submitted,
                tools,
                nested_duplicate,
                steer,
                end: match end {
                    0 => End::Completed,
                    1 => End::Failed,
                    2 => End::Interrupted,
                    3 => End::Abandoned,
                    _ => End::RecoveryRequired,
                },
            }
        ),
        2 => (any::<bool>(), any::<bool>())
            .prop_map(|(compacted, scheduled)| Step::Compact { compacted, scheduled }),
        1 => Just(Step::Rejected),
        1 => Just(Step::Release),
        1 => any::<bool>().prop_map(|terminal| Step::Process { terminal }),
    ]
}

fn project_all(feed: &Feed) -> Projection {
    project(
        SessionViews::empty(),
        &feed.intents,
        &feed.records,
        &feed.reads,
    )
    .unwrap()
}

#[test]
fn line_answers_match_the_cache_including_duplicate_keys() {
    let feed = feed_of(&[prompt(1, End::Completed)]);
    let expected = project_all(&feed);
    let mut answers: Vec<_> = feed.reads.into_iter().rev().collect();
    let request = answers
        .iter()
        .find(|(key, _)| matches!(key, ReadRequest::Items { .. }))
        .unwrap()
        .0;
    answers.insert(0, (request, ReadValue::Items(None)));
    let actual = project(
        SessionViews::empty(),
        &feed.intents,
        &feed.records,
        &answers,
    )
    .unwrap();
    assert_eq!(actual, expected);
}

/// Terminal usage is fact-derived: a rebuild reports each terminal's usage
/// identically, a replay reports none, and the session ledger sums every
/// terminal once, keeping a partial cost partial.
#[test]
fn terminal_usage_is_fact_derived_and_the_ledger_sums_it_once() {
    let mut feed = Feed::new();
    let terminal = |turn: u64, outcome, usage: TurnUsage| FeedFact::TurnTerminal {
        turn_id: id(turn),
        command_id: CommandId::new(format!("usage-{turn}")).unwrap(),
        outcome,
        closed_exchange: false,
        steering_settled_unapplied: false,
        usage,
    };
    let abandoned = FeedTurnOutcome::Cancelled {
        cause: FeedCancelCause::Abandoned {
            claim: AbandonedTurnClaim::ModelRequest,
            cause: AbandonmentCause::ProcessLost,
            model_round_completed: false,
            tool_round_completed: false,
        },
    };
    let completed = FeedTurnOutcome::Completed {
        finish: FinishReason::Stop,
    };
    let priced = plakous::model::Usage::new(1_000, 200, 50, 400, 30).with_cost_micros(Some(2_500));
    let priced = TurnUsage::new(priced, 3, 3, 1).unwrap();
    let unpriced = TurnUsage::new(plakous::model::Usage::new(10, 2, 0, 0, 0), 2, 1, 0).unwrap();
    feed.advance(vec![terminal(91, abandoned, priced)], Reads::default());
    feed.advance(vec![terminal(92, completed, unpriced)], Reads::default());
    let live = project_all(&feed);
    assert_eq!(
        live.terminal_usages
            .iter()
            .map(|usage| (usage.turn_id, usage.committed_at_ms, usage.usage))
            .collect::<Vec<_>>(),
        [(id(91), 2_000, priced), (id(92), 3_000, unpriced)]
    );
    assert_eq!(project_all(&feed).terminal_usages, live.terminal_usages);
    assert_eq!(
        live.views.state.usage,
        SessionUsage {
            turns: 2,
            model_calls: 5,
            input_tokens: 1_010,
            cached_input_tokens: 400,
            output_tokens: 202,
            reasoning_tokens: 50,
            cache_write_tokens: 30,
            cost_micros: Some(2_500),
            costed_turns: 1,
        }
    );
    let replay = project(
        live.views.clone(),
        &feed.intents,
        &feed.records,
        &feed.reads,
    )
    .unwrap();
    assert_eq!(replay.terminal_usages, [] as [ProjectedTurnUsage; 0]);
    assert_eq!(replay.views.state.usage, live.views.state.usage);
}

/// Applies `records` page by page, each page replaying up to `replay`
/// records before it, and folds every page's writes into a stored row map
/// as the store would.
fn project_paged(
    feed: &Feed,
    pages: &[usize],
    replay: usize,
) -> (SessionViews, BTreeMap<RowKey, TranscriptRow>) {
    let mut views = SessionViews::empty();
    let mut stored = BTreeMap::new();
    let mut stored_calls = BTreeMap::new();
    let mut stored_turns = BTreeMap::new();
    let mut stored_processes = BTreeMap::new();
    let mut start = 0;
    let mut sizes = pages.iter().copied().cycle();
    while start < feed.records.len() {
        let size = sizes.next().unwrap_or(1).max(1);
        let end = (start + size).min(feed.records.len());
        let from = start.saturating_sub(replay);
        let projection = project(
            views.clone(),
            &feed.intents,
            &feed.records[from..end],
            &feed.reads,
        )
        .unwrap();
        let writes = &projection.writes;
        let state = &projection.views.state;
        assert_eq!(writes.expected_cursor, views.cursor);
        for (key, existed) in &writes.touched {
            assert_eq!(*existed, stored.contains_key(key));
            if let Some(row) = projection.views.rows.get(key) {
                stored.insert(*key, row.clone());
            } else if *existed {
                stored.remove(key);
            }
        }
        assert_eq!(stored, projection.views.rows);
        apply_keyed(&mut stored_calls, &writes.calls, &state.calls);
        apply_keyed(&mut stored_turns, &writes.open_turns, &state.open_turns);
        apply_keyed(&mut stored_processes, &writes.processes, &state.processes);
        assert_eq!(stored_calls, projection.views.state.calls);
        assert_eq!(stored_turns, projection.views.state.open_turns);
        assert_eq!(stored_processes, projection.views.state.processes);
        views = projection.views;
        start = end;
    }
    (views, stored)
}

fn apply_keyed<K: Clone + Ord, V: Clone>(
    stored: &mut BTreeMap<K, V>,
    changes: &BTreeSet<K>,
    current: &BTreeMap<K, V>,
) {
    for key in changes {
        if let Some(value) = current.get(key) {
            stored.insert(key.clone(), value.clone());
        } else {
            stored.remove(key);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any scripted feed projects the same views and stored rows at every
    /// paging and replay, a replay of the whole feed writes nothing, every
    /// call id has one row counted once, and every stored row is a fixed
    /// point of the row bound.
    #[test]
    fn rebuild_from_empty_equals_every_paging_and_replay(
        steps in prop::collection::vec(step(), 1..7),
        pages in prop::collection::vec(1_usize..6, 1..4),
        replay in 0_usize..4,
    ) {
        let feed = feed_of(&steps);
        let all = project_all(&feed);
        let (paged, stored) = project_paged(&feed, &pages, replay);
        prop_assert_eq!(&paged, &all.views);
        prop_assert_eq!(&stored, &all.views.rows);
        // Every record boundary, one record per page.
        let (single, single_stored) = project_paged(&feed, &[1], 0);
        prop_assert_eq!(&single, &all.views);
        prop_assert_eq!(&single_stored, &all.views.rows);

        let again = project(all.views.clone(), &feed.intents, &feed.records, &feed.reads).unwrap();
        prop_assert_eq!(&again.views, &all.views);
        prop_assert!(again.writes.is_empty());
        prop_assert!(again.writes.successors.is_empty());

        let mut ids = BTreeSet::new();
        for row in all.views.rows.values() {
            if let TranscriptRow::Tool(tool) = row && tool.name != "compact" {
                prop_assert!(ids.insert(tool.call_id.clone()), "duplicate row for {}", tool.call_id);
            }
        }
        prop_assert_eq!(all.views.state.counters.tool_calls, ids.len() as u64);
        assert_rows_are_fixed_points(&all.views);
    }

    #[test]
    fn a_successor_rebuild_equals_its_independently_projected_prefix_and_branch(
        before in prop::collection::vec(step(), 1..5),
        after in prop::collection::vec(step(), 0..4),
        rebind in any::<bool>(),
        source_moves in any::<bool>(),
        source_clear_join in any::<bool>(),
        fork_of_fork in any::<bool>(),
    ) {
        let mut feed = feed_of(&before);
        let mut source_initial = SessionViews::empty();
        if fork_of_fork {
            let ancestor = feed.branch;
            append_test_branch(&mut feed, "plak:fork:ancestor");
            source_initial = SessionViews::empty_with_lineage(vec![
                LineageStep { branch_id: ancestor, from_seq: 0 },
                LineageStep { branch_id: feed.branch, from_seq: feed.seq },
            ]);
            feed.intents = ProductIntents {
                submissions: feed.intents.submissions.clone(),
                notices: feed.intents.notices.iter().filter(|notice| notice.anchor < feed.seq).cloned().collect(),
                ..ProductIntents::default()
            };
        }
        let source = SessionLocator::new(feed.session, feed.branch, feed.head);
        let operation_id = if rebind { "plak:rebind:1" } else { "plak:fork:1" }.to_owned();
        let transition = if rebind { FeedBranchTransition::Rebind } else { FeedBranchTransition::Fork };
        let target_locator = push_branch(&mut feed, rebind, &operation_id, 9);
        let (target_branch, target) = (target_locator.branch_id, target_locator.checkpoint_id);
        let branched_at = feed.seq;
        // Delayed source publication must not leak later source work into
        // the seed; the alternative arm continues on the target branch.
        if !source_moves {
            feed.branch = target_branch;
            feed.head = target;
        }
        for step in &after {
            apply_step(&mut feed, step);
        }
        let mut source_prefix = project(
            source_initial.clone(), &feed.intents,
            &feed.records.iter().filter(|record| record.header().seq.get() < branched_at).cloned().collect::<Vec<_>>(),
            &feed.reads,
        ).unwrap().views;
        if source_clear_join {
            let clear = "plak:new:source-joined".to_owned();
            feed.intents.workflow_requests.push(WorkflowRequest {
                operation_id: clear.clone(), source_locator: source,
                kind: SessionWorkflowKind::New,
            });
            source_prefix.state.workflows.insert(clear, WorkflowCompletion {
                admitted_at: Some(1), settled: Some(WorkflowSettlement::Published {
                    target: FeedLocator { session_id: id(9001), branch_id: id(9002), checkpoint_id: id(9003) },
                }),
            });
        }
        let source_run = project(source_prefix.clone(), &feed.intents, &feed.records, &feed.reads).unwrap();
        prop_assert_eq!(source_run.writes.successors.len(), 1);
        let successor = &source_run.writes.successors[0];
        prop_assert_eq!(successor.operation_id.as_deref(), Some(operation_id.as_str()));
        prop_assert_eq!(successor.transition, transition);
        prop_assert_eq!(successor.published_seq, FeedSeq::new(branched_at));
        prop_assert_eq!(successor.target, target_locator);
        prop_assert!(source_run.views.state.workflows[&operation_id].settled.is_some());
        let mut lineage = source_initial.state.lineage.clone();
        if lineage.is_empty() {
            lineage.push(LineageStep { branch_id: source.branch_id(), from_seq: 0 });
        }
        lineage.push(LineageStep { branch_id: target_branch, from_seq: branched_at });
        let initial = SessionViews::empty_with_lineage(lineage);
        let target_intents = ProductIntents {
            submissions: feed.intents.submissions.clone(),
            notices: feed.intents.notices.iter().filter(|notice| notice.anchor < branched_at).cloned().collect(),
            ..ProductIntents::default()
        };
        let prefix = project(
            initial.clone(),
            &target_intents,
            &feed.records.iter().filter(|record| record.header().seq.get() <= branched_at).cloned().collect::<Vec<_>>(),
            &feed.reads,
        ).unwrap().views;
        prop_assert_eq!(prefix.cursor, FeedSeq::new(branched_at));
        prop_assert_eq!(prefix.state.head, Some(target_locator));
        let eligible = source_prefix.state.retained_from.is_none()
            && !matches!(&source_prefix.state.pause, Some(Anchored { value: Some(PauseCause::CompactionNotApplied { .. }), .. }));
        prop_assert_eq!(successor.seed.is_some(), eligible);
        if let Some(seed) = &successor.seed {
            prop_assert_eq!(seed, &prefix);
        }
        let continued = project(
            prefix.clone(),
            &target_intents,
            &feed.records,
            &feed.reads,
        )
        .unwrap()
        .views;
        let rebuilt = project(
            initial.clone(),
            &target_intents,
            &feed.records,
            &feed.reads,
        )
        .unwrap()
        .views;
        prop_assert_eq!(&rebuilt, &continued);
        // The source applies nothing of the successor's branch.
        if !source_moves {
            let source_rows = source_prefix.rows;
            prop_assert_eq!(&source_run.views.rows, &source_rows);
        }
    }
}

/// Pushes a published fork or rebind of the current head; the feed stays on
/// its source branch.
fn push_branch(feed: &mut Feed, rebind: bool, operation: &str, workflow: u8) -> FeedLocator {
    let source = SessionLocator::new(feed.session, feed.branch, feed.head);
    let target = FeedLocator {
        session_id: feed.session,
        branch_id: id(feed.fresh()),
        checkpoint_id: id(feed.fresh()),
    };
    let workflow_id = SessionWorkflowRootId::new([workflow; 32]).unwrap();
    let kind = if rebind {
        FeedWorkflowKind::Rebind
    } else {
        FeedWorkflowKind::Fork
    };
    let operation_id = Some(operation.to_owned());
    feed.push(
        target.branch_id,
        &serde_json::json!({"branched": {
            "source": {
                "session_id": source.session_id().to_string(),
                "branch_id": source.branch_id().to_string(),
                "checkpoint_id": source.checkpoint_id().to_string(),
            },
            "target": target.checkpoint_id.to_string(),
            "revision": 4,
            "transition": if rebind { "rebind" } else { "fork" },
            "line": "00000000-0000-4000-8000-00000000c0de",
            "new_head": rebind,
            "generation": if rebind { 2 } else { 1 },
        }}),
        target.checkpoint_id,
        vec![
            FeedFact::WorkflowAdmitted {
                workflow_id,
                operation_id: operation_id.clone(),
                kind,
            },
            FeedFact::WorkflowSettled {
                workflow_id,
                operation_id,
                kind,
                outcome: FeedWorkflowOutcome::Published { target },
            },
        ],
        Reads::default(),
    );
    target
}

/// Forks the current head and continues on the fork.
fn append_test_branch(feed: &mut Feed, operation: &str) {
    let target = push_branch(feed, false, operation, 8);
    feed.branch = target.branch_id;
    feed.head = target.checkpoint_id;
}

#[test]
fn successor_with_a_read_requiring_branch_fact_falls_back_without_sticking_source() {
    let mut feed = Feed::new();
    append_test_branch(&mut feed, "plak:fork:read-required");
    let branch = feed.records.pop().unwrap();
    let mut facts = branch.facts().to_vec();
    facts.push(FeedFact::HistoryAppended {
        turn_id: None,
        segment: HistorySegmentKind::Conversation,
        first_ordinal: 0,
        count: 1,
        first_entry: id(700),
        last_entry: id(700),
        tool_results: Vec::new(),
    });
    feed.records
        .push(FeedRecord::from_store(*branch.header(), facts));
    let source = project_all(&feed);
    assert_eq!(source.views.cursor, FeedSeq::new(feed.seq));
    assert_eq!(source.writes.successors.len(), 1);
    assert!(source.writes.successors[0].seed.is_none());
}

fn single_turn(end: End, submitted: bool, steer: bool) -> (Feed, SessionViews) {
    let feed = feed_of(&[Step::Turn {
        host_wake: false,
        submitted,
        tools: 1,
        nested_duplicate: false,
        steer,
        end,
    }]);
    let views = project_all(&feed).views;
    (feed, views)
}

fn rows(views: &SessionViews) -> Vec<&TranscriptRow> {
    views.rows.values().collect()
}

fn first_seq(feed: &Feed, wanted: impl Fn(&FeedFact) -> bool) -> u64 {
    feed.records
        .iter()
        .find(|record| record.facts().iter().any(&wanted))
        .unwrap()
        .header()
        .seq
        .get()
}

/// The user row takes its send time from the submission only. A steer row
/// is keyed at its committed application, not its acceptance, and does not
/// guess a send time, even from a send-now submission naming its command.
#[test]
fn user_and_steer_rows_take_their_keys_and_send_times_from_the_facts() {
    let (_, views) = single_turn(End::Completed, false, false);
    assert!(rows(&views).iter().any(|row| matches!(
        row,
        TranscriptRow::User {
            sent_at_ms: None,
            ..
        }
    )));
    let (mut feed, _) = single_turn(End::Completed, true, true);
    let submitted = feed.intents.submissions[0].submitted_at_ms;
    let accepted = first_seq(&feed, |fact| {
        matches!(
            fact,
            FeedFact::CommandAccepted {
                kind: FeedCommandKind::Steer,
                ..
            }
        )
    });
    let applied = first_seq(&feed, |fact| {
        matches!(
            fact,
            FeedFact::HistoryAppended {
                segment: HistorySegmentKind::Steering,
                ..
            }
        )
    });
    let command_id = feed
        .records
        .iter()
        .flat_map(FeedRecord::facts)
        .find_map(|fact| match fact {
            FeedFact::CommandAccepted {
                command_id,
                kind: FeedCommandKind::Steer,
                ..
            } => Some(command_id.as_str().to_owned()),
            _ => None,
        })
        .unwrap();
    feed.intents.submissions.push(Submission {
        command_id,
        kind: SubmissionKind::SendNowSteer,
        queue_item_id: "queued-steer".into(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "steer".into(),
        submitted_at_ms: 17,
    });
    let views = project_all(&feed).views;
    assert!(rows(&views).iter().any(|row| matches!(
        row,
        TranscriptRow::User { sent_at_ms: Some(at), .. } if *at == submitted
    )));
    let steers: Vec<_> = views
        .rows
        .iter()
        .filter_map(|(key, row)| match row {
            TranscriptRow::Steer { text, sent_at_ms } => Some((*key, text.clone(), *sent_at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(steers.len(), 1);
    let (key, text, sent_at_ms) = &steers[0];
    assert!(text.starts_with("steer "));
    assert_eq!(key.anchor, applied);
    assert!(applied > accepted);
    assert_eq!(*sent_at_ms, None);
    feed.records
        .retain(|record| record.header().seq.get() <= accepted);
    assert!(
        !rows(&project_all(&feed).views)
            .iter()
            .any(|row| matches!(row, TranscriptRow::Steer { .. }))
    );
}

#[test]
fn duplicate_applied_steers_keep_distinct_positions_and_identical_unapplied_text_adds_no_row() {
    let (mut feed, views) = single_turn(End::Completed, true, true);
    let existing = rows(&views)
        .into_iter()
        .find_map(|row| match row {
            TranscriptRow::Steer { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    for index in 0..2 {
        feed.advance(
            vec![FeedFact::CommandAccepted {
                command_id: CommandId::new(format!("duplicate-{index}")).unwrap(),
                kind: FeedCommandKind::Steer,
                turn_id: Some(id(999)),
                sequence: 20 + index,
                operation_id: None,
            }],
            Reads::default(),
        );
        if index == 0 {
            feed.append(
                Some(id(999)),
                HistorySegmentKind::Steering,
                vec![text_item(ReadActor::User, &existing)],
                Vec::new(),
            );
        }
    }
    let views = project_all(&feed).views;
    let steers: Vec<_> = views
        .rows
        .iter()
        .filter(|(_, row)| matches!(row, TranscriptRow::Steer { .. }))
        .collect();
    assert_eq!(
        steers.len(),
        2,
        "the third identical steer was never applied"
    );
    assert_ne!(steers[0].0, steers[1].0);
    assert_eq!(steers[0].1, steers[1].1);
}

#[test]
fn a_capacity_terminal_rebuilds_once_and_pauses_a_host_wake_from_facts() {
    for host_wake in [false, true] {
        let feed = feed_of(&[Step::Turn {
            host_wake,
            submitted: true,
            tools: 1,
            nested_duplicate: false,
            steer: false,
            end: End::ContextCapacity,
        }]);
        let views = project_all(&feed).views;
        assert_eq!(
            rows(&views)
                .into_iter()
                .filter(|row| row.is_error())
                .count(),
            1
        );
        assert!(matches!(
            views.pause_cause(&feed.intents),
            Some(PauseCause::ContextCapacity { .. })
        ));
        assert_eq!(views.wake_suppressed(&feed.intents), host_wake);
        let (replayed, _) = project_paged(&feed, &[1], 2);
        assert_eq!(replayed, views);
        assert_eq!(project_all(&feed).views, views);
    }
}

#[test]
fn a_bound_dropped_call_is_a_settled_tombstone_and_a_late_result_stays_above_the_floor() {
    let (mut feed, _) = single_turn(End::Completed, true, false);
    let dispatched = feed
        .records
        .iter()
        .position(|record| {
            record.facts().iter().any(|fact| {
                matches!(
                    fact,
                    FeedFact::OperationAdvanced {
                        state: FeedOperationState::Dispatched,
                        kind: FeedOperationKind::Effect { .. },
                        ..
                    }
                )
            })
        })
        .unwrap()
        + 1;
    feed.records.truncate(dispatched);
    feed.seq = dispatched as u64;
    feed.head = record_checkpoint(feed.records.last().unwrap()).unwrap();
    let mut views = project_all(&feed).views;
    let (call_id, call) = views.state.calls.first_key_value().unwrap();
    let call_id = call_id.clone();
    let mut call = call.clone();
    call.settled = false;
    views.state.calls = BTreeMap::from([(call_id.clone(), call.clone())]);
    views.rows.retain(|key, _| *key == call.key);
    fill_to_bound(&mut views, call.key.anchor + 1);
    feed.advance(Vec::new(), Reads::default());
    let bounded = project(
        views,
        &feed.intents,
        &feed.records[feed.records.len() - 1..],
        &feed.reads,
    )
    .unwrap();
    assert_eq!(bounded.writes.touched.get(&call.key), Some(&true));
    assert!(bounded.writes.calls.contains(&call_id));
    let bounded = bounded.views;
    assert!(!bounded.rows.contains_key(&call.key));
    assert!(
        bounded.state.calls[&call_id].settled,
        "the dropped row has no unfinished presentation left"
    );
    feed.append(
        call.turn_id.as_deref().map(|turn| turn.parse().unwrap()),
        HistorySegmentKind::Conversation,
        vec![text_item(ReadActor::Assistant, "late result committed")],
        vec![(
            call_id.parse().unwrap(),
            bash_read(None, Some((true, "late result"))),
        )],
    );
    let late = project(
        bounded.clone(),
        &feed.intents,
        &feed.records[feed.records.len() - 1..],
        &feed.reads,
    )
    .unwrap()
    .views;
    assert!(
        !late.rows.contains_key(&call.key),
        "a late result cannot resurrect the dropped key"
    );
    assert_eq!(
        late.state.counters.tool_calls,
        bounded.state.counters.tool_calls
    );
}

/// A recovered call reuses its row and counter; an undispatched one is
/// counted when recovered, and a truncated one is not counted again.
#[test]
fn a_recovered_call_counts_once_and_reuses_its_row() {
    for (undispatched, truncated) in [(false, false), (true, false), (false, true)] {
        recovered_call(undispatched, truncated);
    }
}

fn recovered_call(undispatched: bool, truncated: bool) {
    let (mut feed, _) = single_turn(End::RecoveryRequired, true, false);
    if undispatched {
        for record in &mut feed.records {
            *record = FeedRecord::from_store(
                *record.header(),
                record
                    .facts()
                    .iter()
                    .filter(|fact| !matches!(fact, FeedFact::OperationAdvanced { .. }))
                    .cloned()
                    .collect(),
            );
        }
    }
    let mut before = project_all(&feed).views;
    if truncated {
        let mut running = project(
            SessionViews::empty(),
            &feed.intents,
            &feed.records[..feed.records.len() - 1],
            &feed.reads,
        )
        .unwrap()
        .views;
        fill_to_bound(&mut running, feed.seq);
        before = project(
            running.clone(),
            &feed.intents,
            &feed.records[feed.records.len() - 1..],
            &feed.reads,
        )
        .unwrap()
        .views;
        assert!(!before.rows.values().any(|row| row.as_tool().is_some()));
        assert!(before.state.truncated);
    }
    let (call_id, call_view) = before.state.calls.first_key_value().unwrap();
    let call_id = call_id.clone();
    let original_key = call_view.key;
    let call: CallId = call_id.parse().unwrap();
    assert_eq!(before.state.counters.tool_calls, u64::from(!undispatched));
    let (result, items) = feed.history(
        None,
        HistorySegmentKind::ToolExchange,
        vec![text_item(ReadActor::Other, "recovered")],
        vec![call],
    );
    let mut facts = vec![result];
    let mut operation_reads = Vec::new();
    if truncated {
        let (operation_id, turn_id) = feed
            .records
            .iter()
            .flat_map(FeedRecord::facts)
            .find_map(|fact| {
                if let FeedFact::OperationAdvanced {
                    operation_id,
                    turn_id: Some(turn_id),
                    ..
                } = fact
                {
                    Some((*operation_id, *turn_id))
                } else {
                    None
                }
            })
            .unwrap();
        facts.push(effect(
            operation_id,
            turn_id,
            call,
            FeedCallerLineage::Direct,
            FeedOperationState::Completed,
        ));
        operation_reads.push((
            CallTarget::Operation(operation_id),
            bash_read(None, Some((false, "recovered interruption"))),
        ));
    }
    feed.advance(
        facts,
        Reads {
            items: vec![(0, items)],
            calls: [
                vec![(
                    CallTarget::Call(call),
                    bash_read(Some(LS_ARGUMENTS), Some((false, "recovered interruption"))),
                )],
                operation_reads,
            ]
            .concat(),
            ..Reads::default()
        },
    );
    let after = project(before.clone(), &feed.intents, &feed.records, &feed.reads)
        .unwrap()
        .views;
    assert_eq!(after.state.counters.tool_calls, 1);
    if truncated {
        assert!(!after.rows.values().any(|row| row.as_tool().is_some()));
    } else {
        assert_eq!(only_tool(&after).call_id, call_id);
        assert_eq!(
            after.rows.get(&original_key).unwrap().call_id(),
            Some(call_id.as_str())
        );
    }
}

/// Every terminal settles its turn's calls and keeps their rows. A tool row
/// takes its identity from the effect and its stamps from its records; a
/// failed turn shows its terminal record's error once; an interrupted turn derives the marker and cancels its open tool, and an
/// abandoned one derives the live recovery line.
#[test]
fn terminal_turns_settle_calls_and_derive_their_markers() {
    for end in [
        End::Completed,
        End::Failed,
        End::Interrupted,
        End::Abandoned,
        End::RecoveryRequired,
    ] {
        let (_, views) = single_turn(end, true, false);
        assert!(views.state.calls.values().all(|call| call.settled));
        assert_eq!(views.state.counters.tool_calls, 1);
        let tool = rows(&views)
            .into_iter()
            .find_map(TranscriptRow::as_tool)
            .unwrap();
        match end {
            End::Completed => {
                assert_eq!(tool.name, "process_session_start");
                assert_eq!(tool.exposed_name.as_deref(), Some("bash"));
                assert_eq!(tool.subject.as_deref(), Some("ls -la"));
                assert!(tool.started_at_ms.is_some());
                assert!(tool.finished_at_ms > tool.started_at_ms);
                assert_eq!(views.state.counters.root_turns, 1);
            }
            End::Failed => {
                let errors: Vec<_> = rows(&views)
                    .into_iter()
                    .filter(|row| row.is_error())
                    .collect();
                assert_eq!(errors.len(), 1);
                assert!(errors[0].text().unwrap().contains("boom"));
            }
            End::Interrupted => {
                assert!(rows(&views).contains(&&TranscriptRow::Interrupted));
                assert_eq!(tool.state, "cancelled");
            }
            End::Abandoned => assert!(rows(&views).iter().any(|row| matches!(
                row,
                TranscriptRow::Notice(notice)
                    if notice.scope == NoticeScope::Recovery
                        && notice.text.starts_with("plakd: recovered")
            ))),
            _ => {}
        }
    }
}

/// The commit that closes a fenced turn carries no fact of its own: the
/// projector asks for the abandonment the turn's terminal record carries,
/// derives the recovery line once and reports the abandonment. A replay
/// derives nothing more, and a rebuild of the whole feed the same one line.
/// The derivation is keyed on the closing record and the turn's terminal,
/// not on the views' pause: a session-wide refusal that replaces the pause
/// between the fence and the closure changes nothing.
#[test]
fn a_fenced_turns_closure_derives_its_recovery_line_once() {
    for refused_between in [false, true] {
        fenced_closure_derives_its_line_once(refused_between);
    }
}

fn running_tool_abandonment() -> plakous::agent::AbandonedTurnReport {
    serde_json::from_value(serde_json::json!({
        "model_round_completed": false,
        "tool_round_completed": false,
        "operations": [7],
        "effects": [],
        "uncommitted_tool_calls": [],
        "claim": "RunningTool",
        "cause": "Interrupted",
    }))
    .unwrap()
}

fn fenced_closure_derives_its_line_once(refused_between: bool) {
    let (mut feed, fenced) = single_turn(End::RecoveryRequired, true, false);
    let Some(PauseCause::RecoveryRequired { turn_id }) = fenced.pause_cause(&feed.intents) else {
        panic!("the terminal fences the turn");
    };
    let turn_id: TurnId = turn_id.parse().unwrap();
    let fenced = if refused_between {
        apply_step(&mut feed, &Step::Rejected);
        let views = project_all(&feed).views;
        assert!(matches!(
            views.pause_cause(&feed.intents),
            Some(PauseCause::SessionRefusal { .. })
        ));
        views
    } else {
        fenced
    };
    let report = running_tool_abandonment();
    let request = append_fenced_closure(&mut feed, turn_id);
    let closure = std::slice::from_ref(feed.records.last().unwrap());
    let mut unasked = feed.reads.clone();
    unasked.remove(&request);
    assert_eq!(
        project(fenced.clone(), &feed.intents, closure, &unasked),
        Err(ProjectError::MissingRead(request)),
        "no record names the read: the views ask for it"
    );
    feed.reads
        .insert(request, ReadValue::Abandoned(Some(report.clone())));
    let lines = |views: &SessionViews| {
        rows(views)
            .iter()
            .filter(|row| {
                matches!(row, TranscriptRow::Notice(notice)
                    if notice.scope == NoticeScope::Recovery
                        && notice.text.starts_with("plakd: recovered an interrupted turn"))
            })
            .count()
    };

    let applied = project(fenced, &feed.intents, closure, &feed.reads).unwrap();
    assert_eq!(lines(&applied.views), 1);
    assert_eq!(
        applied.abandonments,
        [ProjectedAbandonment {
            session_id: feed.session,
            turn_id,
            report,
        }]
    );
    let replay = project(applied.views.clone(), &feed.intents, closure, &feed.reads).unwrap();
    assert_eq!(lines(&replay.views), 1);
    assert_eq!(replay.abandonments, []);
    assert_eq!(lines(&project_all(&feed).views), 1);
}

fn append_fenced_closure(feed: &mut Feed, turn_id: TurnId) -> ReadRequest {
    let mut note = text_item(ReadActor::User, "the closure's note");
    note.harness_authored = true;
    let (fact, items) = feed.history(
        Some(turn_id),
        HistorySegmentKind::Conversation,
        vec![note],
        Vec::new(),
    );
    feed.advance(
        vec![fact],
        Reads {
            items: vec![(0, items)],
            ..Reads::default()
        },
    );
    ReadRequest::Abandoned {
        branch: feed.branch,
        checkpoint: record_checkpoint(feed.records.last().unwrap()).unwrap(),
        turn_id,
    }
}

#[test]
fn a_recovery_required_terminal_pauses_until_the_next_user_prompt() {
    let (feed, views) = single_turn(End::RecoveryRequired, true, false);
    assert!(matches!(
        views.pause_cause(&feed.intents),
        Some(PauseCause::RecoveryRequired { .. })
    ));
    let mut feed = feed;
    apply_step(&mut feed, &prompt(0, End::Completed));
    let views = project_all(&feed).views;
    assert_eq!(views.pause_cause(&feed.intents), None);
}

/// A compact row carries the settled figures and counts once; a scheduled
/// pass that did not compact pauses by its request, a manual one does not.
#[test]
fn compact_rows_carry_the_settled_figures_and_a_scheduled_miss_pauses() {
    let feed = feed_of(&[Step::Compact {
        compacted: true,
        scheduled: false,
    }]);
    let views = project_all(&feed).views;
    let compact = rows(&views)
        .into_iter()
        .find_map(TranscriptRow::as_tool)
        .unwrap();
    assert_eq!(compact.name, "compact");
    assert_eq!(compact.state, "succeeded");
    assert_eq!(compact.subject.as_deref(), Some("199.7k → 12.4k"));
    assert!(compact.started_at_ms < compact.finished_at_ms);
    assert_eq!(views.state.counters.compactions, 1);
    for scheduled in [true, false] {
        let feed = feed_of(&[Step::Compact {
            compacted: false,
            scheduled,
        }]);
        let pause = project_all(&feed).views.pause_cause(&feed.intents);
        assert_eq!(
            matches!(pause, Some(PauseCause::CompactionNotApplied { .. })),
            scheduled
        );
        assert!(scheduled || pause.is_none());
    }
}

#[test]
fn deliveries_and_pending_commands_follow_the_facts() {
    let mut feed = feed_of(&[prompt(0, End::Completed)]);
    feed.intents.submissions.push(Submission {
        command_id: "cmd-unrecorded".to_owned(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "item-x".to_owned(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "later".to_owned(),
        submitted_at_ms: 7,
    });
    apply_step(&mut feed, &Step::Rejected);
    let views = project_all(&feed).views;
    assert!(!views.state.deliveries.contains_key("cmd-unrecorded"));
    assert!(views.state.deliveries.values().any(
        |delivery| matches!(delivery, Delivery::Rejected { error } if error == "storage_pressure")
    ));
    assert!(matches!(
        views.pause_cause(&feed.intents),
        Some(PauseCause::SessionRefusal { .. })
    ));
}

#[test]
fn notices_and_imported_rows_merge_by_anchor() {
    let mut feed = feed_of(&[prompt(0, End::Completed)]);
    feed.intents
        .notices
        .push(OperatorNotice::imported(0, TranscriptRow::user("imported")));
    feed.intents.notices.push(OperatorNotice {
        notice_id: "n1".to_owned(),
        anchor: 1,
        ordinal: 0,
        row: TranscriptRow::info(NoticeScope::Settings, "model changed"),
    });
    let views = project_all(&feed).views;
    let transcript: Vec<_> = views
        .transcript(feed.intents.notices)
        .rows
        .into_iter()
        .collect();
    assert_eq!(transcript[0].1, TranscriptRow::user("imported"));
    assert_eq!(transcript[1].0, RowKey::new(1, Lane::Product, 0));
    assert!(transcript[2].0.anchor > 1);
}

/// K4 open issue (g): the transcript bound counts the product-lane rows
/// (notices and imported rows) anchored before each record, so a session
/// projected record by record, seeing each notice once it was written,
/// truncates exactly where a rebuild with every notice does.
#[test]
fn notices_count_in_the_transcript_bound_alike_incrementally_and_rebuilt() {
    let turn = prompt(1, End::Completed);
    let feed = feed_of(&vec![turn; 6]);
    assert!(feed.records.len() > 9);
    let large = "n".repeat(crate::hosted::sessions::MAX_TRANSCRIPT_BYTES / 4 + 1);
    let notices: Vec<OperatorNotice> = (0..4_u64)
        .map(|index| OperatorNotice {
            notice_id: format!("n{index}"),
            anchor: 2 + index * 2,
            ordinal: 0,
            row: TranscriptRow::info(NoticeScope::Settings, large.clone()),
        })
        .collect();
    let mut every = feed.intents.clone();
    every.notices.clone_from(&notices);
    let prefixes: Vec<ProductIntents> = (0..=notices.len())
        .map(|count| {
            let mut written = feed.intents.clone();
            written.notices = notices[..count].to_vec();
            written
        })
        .collect();

    let mut incremental = SessionViews::empty();
    for record in &feed.records {
        let count = notices
            .iter()
            .filter(|notice| notice.anchor <= incremental.cursor.get())
            .count();
        incremental = project(
            incremental.clone(),
            &prefixes[count],
            std::slice::from_ref(record),
            &feed.reads,
        )
        .unwrap()
        .views;
    }
    let rebuilt = project(SessionViews::empty(), &every, &feed.records, &feed.reads)
        .unwrap()
        .views;
    assert_eq!(incremental, rebuilt);
    assert!(rebuilt.state.truncated, "the notices reached the bound");
    let bytes: usize = rebuilt
        .transcript(every.notices)
        .rows
        .values()
        .map(plakd_wire_types::views::presentation::row_bytes)
        .sum();
    assert!(bytes <= crate::hosted::sessions::MAX_TRANSCRIPT_BYTES);
}

/// K4 open issue (b): a tool round streams its prose before its tools run,
/// and its response reaches history only with the results. The round's
/// prose is keyed at the record of its provider decision, so it precedes
/// the round's tool rows as it did live.
#[test]
fn a_tool_round_keys_its_prose_at_its_provider_decision() {
    let mut feed = Feed::new();
    let turn_id: TurnId = id(feed.fresh());
    feed.begin_turn(
        turn_id,
        "cmd-round",
        1,
        TurnOrigin::UserPrompt,
        "list the files",
    );
    let attempt = feed.fresh();
    let attempt_id = id(feed.fresh());
    feed.advance(
        vec![FeedFact::OperationAdvanced {
            operation_id: attempt,
            turn_id: Some(turn_id),
            kind: FeedOperationKind::ProviderAttempt { attempt_id },
            state: FeedOperationState::Completed,
        }],
        Reads::default(),
    );
    let decision = feed.seq;
    let (operation, call): (u64, CallId) = (feed.fresh(), id(feed.fresh()));
    let read = bash_read(Some(LS_ARGUMENTS), None);
    feed.advance(
        vec![effect(
            operation,
            turn_id,
            call,
            FeedCallerLineage::Direct,
            FeedOperationState::Dispatched,
        )],
        Reads {
            calls: vec![(CallTarget::Operation(operation), read)],
            ..Reads::default()
        },
    );
    feed.append(
        Some(turn_id),
        HistorySegmentKind::ToolExchange,
        vec![assistant_item(vec![
            ReadPart::Reasoning("look first".to_owned()),
            ReadPart::Text("I will list them.".to_owned()),
            bash_call_part(call),
        ])],
        vec![(call, bash_read(Some(LS_ARGUMENTS), Some((true, "a.rs"))))],
    );
    let views = project_all(&feed).views;
    let order: Vec<(u64, &str)> = views
        .rows
        .iter()
        .map(|(key, row)| {
            (
                key.anchor,
                match row {
                    TranscriptRow::User { .. } => "user",
                    TranscriptRow::Thinking(_) => "thinking",
                    TranscriptRow::Assistant { .. } => "assistant",
                    TranscriptRow::Tool(_) => "tool",
                    _ => "other",
                },
            )
        })
        .collect();
    assert_eq!(
        order.iter().map(|(_, kind)| *kind).collect::<Vec<_>>(),
        ["user", "thinking", "assistant", "tool"],
        "{order:?}"
    );
    assert_eq!(order[1].0, decision);
    assert_eq!(order[2].0, decision);
    // A rebuild one record at a time keys them identically.
    let (paged, stored) = project_paged(&feed, &[1], 0);
    assert_eq!(paged.rows, views.rows);
    assert_eq!(stored, views.rows);
}

/// An operator cancel of a turn with work in flight may be settled by an
/// abandonment closure; the turn an accepted cancel named still shows the
/// interrupted marker the live face showed, not a recovery line.
#[test]
fn a_cancel_settled_by_an_abandonment_is_the_operators_interrupt() {
    let mut feed = Feed::new();
    let turn_id: TurnId = id(feed.fresh());
    feed.begin_turn(turn_id, "cmd-root", 1, TurnOrigin::UserPrompt, "run it");
    feed.advance(
        vec![FeedFact::CommandAccepted {
            command_id: CommandId::new("cmd-cancel").unwrap(),
            kind: FeedCommandKind::Cancel,
            turn_id: Some(turn_id),
            sequence: 2,
            operation_id: None,
        }],
        Reads::default(),
    );
    feed.advance(
        vec![FeedFact::TurnTerminal {
            turn_id,
            command_id: CommandId::new("cmd-root").unwrap(),
            outcome: FeedTurnOutcome::Cancelled {
                cause: FeedCancelCause::Abandoned {
                    claim: AbandonedTurnClaim::ToolRoundCompleted,
                    cause: AbandonmentCause::Interrupted,
                    model_round_completed: false,
                    tool_round_completed: true,
                },
            },
            closed_exchange: true,
            steering_settled_unapplied: false,
            usage: TurnUsage::default(),
        }],
        Reads::default(),
    );
    let views = project_all(&feed).views;
    let rows: Vec<&TranscriptRow> = views.rows.values().collect();
    assert_eq!(rows.last(), Some(&&TranscriptRow::Interrupted), "{rows:?}");
    assert!(
        !rows
            .iter()
            .any(|row| row.text().is_some_and(|text| text.contains("recovered"))),
        "{rows:?}"
    );
}

/// A root whose route reported exhausted quota is not woken by child mail,
/// whichever origin its failed turn had: the suppression is the terminal
/// fact's view, held across host wakes until an operator prompt is accepted.
#[test]
fn a_quota_terminal_suppresses_wakes_until_the_next_prompt() {
    let turn = |host_wake, end| Step::Turn {
        host_wake,
        submitted: true,
        tools: 0,
        nested_duplicate: false,
        steer: false,
        end,
    };
    for host_wake in [false, true] {
        let mut feed = feed_of(&[turn(host_wake, End::QuotaExceeded)]);
        let views = project_all(&feed).views;
        assert!(
            views.wake_suppressed(&feed.intents),
            "host_wake={host_wake}"
        );
        assert!(views.pause_cause(&feed.intents).is_none());
        let terminal = feed.records.last().unwrap().header();
        assert_eq!(
            views
                .state
                .directory_attention
                .as_ref()
                .unwrap()
                .quota_at_ms,
            Some((terminal.branch_id, terminal.committed_at_ms))
        );
        let errors: Vec<_> = rows(&views)
            .into_iter()
            .filter(|row| row.is_error())
            .collect();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].text().unwrap().contains("weekly limit"));
        apply_step(&mut feed, &turn(true, End::Completed));
        assert!(project_all(&feed).views.wake_suppressed(&feed.intents));
        apply_step(&mut feed, &turn(false, End::Completed));
        let next = project_all(&feed).views;
        assert!(!next.wake_suppressed(&feed.intents));
        assert!(next.state.directory_attention.is_none());
    }
    let feed = feed_of(&[turn(false, End::Failed)]);
    assert!(!project_all(&feed).views.wake_suppressed(&feed.intents));
}

#[test]
fn wake_suppression_merges_intents_and_facts_by_anchor() {
    let mut feed = Feed::new();
    feed.intents.wake_suppressions.push(AnchoredIntent {
        anchor: 1,
        ordinal: 0,
        value: (),
    });
    let views = project_all(&feed).views;
    assert!(views.wake_suppressed(&feed.intents));
    apply_step(&mut feed, &prompt(0, End::Completed));
    let views = project_all(&feed).views;
    assert!(!views.wake_suppressed(&feed.intents));
}

#[test]
fn pruned_items_derive_one_not_retained_marker() {
    let mut feed = Feed::new();
    let (fact, _) = feed.history(
        None,
        HistorySegmentKind::Conversation,
        Vec::new(),
        Vec::new(),
    );
    feed.advance(
        vec![fact],
        Reads {
            items: vec![(0, None)],
            ..Reads::default()
        },
    );
    let views = project_all(&feed).views;
    assert_eq!(
        rows(&views),
        vec![&TranscriptRow::info(NoticeScope::Session, NOT_RETAINED_ROW)]
    );
}

/// Retention consumes an old submission or workflow request only when its
/// retained facts are gone: an existing delivery or completion is kept.
#[test]
fn old_anchors_preserve_retained_command_and_workflow_facts() {
    let submission = Submission {
        command_id: "old-command".into(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "old-item".into(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "prompt".into(),
        submitted_at_ms: 1,
    };
    let request = WorkflowRequest {
        operation_id: "old-workflow".into(),
        kind: SessionWorkflowKind::Compact(ProductCompactReason::Scheduled),
        source_locator: SessionLocator::new(id(1), id(2), id(3)),
    };
    let mut intents = ProductIntents::default();
    intents
        .submission_anchors
        .insert(submission.command_id.clone(), 1);
    intents.submissions.push(submission.clone());
    intents
        .workflow_anchors
        .insert(request.operation_id.clone(), 1);
    intents.workflow_requests.push(request.clone());
    let deliveries = [
        Delivery::Accepted,
        Delivery::Rejected {
            error: "busy".into(),
        },
    ];
    for (delivery, settled) in deliveries
        .into_iter()
        .zip([None, Some(WorkflowSettlement::NoEligibleRange)])
    {
        let mut views = SessionViews::empty();
        views.state.retained_from = Some(10);
        let completion = WorkflowCompletion {
            admitted_at: Some(10),
            settled,
        };
        views
            .state
            .deliveries
            .insert(submission.command_id.clone(), delivery.clone());
        views
            .state
            .workflows
            .insert(request.operation_id.clone(), completion.clone());

        views.consume_before_retention(&intents);
        views.consume_before_retention(&intents);
        assert_eq!(views.state.deliveries[&submission.command_id], delivery);
        assert_eq!(views.state.workflows[&request.operation_id], completion);

        views.state.deliveries.clear();
        views.state.workflows.clear();
        views.consume_before_retention(&intents);
        assert_eq!(
            views.state.deliveries[&submission.command_id],
            Delivery::Consumed
        );
        assert_eq!(
            views.state.workflows[&request.operation_id],
            WorkflowCompletion {
                admitted_at: None,
                settled: Some(WorkflowSettlement::Consumed),
            }
        );
    }
}

/// A behind-retention rebuild seeds the head's canonical tail behind one
/// truncation marker with counters from zero and the cursor just before the
/// retained window; retained rows cannot precede or evict that tail.
#[test]
fn retained_window_rows_cannot_precede_or_evict_the_seeded_canonical_tail() {
    let feed = feed_of(&[
        prompt(1, End::Interrupted),
        Step::Compact {
            compacted: true,
            scheduled: false,
        },
        Step::Process { terminal: true },
    ]);
    let live = project_all(&feed).views;
    // Fill the normal transcript bound so misplaced retained rows cannot hide
    // behind a small fixture that never trims.
    let history = (0..crate::hosted::sessions::MAX_TRANSCRIPT_LINES)
        .map(|n| text_item(ReadActor::User, &format!("canonical tail {n}")))
        .collect::<Vec<_>>();
    let seed = rebuild_behind_retention(
        live.state.lineage.clone(),
        feed.session,
        FeedSeq::new(2),
        live.cursor,
        live.state.head.unwrap(),
        &history,
    );
    assert_eq!(seed.cursor, FeedSeq::new(1));
    assert_eq!(seed.state.counters, Counters::default());
    let rebuilt = project(seed.clone(), &feed.intents, &feed.records[1..], &feed.reads).unwrap();
    assert_eq!(rebuilt.views.rows, seed.rows);
    let rows = rebuilt.views.clone().transcript(Vec::new()).rows;
    assert_eq!(rows.first_key_value().unwrap().1, &TranscriptRow::Truncated);
    assert!(rows.iter().skip(1).all(|(key, row)|
        key.anchor == live.cursor.get() && matches!(row, TranscriptRow::User { text, .. } if text.starts_with("canonical tail "))
    ));
    assert_eq!(rebuilt.views.state.counters, live.state.counters);
    assert_eq!(rebuilt.views.state.calls.len(), live.state.calls.len());
    assert_eq!(
        rebuilt.views.state.processes.len(),
        live.state.processes.len()
    );
    assert_eq!(rebuilt.terminal_usages.len(), 1);
    for end in 2..=feed.records.len() {
        let retained = project(
            seed.clone(),
            &feed.intents,
            &feed.records[1..end],
            &feed.reads,
        )
        .unwrap();
        let full = project(
            SessionViews::empty(),
            &feed.intents,
            &feed.records[..end],
            &feed.reads,
        )
        .unwrap();
        assert_eq!(retained.views.state.calls, full.views.state.calls);
        assert_eq!(retained.views.state.processes, full.views.state.processes);
    }
}

#[test]
fn retained_history_frontier_survives_an_interrupted_replay() {
    let mut feed = feed_of(&[prompt(1, End::Completed)]);
    let live = project_all(&feed).views;
    let history: Vec<_> = live
        .rows
        .values()
        .filter_map(|row| match row {
            TranscriptRow::User { text, .. } => Some(text_item(ReadActor::User, text)),
            TranscriptRow::Assistant { text } => Some(text_item(ReadActor::Assistant, text)),
            _ => None,
        })
        .collect();
    let tail = live.cursor;
    let seed = rebuild_behind_retention(
        live.state.lineage.clone(),
        feed.session,
        FeedSeq::new(2),
        tail,
        live.state.head.unwrap(),
        &history,
    );
    let mut partial = project(
        seed.clone(),
        &feed.intents,
        &feed.records[1..2],
        &feed.reads,
    )
    .unwrap()
    .views;
    assert_eq!(partial.state.history_through, Some(tail.get()));
    let mut restored: SessionViewState =
        serde_json::from_value(serde_json::to_value(&partial.state).unwrap()).unwrap();
    // The store hydrates these separately keyed maps beside the JSON state.
    restored.open_turns.clone_from(&partial.state.open_turns);
    restored.calls.clone_from(&partial.state.calls);
    restored.processes.clone_from(&partial.state.processes);
    partial.state = restored;
    let resumed = project(
        partial.clone(),
        &feed.intents,
        &feed.records[2..],
        &feed.reads,
    )
    .unwrap();
    assert_eq!(resumed.views.state.history_through, None);
    assert_eq!(resumed.terminal_usages.len(), 1);
    assert_eq!(resumed.views.state.counters, live.state.counters);
    assert_eq!(
        resumed
            .views
            .rows
            .values()
            .filter(|row| matches!(row, TranscriptRow::User { .. }))
            .count(),
        1
    );
    let start = feed.records.len();
    apply_step(&mut feed, &prompt(0, End::Completed));
    let later = project(
        resumed.views.clone(),
        &feed.intents,
        &feed.records[start..],
        &feed.reads,
    )
    .unwrap();
    assert_eq!(
        later
            .views
            .rows
            .values()
            .filter(|row| matches!(row, TranscriptRow::User { .. }))
            .count(),
        2
    );
}

/// A view state reads and writes back unchanged the fields another build
/// writes (a line's Code Mode cell fields, the usage ledger, the last turn's
/// timing), and a state without them writes none.
#[test]
fn a_view_state_keeps_fields_it_does_not_write() {
    let mut stored = serde_json::to_value(SessionViewState::default()).unwrap();
    for field in [
        "nested_revision",
        "effective_presentation",
        "usage",
        "last_turn",
    ] {
        assert!(stored.get(field).is_none(), "{field}");
    }
    stored["nested_revision"] = 3.into();
    stored["effective_presentation"] = "native-ptc".into();
    stored["usage"] = serde_json::json!({
        "turns": 2, "model_calls": 5, "input_tokens": 1200, "cached_input_tokens": 300,
        "output_tokens": 90, "reasoning_tokens": 40, "cache_write_tokens": 7,
        "cost_micros": 4100, "costed_turns": 1,
    });
    stored["last_turn"] = serde_json::json!({
        "marks": [{"phase": "admitted", "at_ms": 1}, {"phase": "turn_ended", "at_ms": 9}],
        "elided": 0,
    });
    let read: SessionViewState = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(read.nested_revision, 3);
    assert_eq!(read.effective_presentation.as_deref(), Some("native-ptc"));
    assert_eq!(read.usage.input_tokens, 1200);
    assert_eq!(read.usage.cost_micros, Some(4100));
    assert_eq!(serde_json::to_value(&read).unwrap(), stored);
}

#[test]
fn records_of_another_runtime_session_are_refused() {
    let feed = feed_of(&[]);
    let applied = project_all(&feed).views;
    let mut foreign = Feed::new_for(id(78));
    apply_step(&mut foreign, &Step::Release);
    assert_eq!(
        project(
            applied.clone(),
            &feed.intents,
            &foreign.records,
            &foreign.reads
        )
        .unwrap_err(),
        ProjectError::ForeignSession
    );
}

#[test]
fn a_read_error_after_applied_records_restarts_from_the_committed_preimage() {
    let mut feed = Feed::new();
    let stored = project_all(&feed).views;
    apply_step(&mut feed, &Step::Rejected);
    apply_step(&mut feed, &prompt(1, End::Completed));
    assert!(matches!(
        project(
            stored.clone(),
            &feed.intents,
            &feed.records,
            &ReadCache::default()
        ),
        Err(ProjectError::MissingRead(_))
    ));
    let reloaded = project(stored, &feed.intents, &feed.records, &feed.reads).unwrap();
    assert_eq!(reloaded.views, project_all(&feed).views);
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Run a pilot page through Line's facade reads and Tree's borrowed answers.
async fn run(
    sessions: &AgentSessions,
    views: SessionViews,
    intents: &ProductIntents,
    records: &[FeedRecord],
) -> TestResult<Projection> {
    let mut reads = ReadCache::default();
    for record in records {
        let header = record.header();
        if header.seq > views.cursor
            && (views.state.lineage.is_empty() || views.state.applies_own(header))
        {
            load_reads(sessions, header.session_id, plan_reads(record), &mut reads).await?;
        }
    }
    let answers = reads.into_iter().collect::<Vec<_>>();
    Ok(project(views, intents, records, &answers)?)
}

/// Reads a pilot session's whole feed through the facade, page by page.
async fn pilot_records(
    sessions: &AgentSessions,
    session: SessionId,
) -> TestResult<Vec<FeedRecord>> {
    use plakous::sessions::feed::{FeedCursor, FeedPage, FeedPageRequest};
    let mut cursor = FeedCursor::start(session);
    let mut records = Vec::new();
    loop {
        let FeedPage::Records { records: page, .. } =
            sessions.feed_page(FeedPageRequest::after(cursor)).await?
        else {
            return Err("pilot feed is behind retention".into());
        };
        let Some(last) = page.last() else {
            return Ok(records);
        };
        cursor = cursor.advanced_past(last);
        records.extend(page);
    }
}

/// A scripted runtime session over a real SQLite `AgentSessions`.
struct Pilot {
    directory: tempfile::TempDir,
    sessions: AgentSessions,
    controller: plakous_offline_crash_harness::BoundaryController,
    plan: std::sync::Arc<plakous_offline_crash_harness::script::ScriptPlan>,
    session: plakous::sessions::OpenedSession,
}

/// Creates the session `name` running the script `plan`.
async fn pilot(name: &str, plan: serde_json::Value) -> TestResult<Pilot> {
    use plakous::sessions::{
        CreateSessionOutcome, CreateSessionRequest, SessionBackend, SessionOperationId,
    };
    use plakous_offline_crash_harness::{BoundaryController, protocol::CrashBoundary};
    use std::sync::Arc;

    let directory = tempfile::tempdir()?;
    let workspace = directory.path();
    let sessions = AgentSessions::new(SessionBackend::sqlite(workspace.join("runtime.sqlite"))?)?;
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("evidence.jsonl"),
    )?;
    let plan = Arc::new(serde_json::from_value(plan)?);
    let binding = plakous_offline_crash_harness::scripted_runtime_binding_with_cursor(
        workspace,
        controller.clone(),
        Arc::clone(&plan),
        Arc::new(std::sync::atomic::AtomicU64::new(1)),
    )?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new(format!("{name}:create"))?,
            binding,
        ))
        .await?
    else {
        return Err("not created".into());
    };
    Ok(Pilot {
        directory,
        sessions,
        controller,
        plan,
        session,
    })
}

/// A pilot over a real `AgentSessions`: two scripted turns (one with a tool
/// round) and a manual compaction. The facade-read driver projects the same
/// views at every page size and over replayed pages, and the rows carry what
/// the live session did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pilot_feed_projects_identically_at_every_page_boundary() -> TestResult {
    use plakous::sessions::{
        CompactReason, CompactSessionOutcome, CompactSessionRequest, SessionOperationId,
    };
    use plakous_offline_crash_harness::script::SCRIPT_VERSION;

    let Pilot {
        directory,
        sessions,
        controller,
        plan,
        session,
    } = pilot(
        "projector-pilot",
        serde_json::json!({
            "version": SCRIPT_VERSION,
            "steps": [
                {"output": {"tool": {"name": "loopback_effect", "arguments": {}}}, "finish": "tool_calls"},
                {"output": {"text": "child done"}},
                {"output": {"text": "second answer"}}
            ]
        }),
    )
    .await?;
    for prompt in ["child intent", "second intent"] {
        session.agent().prompt(prompt).await?.result().await?;
    }
    let compaction = plakous_offline_crash_harness::scripted_compaction_runtime_binding(
        directory.path(),
        controller,
        &plan,
        None,
        Vec::new(),
    )?;
    let CompactSessionOutcome::Compacted { .. } = sessions
        .compact(CompactSessionRequest::new(
            SessionOperationId::new("projector-pilot:compact")?,
            session.locator(),
            CompactReason::Manual,
            compaction,
        ))
        .await?
    else {
        return Err("not compacted".into());
    };
    let records = pilot_records(&sessions, session.locator().session_id()).await?;
    let intents = ProductIntents::default();
    let all = run(&sessions, SessionViews::empty(), &intents, &records).await?;
    let sizes: Vec<usize> = if cfg!(debug_assertions) {
        vec![1, 2, records.len()]
    } else {
        (1..=records.len()).collect()
    };
    for size in sizes {
        for replay in [0, 1, 3] {
            let mut views = SessionViews::empty();
            let mut start = 0;
            while start < records.len() {
                let end = (start + size).min(records.len());
                let from = start.saturating_sub(replay);
                views = run(&sessions, views.clone(), &intents, &records[from..end])
                    .await?
                    .views;
                start = end;
            }
            assert_eq!(views, all.views, "page size {size}, replay {replay}");
        }
    }
    let again = run(&sessions, all.views.clone(), &intents, &records).await?;
    assert!(again.writes.is_empty());
    let rows: Vec<&TranscriptRow> = all.views.rows.values().collect();
    let position = |wanted: &dyn Fn(&TranscriptRow) -> bool| {
        rows.iter()
            .position(|row| wanted(row))
            .unwrap_or_else(|| panic!("missing row in {rows:?}"))
    };
    let user = position(&|row| *row == TranscriptRow::user("child intent"));
    let tool = position(&|row| {
        row.as_tool()
            .is_some_and(|tool| tool.name == "loopback_effect" && tool.state == "succeeded")
    });
    let answer = position(&|row| *row == TranscriptRow::assistant("child done"));
    let compact = position(&|row| {
        row.as_tool()
            .is_some_and(|tool| tool.name == "compact" && tool.finished_at_ms.is_some())
    });
    assert!(user < tool && tool < answer && answer < compact, "{rows:?}");
    let call = rows[tool].as_tool().unwrap();
    assert!(
        call.started_at_ms.is_some() && call.finished_at_ms.is_some(),
        "{call:?}"
    );
    assert_eq!(
        all.views.state.counters,
        Counters {
            root_turns: 2,
            tool_calls: 1,
            compactions: 1,
        }
    );
    session.release().await?;
    Ok(())
}

/// A reader that stays within the Working-head recency margin, across an
/// in-turn compaction and the prunes it provokes, still projects the exact
/// rows. The read is taken while the turn is held, before the idle prune at
/// its terminal. Checkpoints older than the margin may be gone; the tool
/// result and the fold are not. A catch-up at the first retained revision
/// matches a reader that followed the whole feed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_within_the_recency_margin_projects_exactly_across_an_in_turn_compaction()
-> TestResult {
    use plakous_offline_crash_harness::gate::GateHandle;
    use plakous_offline_crash_harness::script::SCRIPT_VERSION;

    let gate = GateHandle::new();
    // Continuations stay one turn and barely grow the projected input, so a
    // Working prune can run before the fold. One oversized tool result then
    // folds, and the hold is the next round, inside the 64-checkpoint margin.
    // A stop-finished note would end the turn on the first round.
    let mut steps = Vec::new();
    for _ in 0..48 {
        steps.push(serde_json::json!({
            "output": {"text": "note"},
            "finish": "assistant_continuation",
            "usage": {}
        }));
    }
    steps.push(serde_json::json!({
        "output": {"tool": {"name": "loopback_effect", "arguments": {}}},
        "finish": "tool_calls",
        "usage": {}
    }));
    // The turn model answers the fold from the next script step. Only a
    // stop with text is a summary; a continuation is a non-summary terminal.
    steps.push(serde_json::json!({
        "output": {"text": "Summary of earlier work:\nthe probe was folded"},
        "usage": {}
    }));
    steps.push(serde_json::json!({
        "gate": gate.script(),
        "output": {"text": "after the hold"},
        "usage": {}
    }));
    // The directory outlives the session's store.
    let Pilot {
        directory: _directory,
        sessions,
        session,
        ..
    } = pilot(
        "projector-margin",
        serde_json::json!({
            "version": SCRIPT_VERSION,
            "maximum_projected_input": 40_000,
            "scheduled_compaction": true,
            "content_sensitive_projection": true,
            "tool_result_bytes": 60_000,
            "fold": "accept",
            "max_model_rounds": 96,
            "steps": steps
        }),
    )
    .await?;
    let turn = session.agent().prompt("probe across the fold").await?;
    if tokio::time::timeout(std::time::Duration::from_secs(180), gate.entered())
        .await
        .is_err()
    {
        gate.release();
        let outcome = turn.result().await;
        return Err(format!("the turn never reached the held round: {outcome:?}").into());
    }
    let records = pilot_records(&sessions, session.locator().session_id()).await?;
    let mut head_revision = 0_u64;
    let mut horizon = 0_u64;
    let mut compact_revision = None;
    for record in &records {
        match record.header().change {
            FeedChange::Advanced { revision, .. } => {
                head_revision = head_revision.max(revision.get());
            }
            FeedChange::Pruned {
                horizon: pruned_horizon,
                ..
            } => horizon = horizon.max(pruned_horizon.get()),
            _ => {}
        }
        let settled_here = record.facts().iter().any(|fact| {
            matches!(
                fact,
                FeedFact::WorkflowSettled {
                    kind: FeedWorkflowKind::Compact { .. },
                    outcome: FeedWorkflowOutcome::Compacted { .. },
                    ..
                }
            )
        });
        if settled_here {
            let revision = match record.header().change {
                FeedChange::Advanced { revision, .. } => revision.get(),
                _ => head_revision,
            };
            compact_revision = Some(revision);
        }
    }
    assert!(
        horizon > 0,
        "the turn never pruned; head revision {head_revision}"
    );
    let floor = head_revision.saturating_sub(64);
    assert!(
        horizon <= floor,
        "horizon {horizon} ate into the newest 64 of head {head_revision}"
    );
    let compact_revision = compact_revision.ok_or_else(|| {
        format!(
            "the turn never finalized an in-turn compaction; head {head_revision} horizon {horizon} floor {floor} records {}",
            records.len()
        )
    })?;
    assert!(
        compact_revision >= floor,
        "the compaction at revision {compact_revision} is outside the margin of head {head_revision} (floor {floor}, horizon {horizon})"
    );
    // A suffix alone never applies: an empty lineage accepts only `Created`.
    // The whole feed is the reader. Checkpoints older than the margin may be
    // gone; the tool and the fold, inside it, must still read back exactly,
    // including a catch-up that resumes at the first retained revision.
    let start = records
        .iter()
        .position(|record| {
            matches!(
                record.header().change,
                FeedChange::Advanced { revision, .. } if revision.get() >= floor
            )
        })
        .ok_or("no checkpoint inside the recency margin")?;
    let intents = ProductIntents::default();
    let all = run(&sessions, SessionViews::empty(), &intents, &records).await?;
    assert!(
        all.views.rows.values().any(|row| {
            row.as_tool().is_some_and(|tool| {
                tool.name == "loopback_effect"
                    && tool.state == "succeeded"
                    && tool.detail.as_deref().is_some_and(|detail| {
                        !detail.is_empty() && !detail.contains(NOT_RETAINED_ROW)
                    })
            })
        }),
        "the retained window lost the tool output: {:?}",
        all.views.rows
    );
    assert!(
        all.views.rows.values().any(|row| {
            row.as_tool()
                .is_some_and(|tool| tool.name == "compact" && tool.finished_at_ms.is_some())
        }),
        "the retained window lost the compaction: {:?}",
        all.views.rows
    );
    let caught_up = run(
        &sessions,
        run(
            &sessions,
            SessionViews::empty(),
            &intents,
            &records[..start],
        )
        .await?
        .views,
        &intents,
        &records[start..],
    )
    .await?;
    assert_eq!(
        caught_up.views, all.views,
        "a catch-up at the recency floor (record {start}) diverged"
    );
    for size in [1_usize, records.len()] {
        let mut views = SessionViews::empty();
        let mut cursor = 0;
        while cursor < records.len() {
            let end = (cursor + size).min(records.len());
            views = run(&sessions, views, &intents, &records[cursor..end])
                .await?
                .views;
            cursor = end;
        }
        assert_eq!(views, all.views, "page size {size}");
    }
    gate.release();
    let result = turn.result().await?;
    assert!(
        matches!(
            result.outcome(),
            plakous::agent::TurnResultOutcome::Completed(_)
        ),
        "{:?}",
        result.outcome()
    );
    session.release().await?;
    Ok(())
}

#[test]
fn a_ten_thousand_item_append_projects_through_chunked_reads() {
    let mut feed = Feed::new();
    let items: Vec<ReadItem> = (0..10_000)
        .map(|index| text_item(ReadActor::User, &format!("item {index}")))
        .collect();
    let (fact, read) = feed.history(None, HistorySegmentKind::Conversation, items, Vec::new());
    feed.advance(
        vec![fact],
        Reads {
            items: vec![(0, read)],
            ..Reads::default()
        },
    );
    let record = feed.records.last().unwrap();
    let chunks: Vec<(u64, u64, bool, bool)> = plan_reads(record)
        .into_iter()
        .filter_map(|request| match request {
            ReadRequest::Items {
                first_ordinal,
                count,
                first_entry,
                last_entry,
                ..
            } => Some((
                first_ordinal,
                count,
                first_entry.is_some(),
                last_entry.is_some(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        chunks,
        vec![
            (0, 4_096, true, false),
            (4_096, 4_096, false, false),
            (8_192, 1_808, false, true),
        ]
    );
    let views = project_all(&feed).views;
    let users: Vec<&str> = rows(&views)
        .into_iter()
        .filter_map(|row| match row {
            TranscriptRow::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let expected: Vec<String> = (10_000 - users.len()..10_000)
        .map(|index| format!("item {index}"))
        .collect();
    assert!(users.len() > 5_000, "the bound keeps most rows");
    assert_eq!(users, expected, "every chunk lands in ordinal order");
    for boundary in ["item 8191", "item 8192", "item 9999"] {
        assert!(users.contains(&boundary));
    }
}

fn call_part(call: CallId, canonical: &str, subject: Option<&str>) -> ReadPart {
    ReadPart::Call {
        call_id: call.to_string(),
        canonical: canonical.to_owned(),
        exposed: canonical.to_owned(),
        arguments: Some(r#"{"query":"plak"}"#.to_owned()),
        parent_call_id: None,
        cell_id: None,
        subject: subject.map(str::to_owned),
    }
}

fn only_tool(views: &SessionViews) -> &crate::hosted::sessions::ToolItem {
    let tools: Vec<_> = views
        .rows
        .values()
        .filter_map(TranscriptRow::as_tool)
        .collect();
    assert_eq!(tools.len(), 1, "{tools:?}");
    tools[0]
}

/// (h) A provider-hosted call has no operation: its call and result blocks
/// commit together in the response segment, read through `feed_items`, and
/// that commit settles its row. It is not a local tool call.
#[test]
fn a_provider_hosted_call_settles_from_its_response_segment() {
    let mut feed = Feed::new();
    let turn_id: TurnId = id(feed.fresh());
    let call: CallId = id(feed.fresh());
    feed.append(
        Some(turn_id),
        HistorySegmentKind::Conversation,
        vec![assistant_item(vec![
            call_part(call, "web_search", None),
            ReadPart::Result {
                call_id: call.to_string(),
                result: ResultRead {
                    succeeded: true,
                    text: "3 results".to_owned(),
                },
            },
            ReadPart::Text("found it".to_owned()),
        ])],
        Vec::new(),
    );
    let views = project_all(&feed).views;
    let tool = only_tool(&views);
    assert_eq!(tool.name, "web_search");
    assert_ne!(tool.state, "running", "{tool:?}");
    assert!(!tool.state.starts_with("failed"), "{tool:?}");
    let state = &views.state.calls[&call.to_string()];
    assert!(state.settled && !state.operated && !state.counted);
    assert_eq!(views.state.counters.tool_calls, 0);
    let (paged, stored) = project_paged(&feed, &[1], 0);
    assert_eq!(paged.rows, views.rows);
    assert_eq!(stored, views.rows);
}

/// (h) A call rejected before preparation has no operation: its subject
/// comes from its call block and its failure from its committed result; a
/// result in another item never settles a call through the hosted path.
#[test]
fn a_rejected_call_takes_its_subject_from_its_call_block() {
    let mut feed = Feed::new();
    let turn_id: TurnId = id(feed.fresh());
    let call: CallId = id(feed.fresh());
    feed.append(
        Some(turn_id),
        HistorySegmentKind::Conversation,
        vec![assistant_item(vec![call_part(
            call,
            "read_file",
            Some("src/"),
        )])],
        Vec::new(),
    );
    feed.append(
        Some(turn_id),
        HistorySegmentKind::ToolExchange,
        vec![ReadItem {
            actor: ReadActor::Other,
            harness_authored: false,
            parts: vec![ReadPart::Result {
                call_id: call.to_string(),
                result: ResultRead {
                    succeeded: true,
                    text: "a preview that must not settle it".to_owned(),
                },
            }],
        }],
        vec![(
            call,
            CallRead::Tool {
                canonical: "read_file".to_owned(),
                exposed: "read_file".to_owned(),
                arguments: Some("{}".to_owned()),
                result: Some(ResultRead {
                    succeeded: false,
                    text: "invalid arguments: path is required".to_owned(),
                }),
            },
        )],
    );
    let views = project_all(&feed).views;
    let tool = only_tool(&views);
    assert_eq!(tool.subject.as_deref(), Some("src/"));
    assert!(tool.state.starts_with("failed"), "{tool:?}");
    assert!(!views.state.calls[&call.to_string()].operated);
    let (paged, stored) = project_paged(&feed, &[1], 0);
    assert_eq!(paged.rows, views.rows);
    assert_eq!(stored, views.rows);
}

/// Every projected row is already bounded: bounding it again on read is a
/// fixed point.
fn assert_rows_are_fixed_points(views: &SessionViews) {
    for row in views.rows.values() {
        assert_eq!(&crate::hosted::sessions::bound_row(row.clone()), row);
    }
}

/// Rows the bounds change when stored, a redacted and truncated tool detail
/// and a multi-line subject carrying a credential, are fixed points once
/// stored. Product-lane rows are not projector output, so a restore still
/// bounds them.
#[test]
fn bounded_stored_rows_restore_as_rebuilt_and_product_rows_are_bounded() {
    let mut feed = Feed::new();
    let turn_id: TurnId = id(feed.fresh());
    let call: CallId = id(feed.fresh());
    let secret = "sk-0123456789abcdefghijklmnop";
    feed.append(
        Some(turn_id),
        HistorySegmentKind::Conversation,
        vec![assistant_item(vec![
            call_part(
                call,
                "web_search",
                Some(&format!("first line\nAuthorization: Bearer {secret}")),
            ),
            ReadPart::Result {
                call_id: call.to_string(),
                result: ResultRead {
                    succeeded: true,
                    text: format!("key {secret}\n{}", "result line\n".repeat(1_000)),
                },
            },
            ReadPart::Reasoning("thinking ".repeat(20_000)),
        ])],
        Vec::new(),
    );
    let imported = crate::hosted::sessions::ToolItem {
        wire_operation: None,
        detail: Some(format!("imported {secret}")),
        ..only_tool(&project_all(&feed).views).clone()
    };
    feed.intents.notices.push(OperatorNotice::imported(
        0,
        TranscriptRow::Tool(crate::hosted::sessions::ToolItem {
            wire_operation: None,
            call_id: "imported-call".to_owned(),
            ..imported
        }),
    ));
    let views = project_all(&feed).views;
    let tool = only_tool(&views);
    let detail = tool.detail.as_deref().unwrap();
    assert!(
        !detail.contains(secret)
            && detail.len() <= crate::hosted::sessions::MAX_TOOL_ACTIVITY_DETAIL_BYTES,
        "{detail:?}"
    );
    assert!(!tool.subject.as_deref().unwrap().contains(secret));
    assert_rows_are_fixed_points(&views);
}

/// A web call's projected row keeps the host's own subject (the quoted
/// query, the fetched host) over the runtime's raw argument, as the live row
/// does.
#[test]
fn a_web_call_row_keeps_the_host_subject_over_the_runtime_subject() {
    let mut feed = Feed::new();
    let turn_id: TurnId = id(feed.fresh());
    let search: CallId = id(feed.fresh());
    let fetch: CallId = id(feed.fresh());
    feed.append(
        Some(turn_id),
        HistorySegmentKind::Conversation,
        vec![assistant_item(vec![
            call_part(search, "web_search", Some("plak")),
            ReadPart::Call {
                call_id: fetch.to_string(),
                canonical: "web_fetch".to_owned(),
                exposed: "WebFetch".to_owned(),
                arguments: Some(r#"{"url":"https://a.test/x?q=1"}"#.to_owned()),
                parent_call_id: None,
                cell_id: None,
                subject: Some("https://a.test/x?q=1".to_owned()),
            },
        ])],
        Vec::new(),
    );
    let views = project_all(&feed).views;
    let subjects: BTreeSet<_> = views
        .rows
        .values()
        .filter_map(TranscriptRow::as_tool)
        .map(|tool| (tool.name.clone(), tool.subject.clone()))
        .collect();
    assert_eq!(
        subjects,
        BTreeSet::from([
            ("web_fetch".to_owned(), Some("a.test".to_owned())),
            ("web_search".to_owned(), Some("\"plak\"".to_owned())),
        ])
    );
}

#[tokio::test]
async fn sibling_records_need_no_reads_and_match_fully_loaded_views() -> TestResult {
    let feed = feed_of(&[prompt(1, End::Completed)]);
    let views = SessionViews::empty_with_lineage(vec![LineageStep {
        branch_id: id(999),
        from_seq: 0,
    }]);
    let expected = project(views.clone(), &feed.intents, &feed.records, &feed.reads)?.views;
    let directory = tempfile::tempdir()?;
    let sessions = AgentSessions::new(plakous::sessions::SessionBackend::sqlite(
        directory.path().join("runtime.sqlite"),
    )?)?;
    // These synthetic checkpoints do not exist: any planned read fails closed.
    let actual = run(&sessions, views.clone(), &feed.intents, &feed.records).await?;
    assert_eq!(actual.views, expected);
    let own = run(
        &sessions,
        SessionViews::empty(),
        &feed.intents,
        &feed.records,
    )
    .await;
    assert!(
        own.unwrap_err()
            .is::<plakous::sessions::AgentSessionsError>()
    );
    Ok(())
}

/// A process row the projector stores names the runtime's displayed
/// command, newlines escaped: a heredoc's token on its own line is redacted
/// there as it is live, so the stored row that replaces the live one shows
/// no more.
#[test]
fn a_stored_process_row_redacts_a_heredoc_secret() {
    let mut feed = Feed::new();
    process_session(
        &mut feed,
        Some("gh auth login --with-token <<EOF\\nghp_abcdefghijklmnopqrstuvwxyz0123\\nEOF"),
    );
    let rows = project_all(&feed).views.transcript(Vec::new()).rows;
    let subjects: Vec<_> = rows
        .values()
        .filter_map(|row| match row {
            TranscriptRow::Process(process) => process.subject.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        subjects,
        ["gh auth login --with-token <<EOF\\n[redacted]\\nEOF"]
    );
}

/// A cell's nested calls become rows under the row of the `exec` call that
/// started it, in the order the cell made them, without moving the cursor;
/// the parent counts them once settled, and a root turn's terminal ends a
/// nested call its cell left running.
#[test]
fn a_cells_nested_calls_are_rows_under_their_exec_call() {
    use plakd_wire_types::views::presentation::ActivityKind;

    use crate::hosted::cloud::tree::{NestedCallFact, NestedCallStep};

    let (feed, mut views) = single_turn(End::Completed, true, false);
    let (parent_key, parent) = views
        .rows
        .iter()
        .find_map(|(key, row)| row.as_tool().map(|tool| (*key, tool.call_id.clone())))
        .unwrap();
    if let Some(TranscriptRow::Tool(tool)) = views.rows.get_mut(&parent_key) {
        "exec".clone_into(&mut tool.name);
        tool.kind = ActivityKind::Compose;
    }
    let cursor = views.cursor;
    let step = |call: &str, tool: &str, at_ms: u64, step: NestedCallStep| NestedCallFact {
        parent: parent.clone(),
        cell: "cell-1".to_owned(),
        call: call.to_owned(),
        tool: tool.to_owned(),
        canonical: tool.to_owned(),
        at_ms,
        step,
    };
    let sent = |input: &str| NestedCallStep::Sent {
        input: input.to_owned(),
    };
    let first = uuid(901);
    let second = uuid(902);
    let mut writes = ViewWrites::new(cursor);
    assert!(apply_nested(
        &mut views,
        &feed.intents,
        &[
            step(&first, "exec_command", 10, sent(r#"{"cmd":"ls"}"#)),
            step(&second, "view_image", 11, sent(r#"{"path":"a.png"}"#)),
            step(
                &first,
                "exec_command",
                12,
                NestedCallStep::Answered {
                    succeeded: true,
                    text: "a.png".to_owned(),
                },
            ),
        ],
        Some("native-ptc"),
        false,
        &mut writes,
    ));
    assert_eq!(views.cursor, cursor);
    assert_eq!(
        views.state.effective_presentation.as_deref(),
        Some("native-ptc")
    );
    assert_eq!(views.state.nested_revision, 1);
    let children: Vec<_> = views
        .rows
        .iter()
        .filter_map(|(key, row)| {
            row.as_tool()
                .filter(|tool| tool.parent_call_id.as_deref() == Some(parent.as_str()))
                .map(|tool| (*key, tool.clone()))
        })
        .collect();
    assert_eq!(
        children
            .iter()
            .map(|(_, tool)| (
                tool.call_id.as_str(),
                tool.cell_id.as_deref(),
                tool.state.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (first.as_str(), Some("cell-1"), "succeeded"),
            (second.as_str(), Some("cell-1"), "running"),
        ]
    );
    // Both sit at the parent's anchor, after it and before the round's prose.
    for (key, _) in &children {
        assert_eq!(key.anchor, parent_key.anchor);
        assert!(*key > parent_key);
        assert!(key.ordinal < 1 << 31);
        assert_eq!(writes.touched.get(key), Some(&false));
    }
    assert_eq!(
        children[0]
            .1
            .started_at_ms
            .zip(children[0].1.finished_at_ms),
        Some((10, 12))
    );
    let counted = |views: &SessionViews| {
        views.rows[&parent_key]
            .as_tool()
            .and_then(|tool| tool.subject.clone())
    };
    assert_eq!(
        counted(&views),
        Some(crate::hosted::projection_text::compose_counts_subject(
            2, 0, false
        ))
    );

    // A restored cell reports the stored answer again, later: nothing moves.
    let again = step(
        &first,
        "exec_command",
        99,
        NestedCallStep::Answered {
            succeeded: true,
            text: "a.png".to_owned(),
        },
    );
    assert!(!apply_nested(
        &mut views,
        &feed.intents,
        &[again],
        None,
        false,
        &mut writes
    ));
    assert_eq!(views.state.nested_revision, 1);
    assert_eq!(
        views.rows[&children[0].0].as_tool().unwrap().finished_at_ms,
        Some(12)
    );

    // The turn's terminal ends the call the cell left running.
    let mut ended = ViewWrites::new(cursor);
    assert!(apply_nested(
        &mut views,
        &feed.intents,
        &[],
        None,
        true,
        &mut ended
    ));
    assert_eq!(ended.touched, BTreeMap::from([(children[1].0, true)]));
    let second_row = views.rows[&children[1].0].as_tool().unwrap();
    assert_eq!(second_row.state, "interrupted");
    assert_eq!(views.state.nested_revision, 2);

    // The call's answer arrives after all, from a cell that outlived the turn.
    let late = step(
        &second,
        "view_image",
        20,
        NestedCallStep::Answered {
            succeeded: true,
            text: NestedCallStep::text(serde_json::json!({
                "image_url": format!("data:image/png;base64,{}", "A".repeat(20_000)),
                "detail": null,
            })),
        },
    );
    let mut answered = ViewWrites::new(cursor);
    assert!(apply_nested(
        &mut views,
        &feed.intents,
        &[late],
        None,
        false,
        &mut answered
    ));
    assert_eq!(answered.touched, ended.touched);
    let second_row = views.rows[&children[1].0].as_tool().unwrap();
    assert_eq!(second_row.state, "succeeded");
    assert_eq!(views.state.nested_revision, 3);
    let detail = second_row.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("[image/png data URL, 20022 bytes]"),
        "{detail}"
    );
    assert!(!detail.contains("AAAA"));

    // A step whose parent the views do not hold changes nothing.
    let mut orphan = step(&uuid(903), "exec_command", 13, sent("{}"));
    orphan.parent = uuid(904);
    assert!(!apply_nested(
        &mut views,
        &feed.intents,
        &[orphan],
        None,
        false,
        &mut answered
    ));
    assert_eq!(views.state.nested_revision, 3);
}
