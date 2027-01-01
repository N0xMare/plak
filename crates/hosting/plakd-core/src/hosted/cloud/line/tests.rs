#![expect(
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    reason = "a function path cannot name the transaction's higher-ranked lifetime"
)]

use std::path::PathBuf;

use plakd_wire_types::topology::AttemptId;
use rusqlite::Connection;
use serde_json::Value;

use super::*;
use crate::hosted::cloud::sql::{Database as _, NativeDatabase, NativeTransaction};
use crate::hosted::cloud::tree::{HistorySeed, LineControl, WaitResult};
use crate::hosted::cloud::{Receipt, Settlement, Stream};
use crate::hosted::product::CommandEffect;
use crate::orchestration::protocol::{NodeStatus, Tier};
use crate::orchestration::tree::{AgentCommand, AgentCommandKind, NodePlacement, NodeRecord};
use plakous::sessions::feed::FeedRecord;

mod moves;

pub(super) const TREE: &str = "tree:t1";
pub(super) const OPERATION: &str = "tree:t1:root:create";

pub(super) fn line_id() -> NodeLineId {
    let operation = SessionOperationId::new(OPERATION).unwrap();
    let genesis = AgentSessions::genesis_locator_for(&operation).unwrap();
    NodeLineId::parse(&genesis.branch_id().to_string()).unwrap()
}

struct Line {
    db: NativeDatabase,
    object: Object,
    seq: i64,
}

impl Line {
    fn new() -> Self {
        let db = NativeDatabase::hosted(Connection::open_in_memory().unwrap());
        let object = db
            .transaction(|tx| admit(tx, line_object(&line_id()), 0))
            .unwrap();
        Self { db, object, seq: 0 }
    }

    fn restart(&mut self, now: i64) {
        self.object = self
            .db
            .transaction(|tx| admit(tx, line_object(&line_id()), now))
            .unwrap();
    }

    fn tx<T>(
        &self,
        run: impl FnOnce(&ObjectTransaction<'_, NativeTransaction<'_>>) -> Result<T>,
    ) -> T {
        self.db
            .transaction(|tx| run(&self.object.bind(tx)?))
            .unwrap()
    }

    fn envelope(&mut self, msg_id: &str, expect: Expectations, body: Value) -> Envelope {
        self.seq += 1;
        Envelope {
            proto: LINE_REVISION,
            stream: Stream {
                src: TREE.to_owned(),
                dst: line_object(&line_id()),
            },
            seq: self.seq,
            msg_id: msg_id.to_owned(),
            expect,
            body,
        }
    }

    fn deliver(&self, envelope: &Envelope) -> Receipt {
        match self.tx(|p| receive(p, envelope, 0, 10)) {
            Delivery::Receipt(receipt) => receipt,
            other => panic!("unexpected delivery {other:?}"),
        }
    }

    fn send(&mut self, msg_id: &str, expect: Expectations, body: Value) -> Settlement {
        let envelope = self.envelope(msg_id, expect, body);
        self.deliver(&envelope).settlement
    }

    fn create(&mut self) -> Settlement {
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        self.send("create", Expectations::default(), body)
    }

    fn state(&self) -> LineState {
        self.tx(|p| state(p)).unwrap()
    }
}

fn node() -> NodeRecord {
    NodeRecord {
        fold_order: Some(0),
        abandoned_turn: None,
        agent_id: "root".into(),
        parent_agent_id: None,
        depth: 0,
        description: String::new(),
        prompt: String::new(),
        output_schema_json: String::new(),
        schema_digest: String::new(),
        template: None,
        tuple_id: "vendor/model".into(),
        account: "openrouter".into(),
        effort: None,
        status: NodeStatus::Running,
        workspace_id: "w".into(),
        tier: Tier::Mutate,
        attempt_id: Some(AttemptId::new("c1", 1)),
        session_locator: None,
        path: PathBuf::from("/work"),
        branch: None,
        active_turn: false,
        line_id: Some(line_id()),
        epoch_no: 0,
        // The effects tests' runner reports this machine.
        placement: NodePlacement {
            runner_id: Some("fixture-machine".into()),
            workspace: None,
        },
        parent_composition: None,
    }
}

pub(super) fn create(operation: &str) -> LineControl {
    LineControl::Create {
        line: line_id(),
        operation_id: operation.to_owned(),
        node: Box::new(node()),
        home_id: "home".into(),
        settings_revision: 1,
        seed: None,
        composition: None,
        template: None,
        runner: None,
        tools: Vec::new(),
        pinned_composition: None,
        pinned_mcp: None,
    }
}

fn applied(outcome: EffectOutcome) -> Settlement {
    Settlement::Applied(serde_json::to_value(outcome).unwrap())
}

pub(super) fn expect(attempt: &str, head: Option<String>) -> Expectations {
    Expectations {
        line_head: head,
        attempt: Some(AttemptId::from_persisted(attempt.to_owned())),
        tree_revision: None,
    }
}

pub(super) fn submit(command: &str, text: &str) -> Value {
    serde_json::to_value(CommandEffect {
        line_id: line_id(),
        expected_locator: None,
        expected_attempt: None,
        command: AgentCommand::intent(
            command,
            "c1",
            Some(AttemptId::new("c1", 1)),
            AgentCommandKind::Start,
            text,
            Vec::new(),
        ),
        root: None,
    })
    .unwrap()
}

fn interrupt(turn: &str) -> Value {
    serde_json::to_value(LineControl::Interrupt { turn: turn.into() }).unwrap()
}

#[test]
fn create_replies_with_the_derived_genesis_once() {
    let mut line = Line::new();
    let Settlement::Applied(reply) = line.create() else {
        panic!("create was not applied");
    };
    let created: CreatedLine = serde_json::from_value(reply.clone()).unwrap();
    let genesis = line.state().genesis;
    assert_eq!(created.line, line_id());
    assert_eq!(created.head, genesis.to_string());
    assert_eq!(genesis.branch_id().to_string(), line_id().as_str());
    assert!(line.state().unsettled());
    // A resend under a new sequence gets the same reply; another identity does not.
    assert_eq!(line.create(), Settlement::Applied(reply));
    let other = serde_json::to_value(create("tree:t1:other")).unwrap();
    assert_eq!(
        line.send("create-2", Expectations::default(), other),
        applied(EffectOutcome::Rejected)
    );
}

#[test]
fn create_refuses_a_line_that_is_not_its_genesis_branch() {
    let mut line = Line::new();
    let body = serde_json::to_value(create("tree:t1:another-operation")).unwrap();
    assert_eq!(
        line.send("create", Expectations::default(), body),
        applied(EffectOutcome::Rejected)
    );
    assert!(line.tx(|p| state(p)).is_none());
}

#[test]
fn duplicate_submit_returns_the_stored_receipt() {
    let mut line = Line::new();
    line.create();
    let head = Some(line.state().head.to_string());
    let first = line.envelope("s1", expect("c1-a1", head.clone()), submit("cmd-1", "hi"));
    let receipt = line.deliver(&first);
    assert_eq!(receipt.settlement, applied(EffectOutcome::Accepted));
    assert_eq!(line.deliver(&first), receipt);
    line.restart(20);
    assert_eq!(line.deliver(&first), receipt);
    let turn = line.state().turn.unwrap();
    assert_eq!((turn.command.as_str(), turn.text.as_str()), ("cmd-1", "hi"));
    // A resend of the same command under a new sequence admits nothing new.
    assert_eq!(
        line.send(
            "s1-again",
            expect("c1-a1", head.clone()),
            submit("cmd-1", "hi")
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(
        line.send("s2", expect("c1-a1", head), submit("cmd-2", "again")),
        applied(EffectOutcome::Rejected)
    );
}

#[test]
fn expectations_fence_without_applying() {
    let mut line = Line::new();
    assert_eq!(
        line.send("early", Expectations::default(), submit("cmd-0", "x")),
        applied(EffectOutcome::Rejected)
    );
    line.create();
    assert_eq!(
        line.send("s1", expect("c1-a2", None), submit("cmd-1", "x")),
        Settlement::Fenced
    );
    assert_eq!(
        line.send(
            "s2",
            expect("c1-a1", Some("stale".into())),
            submit("cmd-2", "x")
        ),
        Settlement::Fenced
    );
    assert!(line.state().turn.is_none());
}

#[test]
fn interrupt_names_an_exact_turn_and_close_settles_once() {
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    assert_eq!(
        line.send("i0", Expectations::default(), interrupt("turn-1")),
        applied(EffectOutcome::Rejected)
    );
    line.send("s1", expect("c1-a1", None), submit("cmd-1", "hi"));
    line.tx(|p| record_turn(p, "cmd-1", "turn-1"));
    assert!(
        line.db
            .transaction(|tx| settle_turn(&line.object.bind(tx)?, "cmd-1", Some("turn-1")))
            .is_err(),
        "a turn never settles without a published fact"
    );
    assert_eq!(
        line.send("i1", Expectations::default(), interrupt("turn-2")),
        applied(EffectOutcome::Rejected)
    );
    assert_eq!(
        line.send("i2", Expectations::default(), interrupt("turn-1")),
        applied(EffectOutcome::Accepted)
    );
    assert!(line.state().turn.unwrap().interrupt);
    publish(&line, 2, terminal_fact("cmd-1"));
    assert_eq!(line.state().turn.unwrap().fact, Some(TurnFact::Terminal));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));
    assert!(!line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));
    // An interrupt for the settled turn changes nothing.
    assert_eq!(
        line.send("i3", Expectations::default(), interrupt("turn-1")),
        applied(EffectOutcome::Accepted)
    );

    let close = serde_json::to_value(LineControl::Close).unwrap();
    assert_eq!(
        line.send("c1", Expectations::default(), close.clone()),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(
        line.send("s3", expect("c1-a1", None), submit("cmd-3", "late")),
        applied(EffectOutcome::Rejected)
    );
    assert!(line.state().unsettled());
    assert!(line.tx(|p| settle_close(p)));
    assert!(!line.tx(|p| settle_close(p)));
    assert_eq!(line.state().phase, Phase::Closed);
    assert_eq!(
        line.send("c2", Expectations::default(), close),
        applied(EffectOutcome::Accepted)
    );
}

#[test]
fn admission_shares_one_generation_and_rederives_the_drive_timer() {
    let mut line = Line::new();
    line.create();
    let first = line.object.generation();
    line.restart(100);
    assert_eq!(line.object.generation(), first + 1);
    assert_eq!(
        host_instance(&line.object),
        format!("{}:{}", line_object(&line_id()), first + 1)
    );
    let app = line.tx(|p| {
        Ok(p.sql()
            .optional("SELECT app FROM cloud_admission", &[], |row| {
                Ok(row.text(0)?.to_owned())
            })?)
    });
    assert_eq!(app.as_deref(), Some(LINE_APP));
    assert_eq!(line.tx(|p| p.next_alarm()), Some(100));
    assert!(line.tx(|p| take_due(p, 100)).drive);
    assert_eq!(line.tx(|p| p.next_alarm()), Some(100 + DRIVE_INTERVAL_MS));
    // A settled line has no drive timer after reset.
    line.tx(|p| {
        p.sql()
            .run("UPDATE line_state SET created=1,phase='closed'", &[])?;
        Ok(())
    });
    line.restart(200);
    assert_eq!(line.tx(|p| p.next_alarm()), None);
}

