#![allow(clippy::unwrap_used, reason = "unit tests")]

use std::path::Path;

use plakous::agent::{CommandId, TurnUsage};
use plakous::model::{FinishReason, TurnId, TurnOrigin};
use plakous::sessions::{
    AgentSessions, SessionLocator, SessionOperationId,
    feed::{FeedCommandKind, FeedFact, FeedHeader, FeedRecord, FeedTurnOutcome},
};
use serde_json::json;

use crate::hosted::cloud::sql::{Bind, NativeDatabase, Sql};
use crate::hosted::cloud::tree::{
    CommandEffect, CreateTree, CreatedLine, HistorySeed, LineFacts, TopologyCall, TopologyTool,
    TreeProfile,
};
use crate::hosted::sessions::RunnerDisplay;
use crate::hosted::sessions::projector::{
    ReadRequest, ReadValue, Submission, SubmissionKind, TerminalRead,
};
use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};
use crate::orchestration::protocol::{
    AttemptScopedRequest, SendAgentMessageRequest, SpawnAgentRequest, SpawnWorkspace, Tier,
    WaitAgentRequest,
};
use crate::orchestration::tree::hosted::{line_create_id, line_for_node};

use super::*;

const ID: &str = "00000000-0000-4000-8000-000000000001";

fn sql(path: &Path) -> NativeDatabase {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    NativeDatabase::new(connection)
}

fn reopen(dir: &Path, now: i64) -> TreeCoordinator<NativeDatabase> {
    TreeCoordinator::open(ID.to_owned(), sql(&dir.join("tree.sqlite")), now).unwrap()
}

fn head(key: &str) -> SessionLocator {
    AgentSessions::genesis_locator_for(&SessionOperationId::new(key).unwrap()).unwrap()
}

fn send(
    tree: &TreeCoordinator<NativeDatabase>,
    src: &str,
    seq: i64,
    request: TreeRequest,
    now: i64,
) -> Receipt {
    let stream = Stream {
        src: src.to_owned(),
        dst: format!("tree:{ID}"),
    };
    let envelope = Envelope {
        proto: 1,
        stream: stream.clone(),
        seq,
        msg_id: format!("{src}:{seq}"),
        expect: Expectations::default(),
        body: encode(request).unwrap(),
    };
    match tree
        .deliver(&stream, &[envelope], 0, now)
        .unwrap_or_else(|error| panic!("delivery from {src} sequence {seq}: {error}"))
        .remove(0)
    {
        Delivery::Receipt(receipt) => receipt,
        reply => panic!("unexpected delivery {reply:?}"),
    }
}

fn create(tree: &TreeCoordinator<NativeDatabase>, seed: Option<HistorySeed>) {
    let request = CreateTree {
        home_id: "fixture-home".to_owned(),
        tree_id: ID.to_owned(),
        session_id: ID.to_owned(),
        settings_revision: 1,
        profile: TreeProfile {
            name: None,
            epoch: OrchestrationSnapshot::freeze(RosterInput::test_working_set("fixture-tuple")),
            composition: crate::hosted::binding::CompositionSelection::default(),
        },
        runner: RunnerDisplay {
            name: "fixture".to_owned(),
            runner_id: "fixture-runner".to_owned(),
            workspace_root: "/checkout".into(),
            workspace_cwd: "/checkout".into(),
        },
        seed,
    };
    assert_eq!(
        send(
            tree,
            "home",
            1,
            TreeRequest::CreateTree(Box::new(request)),
            10
        )
        .settlement,
        Settlement::Applied(json!({"kind": "created"}))
    );
}

/// An independently admitted Line store returns committed protocol receipts
/// even when its current head (or instance generation) has subsequently moved.
fn fake_line(dir: &Path, delivery: &TreeDelivery, accept: bool, wrong_seed: bool) -> Receipt {
    let frame = &delivery.envelope;
    let db = sql(&dir.join(format!("{}.sqlite", frame.stream.dst)));
    db.transaction(|tx| {
        let line = Object::admit(
            tx,
            frame.stream.dst.clone(),
            RevisionCodec::initial(1),
            0,
            |tx, step| {
                if matches!(step, crate::hosted::cloud::sql::SchemaStep::Create(_)) {
                    tx.run("CREATE TABLE effects (id TEXT PRIMARY KEY)", &[])?;
                }
                Ok(())
            },
        )?;
        let protocol = line.bind(tx)?;
        match protocol.receive(
            frame,
            delivery.ack,
            |_, _| Ok(accept),
            |_, frame, _| {
                tx.run(
                    "INSERT INTO effects VALUES(?1)",
                    &[Bind::Text(&frame.msg_id)],
                )?;
                if let Ok(LineControl::Create {
                    line,
                    operation_id,
                    seed,
                    ..
                }) = serde_json::from_value(frame.body.clone())
                {
                    return Ok(serde_json::to_value(CreatedLine {
                        head: head(&operation_id).to_string(),
                        seed: if wrong_seed { None } else { seed },
                        line,
                    })?);
                }
                Ok(json!("accepted"))
            },
        )? {
            Delivery::Receipt(receipt) => Ok::<_, Error>(receipt),
            reply => panic!("unexpected fake line reply {reply:?}"),
        }
    })
    .unwrap()
}

