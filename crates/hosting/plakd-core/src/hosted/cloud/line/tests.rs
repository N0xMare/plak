#![expect(
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    reason = "a function path cannot name the transaction's higher-ranked lifetime"
)]

use std::path::PathBuf;

use plakous_host_protocol::topology::AttemptId;
use rusqlite::Connection;
use serde_json::Value;

use super::*;
use crate::hosted::cloud::sql::{Database as _, NativeDatabase, NativeTransaction};
use crate::hosted::cloud::tree::{HistorySeed, LineControl, WaitResult};
use crate::hosted::cloud::{Receipt, Settlement, Stream};
use crate::hosted::product::CommandEffect;
use crate::orchestration::protocol::{NodeStatus, Tier};
use crate::orchestration::tree::{AgentCommand, AgentCommandKind, NodePlacement, NodeRecord};

const TREE: &str = "tree:t1";
const OPERATION: &str = "tree:t1:root:create";

fn line_id() -> NodeLineId {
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
        let db = NativeDatabase::new(Connection::open_in_memory().unwrap());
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
        placement: NodePlacement::default(),
        parent_composition: None,
    }
}

fn create(operation: &str) -> LineControl {
    LineControl::Create {
        line: line_id(),
        operation_id: operation.to_owned(),
        node: Box::new(node()),
        home_id: "home".into(),
        settings_revision: 1,
        seed: None,
    }
}

fn applied(outcome: EffectOutcome) -> Settlement {
    Settlement::Applied(serde_json::to_value(outcome).unwrap())
}

fn expect(attempt: &str, head: Option<String>) -> Expectations {
    Expectations {
        line_head: head,
        attempt: Some(AttemptId::from_persisted(attempt.to_owned())),
        tree_revision: None,
    }
}

fn submit(command: &str, text: &str) -> Value {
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
    assert_eq!(
        line.send("i1", Expectations::default(), interrupt("turn-2")),
        applied(EffectOutcome::Rejected)
    );
    assert_eq!(
        line.send("i2", Expectations::default(), interrupt("turn-1")),
        applied(EffectOutcome::Accepted)
    );
    assert!(line.state().turn.unwrap().interrupt);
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