#[test]
fn wait_results_are_kept_once_by_call() {
    let mut line = Line::new();
    let wait = |timed_out: bool| {
        serde_json::to_value(LineControl::WaitResult {
            call: "call-1".into(),
            result: WaitResult {
                timed_out,
                ..WaitResult::default()
            },
        })
        .unwrap()
    };
    assert_eq!(
        line.send("w0", Expectations::default(), wait(false)),
        applied(EffectOutcome::Rejected)
    );
    line.create();
    line.tx(|p| topology_call(p, "call-1", &list_tool(), false, 10));
    assert_eq!(
        line.send("w1", Expectations::default(), wait(true)),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(
        line.send("w2", Expectations::default(), wait(true)),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(
        line.send("w3", Expectations::default(), wait(false)),
        applied(EffectOutcome::Rejected)
    );
}

#[test]
fn a_seeded_create_records_only_its_exact_seed() {
    let mut line = Line::new();
    let other = NodeLineId::parse("00000000-0000-4000-8000-000000000001").unwrap();
    let seed = HistorySeed {
        source_line: other,
        source_head: line_id_head(),
        history_digest: "11".repeat(32),
        moved: None,
    };
    let seeded = |seed: HistorySeed| {
        let LineControl::Create {
            line,
            operation_id,
            node,
            home_id,
            settings_revision,
            ..
        } = create(OPERATION)
        else {
            unreachable!()
        };
        serde_json::to_value(LineControl::Create {
            line,
            operation_id,
            node,
            home_id,
            settings_revision,
            seed: Some(seed),
            composition: None,
            pinned_composition: None,
            pinned_mcp: None,
            template: None,
            runner: None,
            tools: Vec::new(),
        })
        .unwrap()
    };
    let Settlement::Applied(reply) =
        line.send("fork", Expectations::default(), seeded(seed.clone()))
    else {
        panic!("seeded create was not applied");
    };
    let created: CreatedLine = serde_json::from_value(reply).unwrap();
    assert_eq!(created.seed.as_ref(), Some(&seed));
    assert_eq!(line.state().seed, Some(seed.clone()));
    assert!(!line.state().created);
    let changed = HistorySeed {
        history_digest: "22".repeat(32),
        ..seed
    };
    assert_eq!(
        line.send("fork-2", Expectations::default(), seeded(changed)),
        applied(EffectOutcome::Rejected)
    );
}

fn line_id_head() -> String {
    let operation = SessionOperationId::new("tree:t1:source").unwrap();
    AgentSessions::genesis_locator_for(&operation)
        .unwrap()
        .to_string()
}

const TURN_ID: &str = "01a249e3-aa1b-7f5d-828a-6297597b7365";

fn record(line: &Line, seq: u64, facts: Value) -> FeedRecord {
    let genesis = line.state().genesis;
    serde_json::from_value(serde_json::json!({
        "header": {
            "session_id": genesis.session_id().to_string(),
            "seq": seq,
            "branch_id": genesis.branch_id().to_string(),
            "committed_at_ms": 1,
            "change": {"lease_released": {"head": genesis.checkpoint_id().to_string(), "fence": 1}},
        },
        "facts": facts,
    }))
    .unwrap()
}

fn publish(line: &Line, seq: u64, facts: Value) {
    let record = record(line, seq, facts);
    line.tx(|p| publish_feed(p, &[record], &ReadCache::default(), &[], None, None, 10));
}

fn terminal_fact(command: &str) -> Value {
    serde_json::json!([{"turn_terminal": {
        "turn_id": TURN_ID,
        "command_id": command,
        "outcome": {"failed": {"context": null, "kind": "model", "model_kind": "authentication"}},
        "closed_exchange": false,
        "steering_settled_unapplied": false,
        "usage": {
            "local_tool_attempts": 0,
            "model": {"cache_write_tokens": 0, "cached_input_tokens": 0, "cost_micros": null,
                "input_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0},
            "model_operations": 1,
            "model_operations_reporting_usage": 0,
            "usage_reports_missing_cost": 1,
        },
    }}])
}

fn completed_fact(command: &str) -> Value {
    let mut fact = terminal_fact(command);
    fact[0]["turn_terminal"]["outcome"] = serde_json::json!({"completed": {"finish": "stop"}});
    fact
}

fn rejected_fact(command: &str) -> Value {
    serde_json::json!([{"command_rejected": {
        "command_id": command,
        "kind": {"root": {"origin": "user_prompt"}},
        "error": "backpressure",
    }}])
}

fn open_with_turn(command: &str) -> Line {
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    assert_eq!(
        line.send("s", expect("c1-a1", None), submit(command, "hi")),
        applied(EffectOutcome::Accepted)
    );
    line
}

#[test]
fn unrecorded_start_refusals_never_settle() {
    use super::actor::{StartRefusal, start_refusal};
    use plakous::agent::ControlErrorKind;
    for kind in [ControlErrorKind::Shutdown, ControlErrorKind::OutcomeUnknown] {
        assert_eq!(start_refusal(kind), StartRefusal::Reopen, "{kind:?}");
    }
    for kind in [
        ControlErrorKind::Backpressure,
        ControlErrorKind::StoragePressure,
        ControlErrorKind::LedgerFull,
        ControlErrorKind::AdmissionRejected,
        ControlErrorKind::QueueFull,
        ControlErrorKind::Internal,
    ] {
        assert_eq!(start_refusal(kind), StartRefusal::Retry, "{kind:?}");
    }
    // Without a published fact the turn stays admitted and cannot settle.
    let line = open_with_turn("cmd-1");
    publish(&line, 2, serde_json::json!([]));
    assert_eq!(line.state().turn.unwrap().fact, None);
    assert!(
        line.db
            .transaction(|tx| settle_turn(&line.object.bind(tx)?, "cmd-1", None))
            .is_err()
    );
    // A recorded CommandRejected for another command changes nothing.
    publish(&line, 3, rejected_fact("cmd-other"));
    assert_eq!(line.state().turn.unwrap().fact, None);
    // The recorded rejection of this command settles it.
    publish(&line, 4, rejected_fact("cmd-1"));
    assert_eq!(line.state().turn.unwrap().fact, Some(TurnFact::Rejected));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", None)));
    assert!(line.state().turn.is_none());
}

#[test]
fn a_committed_terminal_settles_whatever_its_outcome() {
    // A RecoveryRequired result still settles once its terminal is published.
    let line = open_with_turn("cmd-1");
    line.tx(|p| record_turn(p, "cmd-1", TURN_ID));
    publish(&line, 2, terminal_fact("cmd-1"));
    assert_eq!(line.state().turn.unwrap().fact, Some(TurnFact::Terminal));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some(TURN_ID))));
    assert!(!line.tx(|p| settle_turn(p, "cmd-1", Some(TURN_ID))));
    // Replaying the same published record does not reopen anything.
    publish(&line, 2, terminal_fact("cmd-1"));
    assert!(line.state().turn.is_none());
}

#[test]
fn a_recovered_answer_waits_for_an_admitted_turn_and_never_starts_one() {
    let line = open_with_turn("cmd-1");
    line.tx(|p| record_turn(p, "cmd-1", TURN_ID));
    line.tx(|p| queue_line_steer(p, "recovered:00ff", "late answer", 10));
    // The running turn may take it as a steer.
    assert_eq!(line.tx(|p| pending_steers(p, TURN_ID)).len(), 1);
    // If it does not, settling the turn neither promotes it into a turn the
    // tree never admitted nor drops it.
    publish(&line, 2, terminal_fact("cmd-1"));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some(TURN_ID))));
    assert!(line.state().turn.is_none());
    let waiting = line.tx(|p| pending_steers(p, "turn-2"));
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].command, "recovered:00ff");
    assert_eq!(waiting[0].text, "late answer");
}