fn drain(tree: &TreeCoordinator<NativeDatabase>, dir: &Path, now: i64) {
    for delivery in tree.alarm(now).unwrap() {
        let receipt = fake_line(dir, &delivery, true, false);
        assert_eq!(
            tree.acknowledge(&receipt, now).unwrap(),
            Acknowledgement::Settled
        );
    }
}

fn tool(
    tree: &TreeCoordinator<NativeDatabase>,
    seq: i64,
    id: &str,
    tool: TopologyTool,
) -> Settlement {
    let line = line_for_node(ID, ID).unwrap();
    send(
        tree,
        &line_object(&line),
        seq,
        TreeRequest::Topology(TopologyCall {
            call: id.to_owned(),
            attempt: None,
            tool,
        }),
        100,
    )
    .settlement
}

fn scope() -> AttemptScopedRequest {
    AttemptScopedRequest {
        agent_id: "c1".to_owned(),
        expected_attempt_id: None,
    }
}

#[test]
fn topology_and_projection_reopen_without_duplicate_terminals() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let tree = reopen(dir, 20);
    let spawn = TopologyTool::SpawnAgent(SpawnAgentRequest {
        template: crate::orchestration::protocol::TemplateName::parse("review").unwrap(),
        description: "review".to_owned(),
        prompt: "review this".to_owned(),
        output_schema_json: r#"{"type":"object","properties":{}}"#.to_owned(),
        tier: Tier::ReadOnly,
        workspace: SpawnWorkspace::Inherit,
        runner: None,
        inputs: None,
        request_key: None,
    });
    let receipt = tool(&tree, 1, "spawn", spawn.clone());
    assert!(
        matches!(&receipt, Settlement::Applied(body) if body["agent_id"] == "c1"),
        "{receipt:?}"
    );
    let tree = reopen(dir, 30);
    assert_eq!(tool(&tree, 2, "spawn", spawn), receipt);
    let mail = TopologyTool::SendAgentMessage(SendAgentMessageRequest {
        agent_id: "c1".to_owned(),
        message: "review the test".to_owned(),
        purpose: None,
        priority: None,
        in_reply_to: None,
        output_schema_json: None,
        refresh: None,
        acknowledge_recovery: None,
    });
    assert!(
        matches!(tool(&tree, 3, "send", mail), Settlement::Applied(body) if body["message_id"] == "m1")
    );
    let tree = reopen(dir, 110);
    let wait = TopologyTool::WaitAgent(WaitAgentRequest {
        agent_ids: Some(vec!["c1".to_owned()]),
        timeout_ms: Some(1_000),
    });
    assert_eq!(
        tool(&tree, 4, "wait", wait.clone()),
        Settlement::Applied(json!({"kind":"pending"}))
    );
    drain(&tree, dir, 110);
    let start = tree.alarm(110).unwrap().remove(0);
    let command: CommandEffect = decode(&start.envelope.body).unwrap();
    assert_eq!(command.command.message_ids, ["m1"]);
    assert_eq!(start.envelope.expect.attempt, command.command.attempt_id);
    let accepted = fake_line(dir, &start, true, false);
    let tree = reopen(dir, 120);
    tree.acknowledge(&accepted, 120).unwrap();
    let line = command.line_id;
    let locator = head(&line_create_id(ID, "c1"));
    let turn: TurnId = "00000000-0000-4000-8000-000000000123".parse().unwrap();
    let frame = |seq, facts| {
        FeedRecord::from_store(serde_json::from_value::<FeedHeader>(json!({
        "seq": seq, "session_id": locator.session_id(), "branch_id": locator.branch_id(), "committed_at_ms": 100 + seq,
        "change": { "advanced": { "parent": locator.checkpoint_id(), "checkpoint": locator.checkpoint_id(),
            "revision": seq, "head": "working" }},
    })).unwrap(), facts)
    };
    let command = CommandId::new(command.command.command_id).unwrap();
    let admission = frame(
        1,
        vec![FeedFact::CommandAccepted {
            command_id: command.clone(),
            kind: FeedCommandKind::Root {
                origin: TurnOrigin::UserPrompt,
            },
            turn_id: Some(turn),
            sequence: 1,
            operation_id: None,
        }],
    );
    send(
        &tree,
        &line_object(&line),
        1,
        TreeRequest::Facts(LineFacts {
            records: vec![admission],
            reads: vec![],
        }),
        130,
    );
    let tree = reopen(dir, 140);
    tool(&tree, 5, "interrupt", TopologyTool::InterruptAgent(scope()));
    let interrupt = tree.alarm(140).unwrap().remove(0);
    assert_eq!(
        decode::<LineControl>(&interrupt.envelope.body).unwrap(),
        LineControl::Interrupt {
            turn: turn.to_string()
        }
    );
    drain(&tree, dir, 140);
    let terminal = TreeRequest::Facts(LineFacts {
        records: vec![frame(
            2,
            vec![FeedFact::TurnTerminal {
                turn_id: turn,
                command_id: command,
                outcome: FeedTurnOutcome::Completed {
                    finish: FinishReason::Stop,
                },
                closed_exchange: true,
                steering_settled_unapplied: false,
                usage: TurnUsage::default(),
            }],
        )],
        reads: vec![(
            ReadRequest::Terminal {
                branch: locator.branch_id(),
                checkpoint: locator.checkpoint_id(),
                turn_id: turn,
            },
            ReadValue::Terminal(TerminalRead::Other),
        )],
    });
    let tree = reopen(dir, 150);
    send(&tree, &line_object(&line), 2, terminal.clone(), 150);
    let tree = reopen(dir, 160);
    let before = tree.attach("c1", None).unwrap().unwrap();
    send(&tree, &line_object(&line), 3, terminal, 160);
    assert!(tree.attach("c1", Some(before.sequence)).unwrap().is_none());
    assert!(
        matches!(tool(&tree, 6, "wait", wait), Settlement::Applied(body) if body["agents"][0]["agent_id"] == "c1")
    );
    tool(&tree, 7, "close", TopologyTool::CloseAgent(scope()));
    let tree = reopen(dir, 170);
    drain(&tree, dir, 170);
    let tree = reopen(dir, 180);
    assert_eq!(
        tree.attach("c1", None).unwrap().unwrap().roster[1].status,
        crate::orchestration::protocol::NodeStatus::Closed
    );
}