#[test]
fn commands_are_validated_and_remembered_past_pruning() {
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    assert_eq!(
        line.send("empty", expect("c1-a1", None), submit("cmd-empty", "")),
        applied(EffectOutcome::Rejected)
    );
    assert_eq!(
        line.send("bad-id", expect("c1-a1", None), submit("", "hi")),
        applied(EffectOutcome::Rejected)
    );
    for index in 0..70_u64 {
        let command = format!("cmd-{index}");
        assert_eq!(
            line.send(&command, expect("c1-a1", None), submit(&command, "hi")),
            applied(EffectOutcome::Accepted)
        );
        publish(&line, index + 2, rejected_fact(&command));
        assert!(line.tx(|p| settle_turn(p, &command, None)));
    }
    // The first turn row was pruned; its command identity was not.
    assert_eq!(
        line.send("again", expect("c1-a1", None), submit("cmd-0", "hi")),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(
        line.send("changed", expect("c1-a1", None), submit("cmd-0", "other")),
        applied(EffectOutcome::Rejected)
    );
    assert!(line.state().turn.is_none());
}

#[test]
fn invalid_control_never_falls_through_to_a_bare_command() {
    let mut line = Line::new();
    line.create();
    let command = submit("cmd-1", "hi");
    let mut body = command.clone();
    body["op"] = "unknown".into();
    let invalid = line.envelope("invalid", Expectations::default(), body);
    for _ in 0..2 {
        assert_eq!(
            line.deliver(&invalid).settlement,
            Settlement::Applied("rejected".into())
        );
        assert!(line.state().turn.is_none());
        line.restart(11);
    }
    assert_eq!(
        line.send("bare", Expectations::default(), command),
        Settlement::Applied("accepted".into())
    );
}

#[test]
fn only_the_owning_tree_and_the_exact_create_are_accepted() {
    let mut line = Line::new();
    line.create();
    let mut foreign = line.envelope("foreign", Expectations::default(), submit("cmd-1", "hi"));
    foreign.stream.src = "tree:other".to_owned();
    // Another source is its own stream; its first sequence applies but is refused.
    foreign.seq = 1;
    line.seq -= 1;
    assert_eq!(
        line.deliver(&foreign).settlement,
        applied(EffectOutcome::Rejected)
    );
    let LineControl::Create {
        line: id,
        operation_id,
        node,
        settings_revision,
        seed,
        ..
    } = create(OPERATION)
    else {
        unreachable!()
    };
    let changed = serde_json::to_value(LineControl::Create {
        line: id,
        operation_id,
        node,
        home_id: "another-home".into(),
        settings_revision,
        seed,
        composition: None,
        template: None,
        runner: None,
        tools: Vec::new(),
        pinned_composition: None,
        pinned_mcp: None,
    })
    .unwrap();
    assert_eq!(
        line.send("create-again", Expectations::default(), changed),
        applied(EffectOutcome::Rejected)
    );
}

#[test]
fn a_repeated_create_compares_only_its_immutable_identity() {
    let mut line = Line::new();
    line.create();
    let LineControl::Create {
        line: id,
        operation_id,
        mut node,
        home_id,
        settings_revision,
        seed,
        ..
    } = create(OPERATION)
    else {
        unreachable!()
    };
    // Mutable tree fields may differ in a later create message.
    node.description = "renamed".to_owned();
    let repeated = serde_json::to_value(LineControl::Create {
        line: id,
        operation_id,
        node,
        home_id,
        settings_revision,
        seed,
        composition: None,
        template: None,
        runner: None,
        tools: Vec::new(),
        pinned_composition: None,
        pinned_mcp: None,
    })
    .unwrap();
    assert_ne!(
        line.send("create-repeated", Expectations::default(), repeated),
        applied(EffectOutcome::Rejected)
    );
}

#[test]
fn closing_an_uncreated_line_closes_at_once() {
    let mut line = Line::new();
    line.create();
    let close = serde_json::to_value(LineControl::Close).unwrap();
    assert_eq!(
        line.send("close", Expectations::default(), close),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().phase, Phase::Closed);
    assert!(!line.state().unsettled());
    assert_eq!(line.tx(|p| p.next_alarm()), None);
}

#[test]
fn a_refused_seed_settles_and_reports_once() {
    let mut line = Line::new();
    let other = NodeLineId::parse("00000000-0000-4000-8000-000000000001").unwrap();
    let seed = HistorySeed {
        source_line: other,
        source_head: line_id_head(),
        history_digest: "11".repeat(32),
        moved: None,
    };
    let LineControl::Create {
        line: id,
        operation_id,
        node,
        home_id,
        settings_revision,
        ..
    } = create(OPERATION)
    else {
        unreachable!()
    };
    let body = serde_json::to_value(LineControl::Create {
        line: id,
        operation_id,
        node,
        home_id,
        settings_revision,
        seed: Some(seed),
        composition: None,
        template: None,
        runner: None,
        tools: Vec::new(),
        pinned_composition: None,
        pinned_mcp: None,
    })
    .unwrap();
    line.send("fork", Expectations::default(), body);
    assert!(line.tx(|p| refuse_seed(p, "history does not match", 10)));
    assert!(!line.tx(|p| refuse_seed(p, "history does not match", 11)));
    assert_eq!(line.state().phase, Phase::SeedRefused);
    assert!(!line.state().unsettled());
    let refused: Vec<_> = line
        .tx(|p| p.pending(TREE, 100))
        .into_iter()
        .filter(|envelope| envelope.body["kind"] == "seed_refused")
        .collect();
    assert_eq!(refused.len(), 1);
    let close = serde_json::to_value(LineControl::Close).unwrap();
    line.send("close", Expectations::default(), close);
    assert_eq!(line.state().phase, Phase::Closed);
}

/// The commitment of [`seed_fixture`]; the workerd harness checks the
/// wasm32 build against the same value.
const SEED_FIXTURE_DIGEST: &str =
    "6355a77032bf3d44aff3e490d908cdb7194aaae2b194e8bf50b027843ef53a40";

#[test]
fn the_seed_commitment_is_stable_across_builds_and_transfer() {
    let (history, line, source) = seed_fixture().unwrap();
    let digest = history.line_seed_digest(line, source).unwrap();
    assert_eq!(digest, SEED_FIXTURE_DIGEST);
    // The transfer document carries the same history.
    let transferred: LineHistory = serde_json::from_slice(
        &serde_json::to_vec(&LineHistory::from_portable(&history).unwrap()).unwrap(),
    )
    .unwrap();
    let received = transferred.into_portable().unwrap();
    assert_eq!(received.line_seed_digest(line, source).unwrap(), digest);
    // Any other source head changes the commitment.
    let (_, _, other) = seed_fixture().unwrap();
    assert_eq!(other, source);
    let moved = SessionLocator::new(
        source.session_id(),
        source.branch_id(),
        line_id_genesis().checkpoint_id(),
    );
    assert_ne!(received.line_seed_digest(line, moved).unwrap(), digest);

    // An export document written before `job_notices` existed still decodes
    // cleanly, and empty `job_notices` is omitted on serialization.
    let encoded_empty =
        serde_json::to_value(LineHistory::from_portable(&history).unwrap()).unwrap();
    assert!(
        encoded_empty.get("job_notices").is_none(),
        "{encoded_empty}"
    );
    let legacy: LineHistory = serde_json::from_value(encoded_empty).unwrap();
    assert_eq!(
        legacy
            .into_portable()
            .unwrap()
            .line_seed_digest(line, source)
            .unwrap(),
        digest
    );

    // Carried job notices survive transfer and bind the seed commitment.
    let notice = PortableJobNotice {
        number: 1,
        command: "sleep 30".to_owned(),
        started_at: plakous::model::Timestamp::new(1_700_000_000, 0).unwrap(),
        outcome: plakous::sessions::PortableJobOutcome::Stopped {
            by: plakous::tools::JobStopReason::User,
        },
        elapsed: std::time::Duration::from_secs(2),
        tail: String::new(),
    };
    let with_notice = history.with_job_notices(vec![notice]).unwrap();
    let notice_digest = with_notice.line_seed_digest(line, source).unwrap();
    assert_ne!(notice_digest, digest);
    let transferred_notice: LineHistory = serde_json::from_slice(
        &serde_json::to_vec(&LineHistory::from_portable(&with_notice).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        transferred_notice
            .into_portable()
            .unwrap()
            .line_seed_digest(line, source)
            .unwrap(),
        notice_digest
    );
}

#[test]
fn an_export_carrying_provider_replay_survives_transfer() {
    use plakous::model::{
        Actor, ContentBlock, ConversationItem, DataClassification, HistorySegmentKind, OpaqueBlock,
        OpaqueFallback, ProtocolId, Provenance, ReplayEnvelope, ReplayKindId, ReplayScope,
    };
    let (history, line, source) = seed_fixture().unwrap();
    let replay = ReplayEnvelope::new(
        ProtocolId::new("test.protocol").unwrap(),
        None,
        ReplayScope::Protocol,
        ReplayKindId::new("test.replay").unwrap(),
        1,
        DataClassification::Public,
        serde_json::value::RawValue::from_string(r#"{"encrypted":"opaque"}"#.to_owned()).unwrap(),
    )
    .unwrap();
    let opaque = ConversationItem::new(
        "00000000-0000-4000-8000-000000000003".parse().unwrap(),
        Actor::Assistant,
        vec![ContentBlock::Opaque(
            OpaqueBlock::new(
                replay,
                OpaqueFallback::SemanticSummary("summary".to_owned()),
            )
            .unwrap(),
        )],
        Provenance::ModelOutput,
    )
    .unwrap();
    let mut exported = LineHistory::from_portable(&history).unwrap();
    exported
        .segments
        .push(HistorySegment::new(HistorySegmentKind::ReasoningReplay, vec![opaque]).unwrap());
    let sent = ExportReply::Export(Box::new(LineExport {
        line: NodeLineId::parse(&line.to_string()).unwrap(),
        head: source.to_string(),
        history: exported,
        history_digest: "00".repeat(32),
    }));
    let received: ExportReply =
        serde_json::from_slice(&serde_json::to_vec(&sent).unwrap()).unwrap();
    assert_eq!(received, sent);
}

fn line_id_genesis() -> SessionLocator {
    let operation = SessionOperationId::new(OPERATION).unwrap();
    AgentSessions::genesis_locator_for(&operation).unwrap()
}

fn list_tool() -> TopologyTool {
    TopologyTool::ListAgents(crate::orchestration::protocol::ListAgentsRequest::default())
}

/// The outbox frame for `call`, and a receipt the tree would store for it.
fn topology_receipt(line: &Line, call: &str, settlement: Settlement) -> (Envelope, Receipt) {
    let frame = line
        .tx(|p| p.pending(TREE, 32))
        .into_iter()
        .find(|frame| frame.msg_id == call)
        .expect("topology call is in the outbox");
    let receipt = Receipt {
        proto: frame.proto,
        admitted_revision: 1,
        stream: frame.stream.clone(),
        seq: frame.seq,
        msg_id: frame.msg_id.clone(),
        settlement,
    };
    (frame, receipt)
}

#[test]
fn a_parked_topology_wait_completes_with_the_trees_wait_result() {
    let mut line = Line::new();
    line.create();
    assert_eq!(
        line.tx(|p| topology_call(p, "topology:w", &list_tool(), false, 10)),
        None
    );
    let pending = serde_json::to_value(TopologyReply::Pending).unwrap();
    let (frame, receipt) = topology_receipt(&line, "topology:w", Settlement::Applied(pending));
    line.tx(|p| record_topology_receipt(p, &frame, &receipt));
    assert_eq!(
        line.tx(|p| topology_call(p, "topology:w", &list_tool(), false, 11)),
        None
    );
    let result = WaitResult {
        timed_out: true,
        ..WaitResult::default()
    };
    line.send(
        "wait",
        Expectations::default(),
        serde_json::to_value(LineControl::WaitResult {
            call: "topology:w".to_owned(),
            result: result.clone(),
        })
        .unwrap(),
    );
    assert_eq!(
        line.tx(|p| topology_call(p, "topology:w", &list_tool(), false, 12)),
        Some(TopologyReply::Completed {
            result: serde_json::to_value(&result).unwrap()
        })
    );
}

#[test]
fn a_cells_parked_wait_answers_the_trees_refusal_unless_its_result_came() {
    let result = WaitResult::default();
    // The `Pending` receipt may also arrive after the refusal when the batch
    // response carrying it was lost and the call was redelivered.
    for (call, result_first, receipt_first) in [
        ("topology:n", false, true),
        ("topology:k", true, true),
        ("topology:r", false, false),
    ] {
        let mut line = Line::new();
        line.create();
        assert_eq!(
            line.tx(|p| topology_call(p, call, &list_tool(), true, 10)),
            None
        );
        let sent = line.tx(|p| p.pending(TREE, 32)).pop().unwrap();
        assert_eq!(
            sent.body["nested"], true,
            "the tree learns the call is a cell's"
        );
        let pending = serde_json::to_value(TopologyReply::Pending).unwrap();
        let (frame, receipt) = topology_receipt(&line, call, Settlement::Applied(pending));
        if receipt_first {
            line.tx(|p| record_topology_receipt(p, &frame, &receipt));
        }
        if result_first {
            line.send(
                "wait",
                Expectations::default(),
                serde_json::to_value(LineControl::WaitResult {
                    call: call.to_owned(),
                    result: result.clone(),
                })
                .unwrap(),
            );
        }
        line.send(
            "refused",
            Expectations::default(),
            serde_json::to_value(LineControl::WaitRefused {
                call: call.to_owned(),
                code: TopologyErrorCode::WaitCallerSettled,
                message: "the turn ended".to_owned(),
            })
            .unwrap(),
        );
        if !receipt_first {
            line.tx(|p| record_topology_receipt(p, &frame, &receipt));
        }
        let expected = if result_first {
            TopologyReply::Completed {
                result: serde_json::to_value(&result).unwrap(),
            }
        } else {
            TopologyReply::Refused {
                code: TopologyErrorCode::WaitCallerSettled,
                message: "the turn ended".to_owned(),
            }
        };
        assert_eq!(
            line.tx(|p| topology_call(p, call, &list_tool(), true, 11)),
            Some(expected),
            "{call}"
        );
    }
}

/// The calls that still hold a topology receipt, and those holding a wait
/// result.
fn receipts(line: &Line) -> (Vec<String>, Vec<String>) {
    let calls = |table: &str| {
        line.tx(|p| {
            let mut calls = Vec::new();
            p.sql().visit(
                &format!("SELECT call FROM {table} ORDER BY call"),
                &[],
                |row| {
                    calls.push(row.text(0)?.to_owned());
                    Ok(())
                },
            )?;
            Ok(calls)
        })
    };
    (calls("line_topology"), calls("line_wait"))
}

#[test]
fn consumed_topology_receipts_are_reaped_and_open_ones_kept() {
    let mut line = open_with_turn("cmd-1");
    let completed = TopologyReply::Completed {
        result: serde_json::json!({"agents": []}),
    };
    let result = WaitResult::default();
    // Model calls answered and parked (`m`, `w`); a cell's call answered
    // but not stored, as a parked cell's (`c`); one it stored (`s`); one the
    // tree has not answered (`u`); and a cell's parked wait the tree
    // answered (`p`).
    for (call, nested) in [
        ("topology:m", false),
        ("topology:w", false),
        ("topology:c", true),
        ("topology:s", true),
        ("topology:u", true),
        ("topology:p", true),
    ] {
        assert_eq!(
            line.tx(|p| topology_call(p, call, &list_tool(), nested, 10)),
            None
        );
    }
    let answer = |line: &Line, call: &str, reply: &TopologyReply| {
        let body = serde_json::to_value(reply).unwrap();
        let (frame, receipt) = topology_receipt(line, call, Settlement::Applied(body));
        line.tx(|p| record_topology_receipt(p, &frame, &receipt));
    };
    for call in ["topology:m", "topology:c", "topology:s"] {
        answer(&line, call, &completed);
    }
    for call in ["topology:w", "topology:p"] {
        answer(&line, call, &TopologyReply::Pending);
        line.send(
            call,
            Expectations::default(),
            serde_json::to_value(LineControl::WaitResult {
                call: call.to_owned(),
                result: result.clone(),
            })
            .unwrap(),
        );
    }
    line.tx(|p| reap_cell_answer(p, "topology:s"));
    // An unanswered cell call is not reaped by a store notice.
    line.tx(|p| reap_cell_answer(p, "topology:u"));
    publish(&line, 2, terminal_fact("cmd-1"));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));
    assert_eq!(
        receipts(&line),
        (
            vec![
                "topology:c".to_owned(),
                "topology:p".to_owned(),
                "topology:u".to_owned()
            ],
            vec!["topology:p".to_owned()]
        )
    );
    // The kept cell calls answer as before in a later turn, and a reaped
    // call's late wait result keeps nothing.
    assert_eq!(
        line.tx(|p| topology_call(p, "topology:c", &list_tool(), true, 11)),
        Some(completed)
    );
    assert_eq!(
        line.tx(|p| topology_call(p, "topology:p", &list_tool(), true, 11)),
        Some(TopologyReply::Completed {
            result: serde_json::to_value(&result).unwrap()
        })
    );
    assert_eq!(
        line.tx(|p| topology_call(p, "topology:u", &list_tool(), true, 11)),
        None
    );
    line.send(
        "late",
        Expectations::default(),
        serde_json::to_value(LineControl::WaitResult {
            call: "topology:m".to_owned(),
            result,
        })
        .unwrap(),
    );
    assert_eq!(receipts(&line).1, vec!["topology:p".to_owned()]);
    // A closed line runs no cell again.
    line.send(
        "close",
        Expectations::default(),
        serde_json::to_value(LineControl::Close).unwrap(),
    );
    assert!(line.tx(|p| settle_close(p)));
    assert_eq!(receipts(&line), (Vec::new(), Vec::new()));
}

#[test]
fn stored_cell_answers_ride_ahead_of_the_next_published_records() {
    let line = open_with_turn("cmd-1");
    let answers = ["topology:a".to_owned(), "topology:b".to_owned()];
    // A page with nothing new to publish carries none of them.
    publish(&line, 2, serde_json::json!([]));
    let stale = record(&line, 2, serde_json::json!([]));
    assert_eq!(
        line.tx(|p| publish_feed(p, &[stale], &ReadCache::default(), &answers, None, None, 10)),
        (0, 0)
    );
    let fresh = record(&line, 3, terminal_fact("cmd-1"));
    assert_eq!(
        line.tx(|p| publish_feed(p, &[fresh], &ReadCache::default(), &answers, None, None, 11)),
        (1, 2)
    );
    let page = line.tx(|p| p.pending(TREE, 32)).pop().unwrap();
    assert_eq!(page.body["kind"], "facts");
    assert_eq!(page.body["cell_answers"], serde_json::json!(answers));
}

#[test]
fn only_the_page_with_the_active_turns_terminal_carries_its_timing() {
    use plakd_wire_types::v14::{TimingPhase, TurnMark, TurnTiming};
    let line = open_with_turn("cmd-1");
    let mut timing = TurnTiming::default();
    timing.push(TurnMark {
        phase: TimingPhase::Admitted,
        at_ms: 5,
        detail: None,
    });
    let publish = |record: FeedRecord| {
        line.tx(|p| {
            publish_feed(
                p,
                &[record],
                &ReadCache::default(),
                &[],
                None,
                Some((&timing, None)),
                10,
            )
        });
        line.tx(|p| p.pending(TREE, 32)).pop().unwrap().body
    };
    assert!(
        publish(record(&line, 2, serde_json::json!([])))
            .get("timing")
            .is_none()
    );
    let mut terminal = serde_json::to_value(record(&line, 3, terminal_fact("cmd-1"))).unwrap();
    terminal["header"]["committed_at_ms"] = 9.into();
    let page = publish(serde_json::from_value(terminal).unwrap());
    assert_eq!(
        page["timing"],
        serde_json::json!({"marks": [{"phase": "admitted", "at_ms": 5},
            {"phase": "turn_ended", "at_ms": 9}], "elided": 0})
    );
}

/// The page with the turn's end carries what the turn left unfinished, at most
/// as much as a page takes. The end goes without what does not fit beside it,
/// and that of a turn that completed left nothing.
#[test]
fn a_turns_end_carries_its_unfinished_reply_within_a_page() {
    let reply = UnfinishedReply {
        turn: TURN_ID.to_owned(),
        reply: "r".to_owned(),
        text: "\u{1}".repeat(40_000),
    };
    let filler = |bytes: usize| serde_json::json!({"session_created": {"operation_id": "x".repeat(bytes), "seeded": false}});
    let failed = terminal_fact("cmd-1")[0].clone();
    let completed = completed_fact("cmd-1")[0].clone();
    // Records with this much beside the end or before it: the pages, by
    // whether they have the end and the reply.
    for (end, beside, before, pages) in [
        (&failed, 0, 0, &[(true, true)][..]),
        (
            &failed,
            0,
            FACTS_BYTES - 200_000,
            &[(false, false), (true, true)],
        ),
        (&failed, FACTS_BYTES - 200_000, 0, &[(true, false)]),
        (&completed, 0, 0, &[(true, false)]),
    ] {
        let line = open_with_turn("cmd-1");
        let records = [
            record(&line, 2, serde_json::json!([filler(before)])),
            record(&line, 3, serde_json::json!([filler(beside), end])),
            record(&line, 4, serde_json::json!([])),
        ];
        line.tx(|p| {
            let reads = ReadCache::default();
            let end = (&TurnTiming::default(), Some(&reply));
            publish_feed(p, &records, &reads, &[], None, Some(end), 10)
        });
        let sent = line.tx(|p| p.pending(TREE, 32));
        let sent: Vec<_> = sent
            .iter()
            .filter(|envelope| envelope.body.get("records").is_some())
            .map(|envelope| {
                assert!(envelope.body.to_string().len() <= FACTS_BYTES + 1_000);
                let has_end = envelope.body["records"]
                    .to_string()
                    .contains("turn_terminal");
                (has_end, envelope.body.get("unfinished").is_some())
            })
            .collect();
        assert_eq!(sent, pages, "{beside} {before}");
    }
}

#[test]
fn a_fenced_or_pruned_topology_receipt_answers_attempt_mismatch() {
    for settlement in [Settlement::Fenced, Settlement::AlreadyApplied] {
        let mut line = Line::new();
        line.create();
        line.tx(|p| topology_call(p, "topology:f", &list_tool(), false, 10));
        let (frame, receipt) = topology_receipt(&line, "topology:f", settlement);
        line.tx(|p| record_topology_receipt(p, &frame, &receipt));
        assert!(matches!(
            line.tx(|p| topology_call(p, "topology:f", &list_tool(), false, 11)),
            Some(TopologyReply::Refused {
                code: TopologyErrorCode::AttemptMismatch,
                ..
            })
        ));
    }
}

#[test]
fn a_replayed_topology_call_returns_its_recorded_reply_without_resending() {
    let mut line = Line::new();
    line.create();
    line.tx(|p| topology_call(p, "topology:r", &list_tool(), false, 10));
    let completed = TopologyReply::Completed {
        result: serde_json::json!({"agents": []}),
    };
    let (frame, receipt) = topology_receipt(
        &line,
        "topology:r",
        Settlement::Applied(serde_json::to_value(&completed).unwrap()),
    );
    line.tx(|p| record_topology_receipt(p, &frame, &receipt));
    let frames = line.tx(|p| p.pending(TREE, 32)).len();
    for now in [11, 12] {
        assert_eq!(
            line.tx(|p| topology_call(p, "topology:r", &list_tool(), false, now)),
            Some(completed.clone())
        );
    }
    assert_eq!(line.tx(|p| p.pending(TREE, 32)).len(), frames);
}

#[test]
fn refusing_a_line_is_idempotent_and_reports_once() {
    let mut line = Line::new();
    line.create();
    assert!(line.tx(|p| refuse_line(p, "configure refused", 10)));
    assert!(!line.tx(|p| refuse_line(p, "configure refused", 11)));
    assert_eq!(line.state().phase, Phase::Refused);
    let refusals = line
        .tx(|p| p.pending(TREE, 32))
        .into_iter()
        .filter(|frame| frame.msg_id.starts_with("line-refused"))
        .count();
    assert_eq!(refusals, 1);
}

#[test]
fn backoff_survives_restarts_and_refuses_at_the_bound() {
    let mut line = Line::new();
    line.create();
    let mut delays = Vec::new();
    for attempt in 1..MAX_LINE_FAILURES {
        let now = i64::from(attempt) * 1_000;
        let Backoff::RetryAt(at) = line.tx(|p| back_off(p, "start refused", now)) else {
            panic!("refused before the bound at attempt {attempt}");
        };
        delays.push(at - now);
        // An eviction between attempts keeps the count.
        line.restart(now);
    }
    assert_eq!(delays[..3], [2_000, 4_000, 8_000]);
    assert!(delays.iter().all(|delay| *delay <= LINE_RETRY_MS.1));
    assert_eq!(
        line.tx(|p| back_off(p, "start refused", 99_000)),
        Backoff::Refused
    );
    assert_eq!(line.state().phase, Phase::Refused);

    let mut fresh = Line::new();
    fresh.create();
    fresh.tx(|p| back_off(p, "start refused", 1));
    fresh.tx(|p| clear_failures(p));
    assert_eq!(
        fresh.tx(|p| back_off(p, "start refused", 2)),
        Backoff::RetryAt(2 + 2_000)
    );
}

/// Admission drops every local timer, so a line whose jobs outlived its last
/// turn would never be woken by their end unless admission re-arms the watch.
#[test]
fn admission_rearms_the_job_watch_only_while_jobs_are_watched() {
    let mut line = Line::new();
    line.create();
    let watch = |line: &Line, watched: Vec<u32>| {
        line.tx(|p| {
            let mut record = runner::host(p)?;
            record.watched = watched.clone();
            record.watch_ms = 20_000;
            runner::set_host(p, &record)
        });
    };
    watch(&line, vec![2]);
    line.restart(100);
    assert!(line.tx(|p| take_due(p, 100)).job_watch);
    watch(&line, Vec::new());
    line.restart(200);
    assert!(!line.tx(|p| take_due(p, 200)).job_watch);
}

#[test]
fn runner_calls_are_claimed_answered_and_renewed_per_generation() {
    use plakous::runner::protocol::{LineOwner, Operation, Request, RequestClass, RunnerFrame};

    let mut line = Line::new();
    line.create();
    // The default create names no runner, so no placement is recorded.
    assert_eq!(line.tx(|p| runner::placement(p)), None);
    line.tx(|p| {
        p.sql().run(
            "INSERT INTO line_runner VALUES(1,'mac','/work','/work')",
            &[],
        )?;
        Ok(())
    });
    let request = Request {
        request_id: "line:x:1.1".into(),
        class: RequestClass::EffectCall {
            call_id: "call".into(),
            attempt_id: "attempt".into(),
        },
        owner: Some(LineOwner {
            line: "l".into(),
            generation: 1,
            branch: "b".into(),
            fence: 2,
        }),
        deadline_ms: Some(1),
        digest: "d".into(),
        replay: false,
        age_ms: None,
        operation: Operation {
            verb: "process.execute".into(),
            payload: Value::Null,
        },
    };
    let key = runner::Key {
        call: "call",
        attempt: "attempt",
        verb: "process.execute",
    };
    let claim = plakous::model::Digest::sha256(
        plakous::model::DigestDomain::ToolDefinition,
        1,
        &[b"claim"],
    )
    .unwrap();
    line.tx(|p| runner::claim(p, key, &request, "runner-1", 10, Some(claim)));
    // The session's claim evidence is kept for recovery.
    assert_eq!(
        line.tx(|p| runner::call(p, key)).unwrap().claim,
        Some(claim)
    );
    // One claim per key: a retried call replays it instead.
    assert!(
        line.db
            .transaction(|tx| {
                runner::claim(&line.object.bind(tx)?, key, &request, "runner-1", 11, None)
            })
            .is_err()
    );
    // One tool call runs several operations, each under its own verb.
    let write = runner::Key {
        verb: "process.write",
        ..key
    };
    line.tx(|p| runner::claim(p, write, &request, "runner-1", 12, None));
    assert_eq!(line.tx(|p| runner::call(p, write)).unwrap().claim, None);
    assert_eq!(line.tx(|p| runner::unsettled(p)).len(), 2);
    let first = RunnerFrame::Result {
        request_id: "line:x:1.1".into(),
        payload: Value::Bool(true),
    };
    let later = RunnerFrame::NotSeen {
        request_id: "line:x:2.1".into(),
    };
    line.tx(|p| runner::answer(p, key, &first));
    line.tx(|p| runner::answer(p, key, &later));
    let record = line.tx(|p| runner::call(p, key)).unwrap();
    assert_eq!(record.answer, Some(first));
    assert_eq!(record.runner, "runner-1");
    assert_eq!(line.tx(|p| runner::call(p, write)).unwrap().answer, None);
    // Answered but unacknowledged is still runner work.
    assert_eq!(line.tx(|p| runner::unsettled(p)).len(), 2);
    line.tx(|p| runner::acked(p, key));
    assert_eq!(line.tx(|p| runner::unsettled(p)).len(), 1);
    line.tx(|p| runner::consumed(p, key));
    assert!(line.tx(|p| runner::call(p, key)).unwrap().consumed);
    assert!(!line.tx(|p| runner::call(p, write)).unwrap().consumed);
    line.tx(|p| runner::consume_all(p));
    assert!(line.tx(|p| runner::call(p, write)).unwrap().consumed);

    // Renewal belongs to the generation that armed it; a successor's
    // admission removes it, so an evicted idle object lets the lease lapse.
    line.tx(|p| runner::arm_renewal(p, 50));
    assert!(line.tx(|p| take_due(p, 50)).renew);
    line.tx(|p| runner::arm_renewal(p, 60));
    line.restart(70);
    assert!(!line.tx(|p| take_due(p, 1_000)).renew);
}

#[test]
fn runner_calls_over_one_sql_value_are_journaled_whole_across_restarts() {
    use plakous::runner::protocol::{Operation, Request, RequestClass, RunnerFrame};

    let mut line = Line::new();
    line.create();
    // Several SQL values' worth, with multi-byte text across every boundary.
    let content = "é🦀x".repeat(900_000);
    let request = Request {
        request_id: "line:x:1.1".into(),
        class: RequestClass::EffectCall {
            call_id: "call".into(),
            attempt_id: "attempt".into(),
        },
        owner: None,
        deadline_ms: Some(1),
        digest: "d".into(),
        replay: false,
        age_ms: None,
        operation: Operation {
            verb: "files.write".into(),
            payload: serde_json::json!({ "path": "image.png", "content": content }),
        },
    };
    let key = runner::Key {
        call: "call",
        attempt: "attempt",
        verb: "files.write",
    };
    line.tx(|p| runner::claim(p, key, &request, "runner-1", 10, None));
    // A reset between claim and answer replays the exact request.
    line.restart(11);
    let unsettled = line.tx(|p| runner::unsettled(p));
    assert_eq!(unsettled.len(), 1);
    // The list holds the stand-in; the call reads whole.
    assert_eq!(unsettled[0].request.operation.payload, Value::Null);
    assert_eq!(line.tx(|p| runner::call(p, key)).unwrap().request, request);
    let answer = RunnerFrame::Result {
        request_id: "line:x:1.1".into(),
        payload: serde_json::json!({ "content": content.chars().rev().collect::<String>() }),
    };
    line.tx(|p| runner::answer(p, key, &answer));
    // A later answer leaves the first, however large.
    line.tx(|p| {
        runner::answer(
            p,
            key,
            &RunnerFrame::NotSeen {
                request_id: "line:x:2.1".into(),
            },
        )
    });
    line.restart(12);
    let record = line.tx(|p| runner::call(p, key)).unwrap();
    assert_eq!((record.request, record.answer), (request, Some(answer)));
    // Pruning a settled call removes all of it.
    line.tx(|p| runner::acked(p, key));
    line.tx(|p| runner::consumed(p, key));
    for n in 0..=256 {
        let attempt = format!("later-{n}");
        let later = runner::Key {
            attempt: &attempt,
            ..key
        };
        let small = Request {
            operation: Operation {
                verb: "files.write".into(),
                payload: Value::Null,
            },
            ..unsettled[0].request.clone()
        };
        line.tx(|p| runner::claim(p, later, &small, "runner-1", 20 + n, None));
        line.tx(|p| {
            runner::answer(
                p,
                later,
                &RunnerFrame::Expired {
                    request_id: "r".into(),
                },
            )
        });
        line.tx(|p| runner::acked(p, later));
        line.tx(|p| runner::consumed(p, later));
    }
    assert_eq!(line.tx(|p| runner::call(p, key)), None);
    let parts = line.tx(|p| {
        Ok(p.sql().optional(
            concat!(
                "SELECT ",
                crate::sql_i64!("count(*)"),
                " FROM line_runner_part"
            ),
            &[],
            |row| row.i64(0),
        )?)
    });
    assert_eq!(parts, Some(0));
}

#[test]
fn settled_runner_calls_drop_their_large_payloads_and_recovery_reads_only_untaken_calls() {
    use plakous::runner::protocol::{Operation, Request, RequestClass, RunnerFrame};

    let mut line = Line::new();
    line.create();
    // Fifteen 3 MB image writes, each answered with 3 MB, then one more the
    // reset left untaken: about 90 MB of request JSON if kept.
    let large = "x".repeat(3_000_000);
    let request = |attempt: &str| Request {
        request_id: format!("line:x:{attempt}"),
        class: RequestClass::EffectCall {
            call_id: "call".into(),
            attempt_id: attempt.into(),
        },
        owner: None,
        deadline_ms: Some(1),
        digest: format!("digest-{attempt}"),
        replay: false,
        age_ms: None,
        operation: Operation {
            verb: "files.write".into(),
            payload: serde_json::json!({ "path": "fox.png", "content": large }),
        },
    };
    let answer = |attempt: &str| RunnerFrame::Result {
        request_id: format!("line:x:{attempt}"),
        payload: serde_json::json!({ "output": large }),
    };
    let attempts: Vec<String> = (0..16).map(|n| format!("image-{n}")).collect();
    for (at, attempt) in (10_i64..).zip(&attempts) {
        let key = runner::Key {
            call: "call",
            attempt,
            verb: "files.write",
        };
        line.tx(|p| runner::claim(p, key, &request(attempt), "runner-1", at, None));
        line.tx(|p| runner::answer(p, key, &answer(attempt)));
        line.tx(|p| runner::acked(p, key));
        if attempt != "image-15" {
            line.tx(|p| runner::consumed(p, key));
        }
    }
    line.restart(100);
    // A settled call keeps no part and no column over one inline value.
    let (stray, largest) = line.tx(|p| {
        let stray = p.sql().optional(
            concat!(
                "SELECT ",
                crate::sql_i64!("count(*)"),
                " FROM line_runner_part WHERE attempt<>'image-15'"
            ),
            &[],
            |row| row.i64(0),
        )?;
        let largest = p.sql().optional(
            concat!(
                "SELECT ",
                crate::sql_i64!("max(length(request)+length(answer))"),
                " FROM line_runner_effect WHERE consumed=1 AND acked=1"
            ),
            &[],
            |row| row.i64(0),
        )?;
        Ok((stray, largest))
    });
    assert_eq!(stray, Some(0), "settled calls kept their parts");
    assert!(
        largest.unwrap() < 4_096,
        "a settled column kept {largest:?} bytes"
    );
    // Recovery reads only the untaken call, and only its stand-in.
    let untaken = line.tx(|p| runner::untaken(p));
    assert_eq!(untaken.len(), 1);
    assert_eq!(untaken[0].attempt, "image-15");
    assert_eq!(untaken[0].request.operation.payload, Value::Null);
    assert!(matches!(untaken[0].answer, Some(RunnerFrame::Spent { .. })));
    // Its whole call is still kept for its replay.
    let key = |attempt| runner::Key {
        call: "call",
        attempt,
        verb: "files.write",
    };
    let whole = line.tx(|p| runner::call(p, key("image-15"))).unwrap();
    assert_eq!(
        (whole.request, whole.answer),
        (request("image-15"), Some(answer("image-15")))
    );
    // A settled key keeps its digest, and its replay returns Spent.
    let settled = line.tx(|p| runner::call(p, key("image-3"))).unwrap();
    assert_eq!(settled.request.digest, "digest-image-3");
    assert_eq!(
        settled.answer,
        Some(RunnerFrame::Spent {
            request_id: "line:x:image-3".into()
        })
    );
}

/// Every row of every table, as one connection to the store file reads it.
fn dump(path: &std::path::Path) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
    let connection = Connection::open(path).unwrap();
    let mut names = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
        .unwrap();
    let names: Vec<String> = names
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    names
        .into_iter()
        .map(|name| {
            let mut rows = connection
                .prepare(&format!("SELECT * FROM \"{name}\" ORDER BY 1"))
                .unwrap();
            let width = rows.column_count();
            let rows = rows
                .query_map([], |row| (0..width).map(|index| row.get(index)).collect())
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (name, rows)
        })
        .collect()
}

/// An epoch-41 session store is refused before admission writes: neither a
/// line admitted before nor a bare legacy store changes.
#[test]
fn an_epoch_41_store_is_refused_before_admission_changes_anything() {
    let dir = tempfile::tempdir().unwrap();
    for admitted in [true, false] {
        let path = dir.path().join(format!("line-{admitted}.sqlite"));
        let db = NativeDatabase::hosted(Connection::open(&path).unwrap());
        if admitted {
            let object = db
                .transaction(|tx| admit(tx, line_object(&line_id()), 0))
                .unwrap();
            db.transaction(|tx| {
                let protocol = object.bind(tx)?;
                receive(
                    &protocol,
                    &Envelope {
                        proto: LINE_REVISION,
                        stream: Stream {
                            src: TREE.to_owned(),
                            dst: line_object(&line_id()),
                        },
                        seq: 1,
                        msg_id: "create".to_owned(),
                        expect: Expectations::default(),
                        body: serde_json::to_value(create(OPERATION)).unwrap(),
                    },
                    0,
                    5,
                )
                .map(drop)
            })
            .unwrap();
        }
        db.transaction(|tx| {
            tx.run("CREATE TABLE runtime_writer(id INTEGER PRIMARY KEY)", &[])?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let before = dump(&path);
        let refused = db.transaction(|tx| admit(tx, line_object(&line_id()), 1_000));
        assert!(
            matches!(&refused, Err(Error::Protocol(reason)) if *reason == LEGACY_RUNTIME_REFUSAL),
            "{:?}",
            refused.err()
        );
        assert_eq!(dump(&path), before, "admitted: {admitted}");
    }
}

/// Admission refuses epochs below the oldest supported one before writing
/// and accepts the current epoch.
#[test]
fn an_earlier_epoch_store_is_refused_before_admission_changes_anything() {
    let oldest = i64::from(plakous::sessions::OLDEST_RUNTIME_FORMAT_EPOCH);
    let current = i64::from(plakous::sessions::RUNTIME_FORMAT_EPOCH);
    let dir = tempfile::tempdir().unwrap();
    for admitted in [true, false] {
        let path = dir.path().join(format!("line-{admitted}.sqlite"));
        // The session store writes its own DDL and row, at this build's
        // epoch; its CHECK admits no earlier one, so the test lowers the
        // recorded epoch past it.
        drop(plakous::sessions::SessionBackend::sqlite(&path).unwrap());
        let db = NativeDatabase::hosted(Connection::open(&path).unwrap());
        if admitted {
            db.transaction(|tx| admit(tx, line_object(&line_id()), 0))
                .unwrap();
        }
        db.transaction(|tx| {
            tx.run("PRAGMA ignore_check_constraints=ON", &[])?;
            tx.run("UPDATE store_meta SET format_epoch=?1", &[I64(oldest - 1)])?;
            tx.run("PRAGMA ignore_check_constraints=OFF", &[])?;
            Ok::<_, Error>(())
        })
        .unwrap();
        let before = dump(&path);
        let refused = db.transaction(|tx| admit(tx, line_object(&line_id()), 1_000));
        assert!(
            matches!(&refused, Err(Error::Protocol(reason)) if *reason == LEGACY_RUNTIME_REFUSAL),
            "{:?}",
            refused.err()
        );
        assert_eq!(dump(&path), before, "admitted: {admitted}");

        db.transaction(|tx| {
            tx.run("UPDATE store_meta SET format_epoch=?1", &[I64(current)])?;
            Ok::<_, Error>(())
        })
        .unwrap();
        db.transaction(|tx| admit(tx, line_object(&line_id()), 2_000))
            .unwrap();
    }
}

/// The line store is written at its revision directly: a store at the
/// revision before it is refused without a write, not migrated, and its
/// refusal names both revisions.
#[test]
fn an_earlier_store_revision_is_refused_unchanged() {
    use crate::hosted::cloud::sql::Bind::U64;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("line.sqlite");
    let db = NativeDatabase::hosted(Connection::open(&path).unwrap());
    db.transaction(|tx| admit(tx, line_object(&line_id()), 0))
        .unwrap();
    db.transaction(|tx| {
        tx.run(
            "UPDATE cloud_admission SET schema_revision=?1",
            &[U64(LINE_STORE_REVISION - 1)],
        )?;
        Ok::<_, Error>(())
    })
    .unwrap();
    let before = dump(&path);
    let refused = db
        .transaction(|tx| admit(tx, line_object(&line_id()), 1_000))
        .unwrap_err();
    assert_eq!(
        refusal(&refused).as_deref(),
        Some(
            "this line's storage is at revision 9, older than revision 10, the oldest this \
             build reads; the session must be deleted"
        )
    );
    assert_eq!(dump(&path), before);
}

#[test]
fn a_host_wake_queues_behind_a_settling_turn_unless_the_drain_is_paused() {
    use crate::hosted::product::RootCommandSubmission;

    let mut line = Line::new();
    line.create();
    let effect = |id: &str, kind: SubmissionKind| {
        serde_json::to_value(CommandEffect {
            line_id: line_id(),
            expected_locator: None,
            expected_attempt: None,
            command: AgentCommand::intent(
                id,
                "root",
                None,
                AgentCommandKind::RootBatch,
                id,
                vec![],
            ),
            root: Some(RootCommandSubmission {
                session_id: "sess".into(),
                kind,
                target_turn_id: None,
                queue: None,
            }),
        })
        .unwrap()
    };
    let outcome = |outcome| Settlement::Applied(serde_json::to_value(outcome).unwrap());
    assert_eq!(
        line.send(
            "m1",
            Expectations::default(),
            effect("cmd-1", SubmissionKind::RootStart)
        ),
        outcome(EffectOutcome::Accepted)
    );
    line.tx(|p| record_turn(p, "cmd-1", "turn-1"));
    // The tree saw the root idle while its line still settles the turn.
    assert_eq!(
        line.send(
            "m2",
            Expectations::default(),
            effect("host-wake:a", SubmissionKind::HostWake)
        ),
        outcome(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().turn.unwrap().command, "cmd-1");
    // After an operator interrupt pauses the drain, a wake is refused.
    let interrupted = line.send("m3", Expectations::default(), interrupt("turn-1"));
    assert_eq!(interrupted, outcome(EffectOutcome::Accepted));
    assert_eq!(
        line.send(
            "m4",
            Expectations::default(),
            effect("host-wake:b", SubmissionKind::HostWake)
        ),
        outcome(EffectOutcome::Rejected)
    );
}

#[test]
fn followup_queues_in_fifo_order_and_steer_admits_only_while_active() {
    use crate::hosted::product::RootCommandSubmission;

    let mut line = Line::new();
    line.create();
    let make_effect = |id: &str, text: &str, kind: SubmissionKind, target: Option<&str>| {
        serde_json::to_value(CommandEffect {
            line_id: line_id(),
            expected_locator: None,
            expected_attempt: None,
            command: AgentCommand::intent(
                id,
                "root",
                None,
                AgentCommandKind::RootBatch,
                text,
                vec![],
            ),
            root: Some(RootCommandSubmission {
                session_id: "sess".into(),
                kind,
                target_turn_id: target.map(str::to_owned),
                queue: None,
            }),
        })
        .unwrap()
    };
    // Steer while idle is rejected.
    let idle_steer = line.send(
        "m1",
        Expectations::default(),
        make_effect(
            "steer-idle",
            "nope",
            SubmissionKind::SendNowSteer,
            Some("turn-1"),
        ),
    );
    assert_eq!(
        idle_steer,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Rejected).unwrap())
    );
    // Start first turn.
    let first = line.send(
        "m2",
        Expectations::default(),
        make_effect("cmd-1", "first", SubmissionKind::RootStart, None),
    );
    assert_eq!(
        first,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    line.tx(|p| record_turn(p, "cmd-1", "turn-1"));
    // Follow-up queues cleanly behind active turn.
    let queued = line.send(
        "m3",
        Expectations::default(),
        make_effect("cmd-2", "second", SubmissionKind::RootStart, Some("turn-1")),
    );
    assert_eq!(
        queued,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    // Active turn is still cmd-1 (FIFO head).
    assert_eq!(
        line.tx(|p| state(p)).unwrap().turn.unwrap().command,
        "cmd-1"
    );
    // Steer targeting the wrong turn is rejected; matching turn is accepted.
    let wrong_steer = line.send(
        "m4",
        Expectations::default(),
        make_effect(
            "steer-wrong",
            "wrong",
            SubmissionKind::SendNowSteer,
            Some("turn-99"),
        ),
    );
    assert_eq!(
        wrong_steer,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Rejected).unwrap())
    );
    let ok_steer = line.send(
        "m5",
        Expectations::default(),
        make_effect(
            "steer-ok",
            "pivot now",
            SubmissionKind::SendNowSteer,
            Some("turn-1"),
        ),
    );
    assert_eq!(
        ok_steer,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    let steers = line.tx(|p| pending_steers(p, "turn-1"));
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].command, "steer-ok");
    assert_eq!(steers[0].text, "pivot now");
    line.tx(|p| mark_steer_applied(p, "steer-ok"));
    assert_eq!(line.tx(|p| pending_steers(p, "turn-1")).len(), 0);

    // The notice of a message to a sub-agent joins the turn like a steer, but
    // starts none when the turn ends first: the tree keeps it unread.
    let notice = CommandEffect {
        line_id: line_id(),
        expected_locator: None,
        expected_attempt: None,
        command: AgentCommand::intent(
            "user-mail:m1:turn-1",
            "root",
            None,
            AgentCommandKind::Wake,
            "told",
            vec!["m1".to_owned()],
        ),
        root: None,
    };
    let told = line.send(
        "m7a",
        Expectations::default(),
        serde_json::to_value(notice).unwrap(),
    );
    assert_eq!(
        told,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    let texts = |turn: &str| -> Vec<String> {
        line.tx(|p| pending_steers(p, turn))
            .into_iter()
            .map(|steer| steer.text)
            .collect()
    };
    assert_eq!(texts("turn-1"), ["told"]);

    // Interrupting turn-1 must NOT mark queued follow-up cmd-2 as interrupted.
    let interrupted = line.send("m6", Expectations::default(), interrupt("turn-1"));
    assert_eq!(
        interrupted,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    assert!(line.tx(|p| state(p)).unwrap().turn.unwrap().interrupt);

    // An undispatched steer admitted just before turn-1 settles is promoted into line_turn.
    let late_steer = line.send(
        "m7",
        Expectations::default(),
        make_effect(
            "steer-late",
            "late pivot",
            SubmissionKind::SendNowSteer,
            Some("turn-1"),
        ),
    );
    assert_eq!(
        late_steer,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    publish(&line, 2, terminal_fact("cmd-1"));
    // Once turn-1 has a terminal fact, further steers targeting turn-1 are rejected.
    let post_terminal_steer = line.send(
        "m7b",
        Expectations::default(),
        make_effect(
            "steer-post-terminal",
            "too late",
            SubmissionKind::SendNowSteer,
            Some("turn-1"),
        ),
    );
    assert_eq!(
        post_terminal_steer,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Rejected).unwrap())
    );
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));

    // Next FIFO head is cmd-2, un-interrupted and with turn == None. The
    // interrupt paused the drain, so the head waits for the operator.
    let next = line.tx(|p| state(p)).unwrap().turn.unwrap();
    assert_eq!(next.command, "cmd-2");
    assert!(!next.interrupt);
    assert!(next.turn.is_none());
    assert!(next.held && line.state().paused);

    // A stale steer targeting finished turn-1 while cmd-2 has turn == None is rejected.
    let stale_steer = line.send(
        "m8",
        Expectations::default(),
        make_effect(
            "steer-stale",
            "stale",
            SubmissionKind::SendNowSteer,
            Some("turn-1"),
        ),
    );
    assert_eq!(
        stale_steer,
        Settlement::Applied(serde_json::to_value(EffectOutcome::Rejected).unwrap())
    );
    assert_eq!(line.tx(|p| pending_steers(p, "turn-1")).len(), 0);

    // Settle cmd-2 and confirm promoted steer-late becomes the next FIFO head.
    line.tx(|p| record_turn(p, "cmd-2", "turn-2"));
    publish(&line, 3, terminal_fact("cmd-2"));
    assert!(line.tx(|p| settle_turn(p, "cmd-2", Some("turn-2"))));
    let promoted = line.tx(|p| state(p)).unwrap().turn.unwrap();
    assert_eq!(promoted.command, "steer-late");
    assert_eq!(promoted.text, "late pivot");
    line.tx(|p| record_turn(p, "steer-late", "turn-3"));
    publish(&line, 4, terminal_fact("steer-late"));
    assert!(line.tx(|p| settle_turn(p, "steer-late", Some("turn-3"))));
    assert!(line.tx(|p| state(p)).unwrap().turn.is_none());
}