#[test]
fn stale_generation_recovers_exact_receipt_and_fence_never_resends() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    let submission = |id: &str| TreeRequest::Submit {
        submission: Submission {
            command_id: id.to_owned(),
            kind: SubmissionKind::RootStart,
            queue_item_id: id.to_owned(),
            queue_item_revision: 1,
            target_turn_id: None,
            canonical_command: "hello".to_owned(),
            submitted_at_ms: 11,
        },
    };
    send(&tree, "home", 2, submission("accept"), 11);
    let delivery = tree.alarm(11).unwrap().remove(0);
    let receipt = fake_line(dir.path(), &delivery, true, false);
    let successor = reopen(dir.path(), 20);
    assert!(tree.acknowledge(&receipt, 20).is_err());
    let replay = successor.alarm(20).unwrap().remove(0);
    assert_eq!(replay, delivery);
    assert_eq!(fake_line(dir.path(), &replay, false, false), receipt);
    successor.acknowledge(&receipt, 20).unwrap();
    send(&successor, "home", 3, submission("fence"), 21);
    let delivery = successor.alarm(21).unwrap().remove(0);
    let receipt = fake_line(dir.path(), &delivery, false, false);
    assert_eq!(receipt.settlement, Settlement::Fenced);
    successor.acknowledge(&receipt, 21).unwrap();
    let tree = reopen(dir.path(), 30);
    send(&tree, "home", 4, submission("fence"), 31);
    assert!(tree.alarm(31).unwrap().is_empty());
    let rows = tree.store.load(ID).unwrap().unwrap();
    assert!(rows.rows().command("fence").unwrap().withdrawn);
}

#[test]
fn seed_mismatch_cannot_publish_a_line_head() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    let seed = HistorySeed {
        source_line: NodeLineId::parse("00000000-0000-4000-8000-000000000100").unwrap(),
        source_head: head("source").to_string(),
        history_digest: "1".repeat(64),
    };
    create(&tree, Some(seed.clone()));
    let tree = reopen(dir.path(), 20);
    let delivery = tree.alarm(20).unwrap().remove(0);
    assert!(
        matches!(decode::<LineControl>(&delivery.envelope.body).unwrap(), LineControl::Create { seed: Some(value), .. } if value == seed)
    );
    let receipt = fake_line(dir.path(), &delivery, true, true);
    tree.acknowledge(&receipt, 20).unwrap();
    let tree = reopen(dir.path(), 30);
    assert!(!tree.has_line(&delivery.envelope.stream.dst).unwrap());
    assert!(tree.alarm(30).unwrap().is_empty());
}