/// Mail from the user joins only the turn it was staged for: the tree stages
/// it again for the next one, which would read it twice. Agents' mail joins
/// whichever turn runs, and a turn told to stop takes none of the user's.
#[test]
fn late_mail_from_the_user_does_not_join_another_turn() {
    let mut line = open_with_turn("cmd-1");
    let attempt = || expect("c1-a1", None);
    let wake = |line: &mut Line, id: &str| {
        let command =
            AgentCommand::intent(id, "c1", None, AgentCommandKind::Wake, "told", Vec::new());
        let effect = CommandEffect {
            line_id: line_id(),
            expected_locator: None,
            expected_attempt: None,
            command,
            root: None,
        };
        let body = serde_json::to_value(effect).unwrap();
        line.send(id, attempt(), body)
    };
    let waiting = |line: &Line| -> Vec<String> {
        let steers = line.tx(|p| pending_steers(p, "turn-2"));
        steers.into_iter().map(|steer| steer.command).collect()
    };
    line.tx(|p| record_turn(p, "cmd-1", "turn-2"));
    let late = wake(&mut line, "user-mail:m1:turn-1");
    assert_eq!(late, applied(EffectOutcome::Rejected));
    for id in ["user-mail:m1:turn-2", "mail:m2"] {
        assert_eq!(wake(&mut line, id), applied(EffectOutcome::Accepted));
    }
    assert_eq!(waiting(&line), ["user-mail:m1:turn-2", "mail:m2"]);

    line.send("stop", attempt(), interrupt("turn-2"));
    let stopping = wake(&mut line, "user-mail:m3:turn-2");
    assert_eq!(stopping, applied(EffectOutcome::Rejected));
}

pub(super) fn root_effect(id: &str, text: &str, target: Option<&str>) -> Value {
    serde_json::to_value(CommandEffect {
        line_id: line_id(),
        expected_locator: None,
        expected_attempt: None,
        command: AgentCommand::intent(id, "root", None, AgentCommandKind::RootBatch, text, vec![]),
        root: Some(crate::hosted::product::RootCommandSubmission {
            session_id: "sess".into(),
            kind: SubmissionKind::RootStart,
            target_turn_id: target.map(str::to_owned),
            queue: None,
        }),
    })
    .unwrap()
}

/// A follow-up sent while the root waits for its account's reset runs after
/// the resubmitted turn; without that wait it would run at once.
#[test]
fn a_held_follow_up_runs_after_the_resubmitted_turn() {
    use crate::hosted::product::QueueStep;

    let step = |mut effect: Value, step: Option<QueueStep>| {
        effect["root"]["queue"] = serde_json::to_value(step).unwrap();
        effect
    };
    let accepted = Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap());
    for held in [true, false] {
        let mut line = Line::new();
        line.create();
        let first = root_effect("first", "one", None);
        assert_eq!(line.send("m1", Expectations::default(), first), accepted);
        line.tx(|p| record_turn(p, "first", "turn-1"));
        publish(&line, 2, terminal_fact("first"));
        line.tx(|p| settle_turn(p, "first", Some("turn-1")));
        assert!(line.state().paused);

        let hold = held.then_some(QueueStep::Hold);
        let later = step(root_effect("later", "two", Some("queue")), hold);
        assert_eq!(line.send("m2", Expectations::default(), later), accepted);
        assert_eq!(line.state().turn.unwrap().held, held);
        assert_eq!(line.tx(|p| queue(p)).paused, held);
        if !held {
            continue;
        }
        assert_eq!(queued(&line), [item("later", 1, "two")]);

        let again = step(root_effect("again", "one", None), Some(QueueStep::Resume));
        assert_eq!(line.send("m3", Expectations::default(), again), accepted);
        let turn = line.state().turn.unwrap();
        assert_eq!((turn.command.as_str(), turn.held), ("again", false));
        assert_eq!(queued(&line), [item("later", 1, "two")]);
        line.tx(|p| record_turn(p, "again", "turn-2"));
        publish(&line, 3, completed_fact("again"));
        line.tx(|p| settle_turn(p, "again", Some("turn-2")));
        let turn = line.state().turn.unwrap();
        assert_eq!((turn.command.as_str(), turn.held), ("later", false));
    }
}

/// The host can start a turn just before the resubmission arrives.
#[test]
fn a_resubmitted_turn_waits_for_the_running_one() {
    let mut line = Line::new();
    line.create();
    let first = root_effect("wake", "one", None);
    line.send("m1", Expectations::default(), first);
    line.tx(|p| record_turn(p, "wake", "turn-1"));
    let mut again = root_effect("again", "two", None);
    again["root"]["queue"] = serde_json::json!("resume");
    assert_eq!(
        line.send("m2", Expectations::default(), again),
        Settlement::Applied(serde_json::to_value(EffectOutcome::Accepted).unwrap())
    );
    assert_eq!(line.state().turn.unwrap().command, "wake");
    publish(&line, 2, completed_fact("wake"));
    line.tx(|p| settle_turn(p, "wake", Some("turn-1")));
    let turn = line.state().turn.unwrap();
    assert_eq!((turn.command.as_str(), turn.held), ("again", false));
}

fn queued(line: &Line) -> Vec<(String, u64, String)> {
    line.tx(|p| queue(p))
        .items
        .into_iter()
        .map(|item| (item.id, item.revision, item.text))
        .collect()
}

fn item(id: &str, revision: u64, text: &str) -> (String, u64, String) {
    (id.to_owned(), revision, text.to_owned())
}

#[test]
fn queued_followups_change_only_at_the_revision_the_operator_saw() {
    let mut line = Line::new();
    line.create();
    for (n, (id, text)) in [
        ("cmd-1", "one"),
        ("cmd-2", "two"),
        ("cmd-3", "three"),
        ("cmd-4", "four"),
    ]
    .into_iter()
    .enumerate()
    {
        let target = (n > 0).then_some("turn-1");
        assert_eq!(
            line.send(
                &format!("m{n}"),
                Expectations::default(),
                root_effect(id, text, target)
            ),
            applied(EffectOutcome::Accepted)
        );
    }
    line.tx(|p| record_turn(p, "cmd-1", "turn-1"));
    // The active turn is never listed; follow-ups start at revision 1.
    assert_eq!(
        queued(&line),
        [
            item("cmd-2", 1, "two"),
            item("cmd-3", 1, "three"),
            item("cmd-4", 1, "four")
        ]
    );
    let edit = |id: &str, revision, text: &str| QueueEdit::Edit {
        id: id.into(),
        revision,
        text: text.into(),
    };
    assert!(line.tx(|p| edit_queue(p, &edit("cmd-2", 1, "TWO"), 10)));
    // The same revision is now stale, and the active turn cannot be edited.
    assert!(!line.tx(|p| edit_queue(p, &edit("cmd-2", 1, "again"), 10)));
    assert!(!line.tx(|p| edit_queue(p, &edit("cmd-1", 1, "active"), 10)));
    assert!(!line.tx(|p| edit_queue(p, &edit("cmd-3", 1, "  "), 10)));
    let send_now = QueueEdit::SendNow {
        id: "cmd-4".into(),
        revision: 1,
    };
    assert!(line.tx(|p| edit_queue(p, &send_now, 10)));
    assert!(!line.tx(|p| edit_queue(p, &send_now, 10)));
    // A move past the end clamps to the last position.
    let to_end = QueueEdit::Move {
        id: "cmd-2".into(),
        revision: 2,
        new_index: 9,
    };
    assert!(line.tx(|p| edit_queue(p, &to_end, 10)));
    assert_eq!(
        queued(&line),
        [
            item("cmd-4", 2, "four"),
            item("cmd-3", 1, "three"),
            item("cmd-2", 3, "TWO")
        ]
    );
    let delete = QueueEdit::Delete {
        id: "cmd-3".into(),
        revision: 1,
    };
    assert!(line.tx(|p| edit_queue(p, &delete, 10)));
    assert_eq!(
        queued(&line),
        [item("cmd-4", 2, "four"), item("cmd-2", 3, "TWO")]
    );
    // The tree is told to withdraw the deleted command, once.
    let withdrawn: Vec<Value> = line
        .tx(|p| p.pending(TREE, 32))
        .into_iter()
        .map(|frame| frame.body)
        .filter(|body| body["kind"] == "queue_withdrawn")
        .collect();
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(withdrawn[0]["command"], "cmd-3");
    // A resent deleted command is answered from its record, not queued again.
    assert_eq!(
        line.send(
            "again",
            Expectations::default(),
            root_effect("cmd-3", "three", Some("turn-1"))
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(queued(&line).len(), 2);
    // A failed turn pauses the drain: the new head is held and still
    // listed, so the operator sees what waits, until they resume it.
    assert_eq!(line.state().turn.unwrap().command, "cmd-1");
    publish(&line, 2, terminal_fact("cmd-1"));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));
    let head = line.state().turn.unwrap();
    assert!(head.held && line.state().paused);
    // A new prompt goes ahead of both held items without changing their
    // relative order or revisions, even after reopening the line.
    assert_eq!(
        line.send(
            "fresh",
            Expectations::default(),
            root_effect("cmd-5", "five", None)
        ),
        applied(EffectOutcome::Accepted)
    );
    line.restart(11);
    let fresh = line.state().turn.unwrap();
    assert_eq!(fresh.command, "cmd-5");
    assert!(!fresh.held);
    line.tx(|p| record_turn(p, "cmd-5", "turn-5"));
    publish(&line, 3, terminal_fact("cmd-5"));
    assert!(line.tx(|p| settle_turn(p, "cmd-5", Some("turn-5"))));
    assert_eq!(
        queued(&line),
        [item("cmd-4", 2, "four"), item("cmd-2", 3, "TWO")]
    );
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Resume, 10)));
    let head = line.state().turn.unwrap();
    assert_eq!(
        (head.command.as_str(), head.text.as_str(), head.held),
        ("cmd-4", "four", false)
    );
    assert_eq!(queued(&line), [item("cmd-2", 3, "TWO")]);
    // Revisions survive a restart.
    line.restart(20);
    assert_eq!(queued(&line), [item("cmd-2", 3, "TWO")]);
}

#[test]
fn a_delete_drops_only_the_followups_a_paused_drain_holds() {
    let mut line = Line::new();
    line.create();
    for (n, (id, text)) in [("cmd-1", "one"), ("cmd-2", "two"), ("cmd-3", "three")]
        .into_iter()
        .enumerate()
    {
        let target = (n > 0).then_some("turn-1");
        line.send(
            &format!("m{n}"),
            Expectations::default(),
            root_effect(id, text, target),
        );
    }
    line.tx(|p| record_turn(p, "cmd-1", "turn-1"));
    // Behind a running turn the follow-ups drain on their own: kept.
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::DiscardHeld, 10)));
    assert_eq!(queued(&line).len(), 2);
    // A failed turn pauses the drain; the held follow-ups are dropped, and
    // the tree withdraws each.
    publish(&line, 2, terminal_fact("cmd-1"));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));
    assert!(line.state().paused);
    assert_eq!(
        line.tx(|p| take_due(p, 10)).release_images,
        Vec::<String>::new()
    );
    line.send(
        "close",
        Expectations::default(),
        serde_json::to_value(LineControl::Close).unwrap(),
    );
    line.restart(12);
    assert_eq!(
        line.tx(|p| take_due(p, 12)).release_images,
        ["cmd-2", "cmd-3"]
    );
    assert_eq!(queued(&line), Vec::<(String, u64, String)>::new());
    assert!(line.state().turn.is_none());
    let withdrawn: Vec<Value> = line
        .tx(|p| p.pending(TREE, 32))
        .into_iter()
        .filter(|frame| frame.body["kind"] == "queue_withdrawn")
        .map(|frame| frame.body["command"].clone())
        .collect();
    assert_eq!(withdrawn, ["cmd-2", "cmd-3"]);
}

#[test]
fn closable_for_delete_includes_deferred_unstarted_turns_and_close_settles_them() {
    let mut line = Line::new();
    line.create();
    line.send(
        "m0",
        Expectations::default(),
        root_effect("cmd-1", "one", None),
    );
    line.send(
        "m1",
        Expectations::default(),
        root_effect("cmd-2", "two", Some("queue")),
    );
    // A brand-new unstarted turn that is not deferred is not closable.
    assert_eq!(
        line.tx(|p| closable_for_delete(p, true, 10)),
        Vec::<String>::new()
    );
    // Deferring on a gateway outage makes the unstarted turns closable only
    // once the actor is idle.
    line.tx(|p| defer_configure(p, "gateway unreachable", None, 10));
    assert_eq!(
        line.tx(|p| closable_for_delete(p, false, 10)),
        Vec::<String>::new()
    );
    assert_eq!(
        line.tx(|p| closable_for_delete(p, true, 10)),
        ["cmd-1", "cmd-2"]
    );
    // Closing an uncreated line settles its unstarted turns, releases images,
    // clears configure retry, and cancels the drive timer.
    line.send(
        "close",
        Expectations::default(),
        serde_json::to_value(LineControl::Close).unwrap(),
    );
    assert_eq!(line.state().phase, Phase::Closed);
    assert!(line.state().turn.is_none());
    assert!(!line.state().unsettled());
    assert!(line.tx(|p| configure_not_before(p)).is_none());
    line.restart(12);
    let due = line.tx(|p| take_due(p, 12));
    assert!(!due.drive);
    assert_eq!(due.release_images, ["cmd-1", "cmd-2"]);
}

#[test]
fn closable_for_delete_includes_paused_followups_and_runner_busy_deferrals_only_when_unstarted() {
    let mut line = Line::new();
    line.create();
    line.send(
        "m0",
        Expectations::default(),
        root_effect("cmd-1", "one", None),
    );
    line.send(
        "m1",
        Expectations::default(),
        root_effect("cmd-2", "two", Some("turn-1")),
    );
    // A runner-busy deferral sets only a future drive timer (no configure retry row).
    line.tx(|p| defer_busy(p, "runner busy", 10));
    assert_eq!(
        line.tx(|p| closable_for_delete(p, true, 10)),
        ["cmd-1", "cmd-2"]
    );
    // Once cmd-1 starts, neither cmd-1 nor its non-paused follow-up is closable.
    line.tx(|p| record_turn(p, "cmd-1", "turn-1"));
    assert_eq!(
        line.tx(|p| closable_for_delete(p, true, 10)),
        Vec::<String>::new()
    );
    // Settling a failed turn pauses the drain; cmd-2 is then closable even while busy.
    publish(&line, 2, terminal_fact("cmd-1"));
    assert!(line.tx(|p| settle_turn(p, "cmd-1", Some("turn-1"))));
    assert_eq!(line.tx(|p| closable_for_delete(p, false, 10)), ["cmd-2"]);
}

#[test]
fn a_manual_compaction_is_recorded_once_and_holds_turns_until_it_settles() {
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    // A line with no committed turn has nothing to compact.
    assert_eq!(
        line.tx(|p| request_compaction(p, "compact:a", 10)),
        CompactAdmission::Nothing
    );
    let moved = line_id_head();
    line.tx(|p| {
        p.sql().run(
            "UPDATE line_state SET head=?1 WHERE singleton=1",
            &[Text(&moved)],
        )?;
        Ok(())
    });
    assert!(
        line.db
            .transaction(|tx| request_compaction(&line.object.bind(tx)?, "x:placeholders", 10))
            .is_err()
    );
    assert_eq!(
        line.tx(|p| request_compaction(p, "compact:a", 10)),
        CompactAdmission::Accepted
    );
    assert_eq!(line.state().compaction.as_deref(), Some("compact:a"));
    assert!(line.state().unsettled());
    // A resent request is the same operation; another waits for it.
    assert_eq!(
        line.tx(|p| request_compaction(p, "compact:a", 10)),
        CompactAdmission::Accepted
    );
    assert_eq!(
        line.tx(|p| request_compaction(p, "compact:b", 10)),
        CompactAdmission::InFlight
    );
    // The first recorded source is kept across a resumed dispatch.
    let first: SessionLocator = moved.parse().unwrap();
    assert_eq!(line.tx(|p| compaction_source(p, "compact:a", first)), first);
    assert_eq!(
        line.tx(|p| compaction_source(p, "compact:a", line_id_genesis())),
        first
    );
    line.restart(20);
    assert_eq!(line.state().compaction.as_deref(), Some("compact:a"));
    line.tx(|p| settle_compaction(p, "compact:a", "compacted"));
    assert_eq!(line.state().compaction, None);
    // A settled operation still answers its resend, and never runs again.
    assert_eq!(
        line.tx(|p| request_compaction(p, "compact:a", 30)),
        CompactAdmission::Accepted
    );
    assert_eq!(line.state().compaction, None);
    // A running turn refuses a new compaction.
    line.send(
        "m1",
        Expectations::default(),
        root_effect("cmd-1", "hi", None),
    );
    assert_eq!(
        line.tx(|p| request_compaction(p, "compact:c", 30)),
        CompactAdmission::Busy
    );
}

#[test]
fn recovery_releases_only_the_commands_it_discards_across_restart() {
    for started in [false, true] {
        let mut line = Line::new();
        line.create();
        line.send(
            "a",
            Expectations::default(),
            root_effect("start", "one", None),
        );
        if started {
            line.tx(|p| record_turn(p, "start", "turn-1"));
        }
        line.send(
            "b",
            Expectations::default(),
            root_effect("follow", "two", Some("turn-1")),
        );
        line.tx(|p| queue_line_steer(p, "steer", "three", 5));
        line.tx(|p| back_off(p, "retry", 6));
        assert!(line.tx(|p| edit_queue(p, &QueueEdit::Recover, 7)));
        assert_eq!(
            line.tx(|p| take_due(p, 8)).release_images,
            Vec::<String>::new()
        );
        assert!(line.tx(|p| refuse_line(p, "configure refused", 10)));
        assert!(line.tx(|p| edit_queue(p, &QueueEdit::Recover, 20)));
        line.restart(21);
        let mut releases = line.tx(|p| take_due(p, 21)).release_images;
        releases.sort();
        if started {
            assert_eq!(releases, ["follow", "steer"]);
            assert_eq!(line.state().turn.unwrap().command, "start");
        } else {
            assert_eq!(releases, ["follow", "start", "steer"]);
            assert!(line.state().turn.is_none());
        }
    }
}

/// A user can recover as soon as the turn's end shows, which is before the line
/// settles it. A turn that still runs has nothing to recover.
#[test]
fn an_ended_turn_can_be_recovered_before_it_is_settled() {
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    line.send(
        "m1",
        Expectations::default(),
        root_effect("first", "one", None),
    );
    line.tx(|p| record_turn(p, "first", "turn-1"));
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 10)));
    publish(&line, 2, terminal_fact("first"));
    assert!(line.state().turn.is_some());
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Recover, 20)));
}

#[test]
fn recover_reopens_a_refused_line_in_place() {
    let mut line = Line::new();
    line.create();
    // A healthy open line has nothing to recover.
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 10)));
    assert!(line.tx(|p| refuse_line(p, "configure refused", 10)));
    assert_eq!(
        line.send(
            "refused",
            Expectations::default(),
            root_effect("cmd-1", "one", None)
        ),
        applied(EffectOutcome::Rejected)
    );
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Recover, 20)));
    assert_eq!(line.state().phase, Phase::Open);
    // The tree learns the line can run again once its session is open.
    let recovered = |line: &mut Line| {
        line.tx(|p| p.pending(TREE, 32))
            .into_iter()
            .filter(|frame| frame.body["kind"] == "line_recovered")
            .count()
    };
    assert_eq!(recovered(&mut line), 0);
    for now in [20, 21] {
        line.tx(|p| finish_recovery(p, now));
        assert_eq!(recovered(&mut line), 1);
    }
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 21)));
    // It takes commands again, and may refuse again under a new identity.
    assert_eq!(
        line.send(
            "again",
            Expectations::default(),
            root_effect("cmd-2", "two", None)
        ),
        applied(EffectOutcome::Accepted)
    );
    assert!(line.tx(|p| refuse_line(p, "configure refused", 30)));
    let refusals = line
        .tx(|p| p.pending(TREE, 32))
        .into_iter()
        .filter(|frame| frame.body["kind"] == "line_refused")
        .count();
    assert_eq!(refusals, 2);
}

#[test]
fn followups_queue_to_the_native_pending_prompt_bound() {
    let mut line = Line::new();
    line.create();
    assert_eq!(
        line.send(
            "m0",
            Expectations::default(),
            root_effect("cmd-0", "zero", None)
        ),
        applied(EffectOutcome::Accepted)
    );
    line.tx(|p| record_turn(p, "cmd-0", "turn-1"));
    let bound = MAX_PENDING_PROMPTS;
    for n in 1..bound {
        assert_eq!(
            line.send(
                &format!("m{n}"),
                Expectations::default(),
                root_effect(&format!("cmd-{n}"), "next", Some("turn-1"))
            ),
            applied(EffectOutcome::Accepted),
            "follow-up {n}"
        );
    }
    assert_eq!(
        line.send(
            "over",
            Expectations::default(),
            root_effect("cmd-over", "next", Some("turn-1"))
        ),
        applied(EffectOutcome::Rejected)
    );
    assert_eq!(queued(&line).len(), bound - 1);
    // An edit may store a prompt up to the native prompt size, not past it.
    let edit = |text: String| QueueEdit::Edit {
        id: "cmd-1".into(),
        revision: 1,
        text,
    };
    let largest = MAX_PROMPT_BYTES;
    assert!(!line.tx(|p| edit_queue(p, &edit("x".repeat(largest + 1)), 10)));
    assert!(line.tx(|p| edit_queue(p, &edit("x".repeat(largest)), 10)));
}

#[test]
fn edits_reserve_the_bytes_of_promotable_steers() {
    let mut line = Line::new();
    line.create();
    line.send(
        "start",
        Expectations::default(),
        root_effect("first", "a", None),
    );
    line.tx(|p| record_turn(p, "first", "turn-1"));
    line.send(
        "next",
        Expectations::default(),
        root_effect("next", "b", Some("turn-1")),
    );
    line.tx(|p| {
        for n in 0..15 {
            queue_line_steer(p, &format!("steer-{n}"), &"x".repeat(MAX_PROMPT_BYTES), 1)?;
        }
        Ok(())
    });
    let edit = |bytes| QueueEdit::Edit {
        id: "next".into(),
        revision: 1,
        text: "x".repeat(bytes),
    };
    assert!(!line.tx(|p| edit_queue(p, &edit(MAX_PROMPT_BYTES), 10)));
    assert!(line.tx(|p| edit_queue(p, &edit(MAX_PROMPT_BYTES - 1), 10)));
}
