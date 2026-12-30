use std::path::Path;

use plakd_wire_types::notice_remedy::AccountTarget;
use plakous::agent::{CommandId, TurnUsage};
use plakous::model::{EntryId, FinishReason, HistorySegmentKind, TurnId, TurnOrigin};
use plakous::sessions::{
    AgentSessions, SessionLocator, SessionOperationId,
    feed::{FeedCommandKind, FeedFact, FeedHeader, FeedRecord, FeedTurnOutcome},
};
use serde_json::{Value, json};

use crate::hosted::cloud::sql::{Bind, NativeDatabase, Sql};
use crate::hosted::cloud::tree::{
    CreateTree, CreatedLine, HistorySeed, LineFacts, MAX_LINE_FACT_RECORDS, RootAccountRequest,
    TopologyCall, TopologyTool, TreeProfile,
};
use crate::hosted::product::{CommandEffect, QueueStep};
use crate::hosted::sessions::RunnerDisplay;
use crate::hosted::sessions::projector::{
    ReadRequest, ReadValue, Submission, SubmissionKind, reads::TerminalRead,
};
use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};
use crate::orchestration::protocol::{
    ListAgentsRequest, MessageAgentRequest, SpawnAgentRequest, SpawnWorkspace, StopAgentRequest,
    StopMode, Tier, WaitAgentsRequest,
};
use crate::orchestration::tree::hosted::{line_create_id, line_for_node};

use super::*;

mod directory;
mod origins;
mod user_mail;
mod vcs;

const ID: &str = "00000000-0000-4000-8000-000000000001";

fn sql(path: &Path) -> NativeDatabase {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    NativeDatabase::hosted(connection)
}

/// The coordinator over `dir`'s store, with Home's pairing of the session's
/// runner read, as the host reads it before it delivers.
fn reopen(dir: &Path, now: i64) -> TreeCoordinator<NativeDatabase> {
    let mut tree =
        TreeCoordinator::open(ID.to_owned(), sql(&dir.join("tree.sqlite")), now).unwrap();
    tree.sends_recover = true;
    tree.pair_machines(Some(paired(&[("fixture", "fixture-runner")])));
    tree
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
    create_with(tree, seed, RosterInput::test_working_set("fixture-tuple"));
}

fn create_with(
    tree: &TreeCoordinator<NativeDatabase>,
    seed: Option<HistorySeed>,
    roster: RosterInput,
) {
    let request = CreateTree {
        home_id: "fixture-home".to_owned(),
        tree_id: ID.to_owned(),
        session_id: ID.to_owned(),
        settings_revision: 1,
        profile: TreeProfile {
            name: None,
            epoch: OrchestrationSnapshot::freeze(roster),
            composition: plakd_wire_types::CompositionSelection::default(),
        },
        runner: RunnerDisplay {
            name: "fixture".to_owned(),
            runner_id: "fixture-runner".to_owned(),
            workspace_root: "/checkout".into(),
            workspace_cwd: "/checkout".into(),
        },
        seed,
        imported_rows: Vec::new(),
        clone: None,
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
            nested: false,
        }),
        100,
    )
    .settlement
}

fn stop(mode: StopMode) -> TopologyTool {
    TopologyTool::StopAgent(StopAgentRequest {
        agent_id: "c1".to_owned(),
        mode,
        discard_workspace: None,
    })
}

fn list() -> TopologyTool {
    TopologyTool::ListAgents(ListAgentsRequest::default())
}

fn spawn() -> TopologyTool {
    TopologyTool::SpawnAgent(SpawnAgentRequest {
        template: crate::orchestration::protocol::TemplateName::parse("review").unwrap(),
        description: "review".to_owned(),
        prompt: "review this".to_owned(),
        output_schema: Some(r#"{"type":"object","properties":{}}"#.to_owned()),
        tier: Some(Tier::ReadOnly),
        workspace: SpawnWorkspace::Inherit,
        machine: None,
        workspace_path: None,
        request_key: None,
    })
}

#[test]
fn topology_and_projection_reopen_without_duplicate_terminals() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    drop(tree);
    let tree = reopen(dir, 20);
    let receipt = tool(&tree, 1, "spawn", spawn());
    assert!(
        matches!(&receipt, Settlement::Applied(body) if body["result"]["agent_id"] == "c1"),
        "{receipt:?}"
    );
    let tree = reopen(dir, 30);
    assert_eq!(tool(&tree, 2, "spawn", spawn()), receipt);
    tree.store.assert_hosted_baseline().unwrap();
    let mail = TopologyTool::MessageAgent(MessageAgentRequest {
        agent_id: "c1".to_owned(),
        message: "review the test".to_owned(),
        purpose: None,
        in_reply_to: None,
        refresh: None,
    });
    // A parent's mail reaches a child that has not started; it waits in
    // the child's inbox, deferred, rather than steering a turn.
    assert!(matches!(
        tool(&tree, 3, "send", mail.clone()),
        Settlement::Applied(body) if body["result"]["disposition"] == "queued"
            && body["result"]["message_id"] == "m1"
    ));
    let tree = reopen(dir, 110);
    let wait = TopologyTool::WaitAgents(WaitAgentsRequest {
        agent_ids: Some(vec!["c1".to_owned()]),
        timeout_ms: Some(1_000),
    });
    drain(&tree, dir, 110);
    let start = tree.alarm(110).unwrap().remove(0);
    let command: CommandEffect = decode(&start.envelope.body).unwrap();
    // The parent's mail sent before the start rides on the first turn.
    assert_eq!(command.command.message_ids, ["m1"]);
    // The child's first Start is its assignment: its shared checkout and
    // its result schema, with no token to echo.
    assert!(
        command.command.text.contains("Prompt: review this")
            && command
                .command
                .text
                .contains("Workspace: /checkout (your parent's checkout, shared)")
            && command.command.text.contains("Result schema:")
            && !command.command.text.contains("Turn token"),
        "{}",
        command.command.text
    );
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
    let busy = |tree: &TreeCoordinator<NativeDatabase>| {
        tree.directory().unwrap().unwrap().projection.body.unwrap()["busy"].clone()
    };
    assert_eq!(busy(&tree), json!(false));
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
            cell_answers: Vec::new(),
            nested_calls: Vec::new(),
            presentation: None,
            timing: None,
            notices: Vec::new(),
            resends: false,
        }),
        130,
    );
    let tree = reopen(dir, 140);
    // Only the child runs a turn, and the session reads busy.
    assert_eq!(busy(&tree), json!(true));
    let TopologyTool::MessageAgent(mut mail) = mail else {
        unreachable!()
    };
    mail.agent_id = ID.to_owned();
    let to_root = |tree: &TreeCoordinator<NativeDatabase>, seq, call: &str, mail| {
        send(
            tree,
            &line_object(&line),
            seq,
            TreeRequest::Topology(TopologyCall {
                call: call.into(),
                attempt: Some(crate::orchestration::protocol::AttemptId::new("c1", 1)),
                tool: TopologyTool::MessageAgent(mail),
                nested: false,
            }),
            140,
        )
        .settlement
    };
    assert!(matches!(
        to_root(&tree, 2, "send-root", mail.clone()),
        Settlement::Applied(body) if body["result"]["message_id"] == "m2"
    ));
    // Deferred chatter does not end a wait, as native `poll_wait`.
    let tree = reopen(dir, 141);
    assert_eq!(
        tool(&tree, 4, "wait-mail", wait.clone()),
        Settlement::Applied(json!({"kind":"pending"}))
    );
    // A question does, and the chatter rides along with it.
    let mut question = mail.clone();
    question.purpose = Some(crate::orchestration::protocol::MessagePurpose::Question);
    assert!(matches!(
        to_root(&tree, 3, "ask-root", question),
        Settlement::Applied(body) if body["result"]["message_id"] == "m3"
    ));
    let woke = tree
        .alarm(141)
        .unwrap()
        .into_iter()
        .find_map(
            |delivery| match decode::<LineControl>(&delivery.envelope.body) {
                Ok(LineControl::WaitResult { result, .. }) => Some(result),
                _ => None,
            },
        )
        .expect("the question settles the parked wait");
    assert_eq!(
        woke.mail
            .iter()
            .map(|mail| mail.message_id.as_str())
            .collect::<Vec<_>>(),
        ["m2", "m3"]
    );
    drain(&tree, dir, 141);
    let tree = reopen(dir, 142);
    assert_eq!(
        tool(&tree, 5, "wait", wait.clone()),
        Settlement::Applied(json!({"kind":"pending"}))
    );
    tree.store.assert_hosted_baseline().unwrap();
    tree.store
        .update_with(|_, tree| {
            assert_eq!(tree.hosted_mail_ids(ID), [] as [String; 0]);
            for id in ["m2", "m3"] {
                assert_eq!(
                    tree.mail(id).unwrap().durable,
                    crate::orchestration::tree::MailDurableState::Acknowledged
                );
            }
            Ok(())
        })
        .unwrap();
    let tree = reopen(dir, 143);
    tool(&tree, 6, "interrupt", stop(StopMode::Interrupt));
    let interrupt = tree.alarm(140).unwrap().remove(0);
    assert_eq!(
        decode::<LineControl>(&interrupt.envelope.body).unwrap(),
        LineControl::Interrupt {
            turn: turn.to_string()
        }
    );
    assert!(interrupt.envelope.expect.line_head.is_none());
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
        cell_answers: Vec::new(),
        nested_calls: Vec::new(),
        presentation: None,
        timing: None,
        notices: Vec::new(),
        resends: false,
    });
    let tree = reopen(dir, 150);
    send(&tree, &line_object(&line), 4, terminal.clone(), 150);
    let tree = reopen(dir, 160);
    assert_eq!(busy(&tree), json!(false));
    let before = tree.attach("c1", None).unwrap().unwrap();
    send(&tree, &line_object(&line), 5, terminal, 160);
    assert!(tree.attach("c1", Some(before.sequence)).unwrap().is_none());
    assert!(
        matches!(tool(&tree, 7, "wait-terminal", wait.clone()), Settlement::Applied(body) if body["result"]["agents"][0]["agent_id"] == "c1")
    );
    drain(&tree, dir, 160);
    assert!(matches!(
        tool(&tree, 8, "wait-again", wait.clone()),
        Settlement::Applied(body) if body["kind"] == "completed" && body["result"]["agents"][0]["attempt"].is_object()
            && body["result"]["mail"] == json!([])
    ));
    // Deferred mail the child left that the root has not read yet.
    let late = |id: &str| {
        tree.store
            .update_with(|_, tree| {
                tree.hosted_restore_wait_mail(crate::orchestration::tree::MailRecord {
                    message_id: id.to_owned(),
                    from: "c1".to_owned(),
                    to: ID.to_owned(),
                    body: "one more finding".to_owned(),
                    purpose: crate::orchestration::protocol::MessagePurpose::Coordinate,
                    priority: crate::orchestration::protocol::MessagePriority::Deferred,
                    in_reply_to: None,
                    disposition: crate::orchestration::tree::MailDisposition::Queued,
                    durable: crate::orchestration::tree::MailDurableState::Accepted,
                });
                Ok(())
            })
            .unwrap();
    };
    // Deferred mail queued after the result was delivered rides a named
    // reread at once instead of parking it.
    late("m90");
    let reread = tool(&tree, 9, "wait-reread", wait);
    assert!(
        matches!(&reread, Settlement::Applied(body) if body["kind"] == "completed"
            && body["result"]["agents"][0]["attempt"].is_object()
            && body["result"]["mail"][0]["message_id"] == "m90"),
        "{reread:?}"
    );
    // A bare wait with nothing pending but deferred mail returns the mail
    // at once; with nothing at all it refuses.
    let bare = || {
        TopologyTool::WaitAgents(WaitAgentsRequest {
            agent_ids: None,
            timeout_ms: Some(1_000),
        })
    };
    late("m91");
    let mail_only = tool(&tree, 10, "bare-wait-mail", bare());
    assert!(
        matches!(&mail_only, Settlement::Applied(body) if body["kind"] == "completed"
            && body["result"]["mail"][0]["message_id"] == "m91"),
        "{mail_only:?}"
    );
    assert!(matches!(
        tool(&tree, 11, "bare-wait", bare()),
        Settlement::Applied(body) if body["code"] == "no_pending_children"
    ));
    tool(&tree, 12, "close", stop(StopMode::Close));
    let tree = reopen(dir, 170);
    let close = tree
        .alarm(170)
        .unwrap()
        .into_iter()
        .find(|delivery| delivery.envelope.body["op"] == "close")
        .unwrap();
    assert!(close.envelope.expect.line_head.is_none());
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
    assert_eq!(tree.alarm(31).unwrap(), []);
    let rows = tree.store.load(ID).unwrap().unwrap();
    assert!(rows.rows().command("fence").unwrap().withdrawn);
}

fn root_submission(id: &str, content: &str) -> TreeRequest {
    TreeRequest::Submit {
        submission: Submission {
            command_id: id.to_owned(),
            kind: SubmissionKind::RootStart,
            queue_item_id: id.to_owned(),
            queue_item_revision: 1,
            target_turn_id: None,
            canonical_command: content.to_owned(),
            submitted_at_ms: 11,
        },
    }
}

#[test]
fn conflicting_resubmit_does_not_disable_root_line() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    send(&tree, "home", 2, root_submission("original", "first"), 11);
    drain(&tree, dir, 11);
    drop(tree);
    let tree = reopen(dir, 20);
    assert!(matches!(
        send(&tree, "home", 3, root_submission("original", "different"), 21).settlement,
        Settlement::Applied(body) if body["code"] == "request_key_conflict"
    ));
    assert_eq!(
        send(&tree, "home", 4, root_submission("next", "next turn"), 22).settlement,
        Settlement::Applied(json!("next"))
    );
    let pending = tree.alarm(22).unwrap().remove(0);
    let effect: CommandEffect = decode(&pending.envelope.body).unwrap();
    assert_eq!(effect.command.command_id, "next");
    tree.acknowledge(&fake_line(dir, &pending, true, false), 22)
        .unwrap();
    tree.store.assert_hosted_baseline().unwrap();
}

#[test]
fn topology_receipt_capacity_is_released_by_the_callers_feed() {
    use super::topology::MAX_TOPOLOGY_RECEIPTS;
    use super::waits::TOPOLOGY;
    use crate::hosted::sessions::projector::reads::{CallRead, CallTarget};
    use plakous::model::CallId;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = line_for_node(ID, ID).unwrap();
    let src = line_object(&line);
    let locator = head(&line_create_id(ID, ID));
    let as_record =
        |seq, change, facts| {
            FeedRecord::from_store(
        serde_json::from_value::<FeedHeader>(json!({
            "seq": seq, "session_id": locator.session_id(), "branch_id": locator.branch_id(),
            "committed_at_ms": 100 + seq, "change": change,
        })).unwrap(), facts,
    )
        };
    let checkpoint = locator.checkpoint_id();
    let advance = |seq| json!({"advanced": {"parent": checkpoint, "checkpoint": checkpoint, "revision": seq, "head": "working"}});
    let turn: TurnId = "00000000-0000-4000-8000-000000000145".parse().unwrap();
    let next_turn: TurnId = "00000000-0000-4000-8000-000000000146".parse().unwrap();
    let command = CommandId::new("first").unwrap();
    let admitted = |command_id, turn, sequence| FeedFact::CommandAccepted {
        command_id,
        kind: FeedCommandKind::Root {
            origin: TurnOrigin::UserPrompt,
        },
        turn_id: Some(turn),
        sequence,
        operation_id: None,
    };
    let facts = |tree, seq, records, reads| {
        send(
            tree,
            &src,
            seq,
            TreeRequest::Facts(LineFacts {
                records,
                reads,
                cell_answers: Vec::new(),
                nested_calls: Vec::new(),
                presentation: None,
                timing: None,
                notices: Vec::new(),
                resends: false,
            }),
            100 + seq,
        )
        .settlement
    };
    send(&tree, "home", 2, root_submission("first", "first"), 11);
    drain(&tree, dir, 11);
    assert_eq!(
        facts(
            &tree,
            1,
            vec![
                as_record(
                    1,
                    json!({"created": {"genesis": checkpoint, "revision": 1, "line": line, "generation": 1}}),
                    vec![]
                ),
                as_record(2, advance(2), vec![admitted(command.clone(), turn, 1)]),
            ],
            vec![]
        ),
        Settlement::Applied(json!(2))
    );
    let committed: CallId = "00000000-0000-4000-8000-000000000189".parse().unwrap();
    let entry: EntryId = "00000000-0000-4000-8000-000000000190".parse().unwrap();
    let make_call = |call| TopologyCall {
        call,
        attempt: None,
        tool: list(),
        nested: false,
    };
    tree.store
        .update_with(|tx, rows| {
            for index in 0..MAX_TOPOLOGY_RECEIPTS {
                let call = if index == 0 {
                    crate::hosted::cloud::line::topology::call_identity(
                        &turn.to_string(),
                        &committed.to_string(),
                    )
                } else {
                    format!("first-{index}")
                };
                assert_eq!(
                    tree.topology(tx, rows, &line, &make_call(call), 110)?["kind"],
                    "completed"
                );
            }
            assert_eq!(
                tree.topology(tx, rows, &line, &make_call("over-cap".into()), 110)?["code"],
                "capacity"
            );
            Ok(())
        })
        .unwrap();
    let tree = reopen(dir, 120);
    assert_eq!(
        facts(
            &tree,
            2,
            vec![as_record(
                3,
                advance(3),
                vec![FeedFact::HistoryAppended {
                    turn_id: Some(turn),
                    segment: HistorySegmentKind::ToolExchange,
                    first_ordinal: 0,
                    count: 1,
                    first_entry: entry,
                    last_entry: entry,
                    tool_results: vec![committed],
                }]
            )],
            vec![
                (
                    ReadRequest::Items {
                        branch: locator.branch_id(),
                        checkpoint,
                        first_ordinal: 0,
                        count: 1,
                        first_entry: Some(entry),
                        last_entry: Some(entry),
                    },
                    ReadValue::Items(None)
                ),
                (
                    ReadRequest::Call {
                        branch: locator.branch_id(),
                        checkpoint,
                        target: CallTarget::Call(committed)
                    },
                    ReadValue::Call(CallRead::NotRetained)
                )
            ]
        ),
        Settlement::Applied(json!(3))
    );
    assert!(
        matches!(tool(&tree, 3, "freed-by-history", list()), Settlement::Applied(body) if body["kind"] == "completed")
    );
    assert_eq!(
        facts(
            &tree,
            4,
            vec![as_record(
                4,
                advance(4),
                vec![FeedFact::TurnTerminal {
                    turn_id: turn,
                    command_id: command,
                    outcome: FeedTurnOutcome::Completed {
                        finish: FinishReason::Stop
                    },
                    closed_exchange: true,
                    steering_settled_unapplied: false,
                    usage: TurnUsage::default(),
                }]
            )],
            vec![(
                ReadRequest::Terminal {
                    branch: locator.branch_id(),
                    checkpoint,
                    turn_id: turn
                },
                ReadValue::Terminal(TerminalRead::Other)
            )]
        ),
        Settlement::Applied(json!(4))
    );
    let tree = reopen(dir, 130);
    send(&tree, "home", 3, root_submission("second", "second"), 131);
    drain(&tree, dir, 131);
    assert_eq!(
        facts(
            &tree,
            5,
            vec![as_record(
                5,
                advance(5),
                vec![admitted(CommandId::new("second").unwrap(), next_turn, 2)]
            )],
            vec![]
        ),
        Settlement::Applied(json!(5))
    );
    assert!(
        matches!(tool(&tree, 6, "new-turn", list()), Settlement::Applied(body) if body["kind"] == "completed")
    );
    assert_eq!(
        tree.store
            .load(ID)
            .unwrap()
            .unwrap()
            .rows()
            .operations()
            .values()
            .filter(|row| row.tool_name == TOPOLOGY)
            .count(),
        1
    );
    tree.store.assert_hosted_baseline().unwrap();
}

fn seed_fixture() -> HistorySeed {
    HistorySeed {
        source_line: NodeLineId::parse("00000000-0000-4000-8000-000000000100").unwrap(),
        source_head: head("source").to_string(),
        history_digest: "1".repeat(64),
        moved: None,
    }
}

#[test]
fn seed_mismatch_cannot_publish_a_line_head() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    let seed = seed_fixture();
    create(&tree, Some(seed.clone()));
    let submission = TreeRequest::Submit {
        submission: Submission {
            command_id: "pending".to_owned(),
            kind: SubmissionKind::RootStart,
            queue_item_id: "item".to_owned(),
            queue_item_revision: 1,
            target_turn_id: None,
            canonical_command: "hello".to_owned(),
            submitted_at_ms: 11,
        },
    };
    send(&tree, "home", 2, submission.clone(), 11);
    let tree = reopen(dir.path(), 20);
    let delivery = tree.alarm(20).unwrap().remove(0);
    assert!(
        matches!(decode::<LineControl>(&delivery.envelope.body).unwrap(), LineControl::Create { seed: Some(value), .. } if value == seed)
    );
    let receipt = fake_line(dir.path(), &delivery, true, true);
    tree.acknowledge(&receipt, 20).unwrap();
    let tree = reopen(dir.path(), 30);
    assert!(!tree.has_line(&delivery.envelope.stream.dst).unwrap());
    assert_eq!(tree.alarm(30).unwrap(), []);
    assert!(
        tree.store
            .load(ID)
            .unwrap()
            .unwrap()
            .rows()
            .command("pending")
            .unwrap()
            .withdrawn
    );
    let disposition = tree.store.read_with(|tx| {
        Ok(tx.optional("SELECT terminal_disposition FROM identity_bindings WHERE identity='plak:effect-receipt:pending'", &[], |row| Ok(row.text(0)?.to_owned()))?)
    }).unwrap();
    assert_eq!(disposition.as_deref(), Some("rejected"));
    assert!(matches!(
        send(&tree, "home", 3, submission, 31).settlement,
        Settlement::Applied(body) if body["code"] == "recipient_recovery_required"
    ));
}

#[test]
fn seed_refusal_replays_after_the_create_reservation_and_tree_reset() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let seed = seed_fixture();
    let foreign = line_object(&seed.source_line);
    create(&tree, Some(seed));
    send(&tree, "home", 2, root_submission("pending", "hello"), 11);
    drain(&tree, dir, 11);
    let line = line_for_node(ID, ID).unwrap();
    let src = line_object(&line);
    let refusal = TreeRequest::SeedRefused {
        line,
        reason: "source head is not exportable".to_owned(),
    };
    drop(tree);
    let tree = reopen(dir, 20);
    assert!(!tree.has_line(&src).unwrap());
    assert_eq!(tree.alarm(20).unwrap(), []);
    assert!(matches!(
        send(&tree, &foreign, 1, refusal.clone(), 21).settlement,
        Settlement::Applied(body) if body["code"] == "grant_denied"
    ));
    let before = tree.attach(ID, None).unwrap().unwrap();
    let receipt = send(&tree, &src, 1, refusal.clone(), 22);
    assert_eq!(
        receipt.settlement,
        Settlement::Applied(json!(ControlReply::Accepted))
    );
    let tree = reopen(dir, 30);
    assert_eq!(send(&tree, &src, 1, refusal, 30), receipt);
    let after = tree.attach(ID, Some(before.sequence)).unwrap().unwrap();
    assert_eq!(
        after.roster[0].status,
        crate::orchestration::protocol::NodeStatus::RecoveryRequired
    );
    let rows = tree.store.load(ID).unwrap().unwrap();
    assert!(rows.rows().command("pending").unwrap().withdrawn);
    let disposition = tree.store.read_with(|tx| {
        Ok(tx.optional("SELECT terminal_disposition FROM identity_bindings WHERE identity='plak:effect-receipt:pending'", &[], |row| Ok(row.text(0)?.to_owned()))?)
    }).unwrap();
    assert_eq!(disposition.as_deref(), Some("rejected"));
    assert_eq!(tree.alarm(30).unwrap(), []);
    assert!(matches!(
        send(&tree, "home", 3, root_submission("later", "hello"), 31).settlement,
        Settlement::Applied(body) if body["code"] == "recipient_recovery_required"
    ));
}

#[test]
fn a_seeded_root_stages_commands_only_once_its_genesis_is_committed() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, Some(seed_fixture()));
    send(&tree, "home", 2, root_submission("pending", "hello"), 11);
    let reservation = tree.alarm(11).unwrap().remove(0);
    let receipt = fake_line(dir, &reservation, true, false);
    let line = line_for_node(ID, ID).unwrap();
    let src = line_object(&line);
    let locator = head(&line_create_id(ID, ID));
    let created = FeedRecord::from_store(
        serde_json::from_value::<FeedHeader>(json!({
            "seq": 1, "session_id": locator.session_id(), "branch_id": locator.branch_id(), "committed_at_ms": 12,
            "change": {"created": {"genesis": locator.checkpoint_id(), "revision": 1, "line": line, "generation": 1}},
        })).unwrap(),
        vec![],
    );
    drop(tree);
    let tree = reopen(dir, 20);
    let fact = TreeRequest::Facts(LineFacts {
        records: vec![created],
        reads: vec![],
        cell_answers: Vec::new(),
        nested_calls: Vec::new(),
        presentation: None,
        timing: None,
        notices: Vec::new(),
        resends: false,
    });
    assert_eq!(
        send(&tree, &src, 1, fact.clone(), 21).settlement,
        Settlement::Applied(json!(1))
    );
    assert!(tree.has_line(&src).unwrap());
    let tree = reopen(dir, 30);
    assert_eq!(
        send(&tree, &src, 1, fact, 30).settlement,
        Settlement::Applied(json!(1))
    );
    tree.acknowledge(&receipt, 30).unwrap();
    let next = tree.alarm(30).unwrap().remove(0);
    let effect: CommandEffect = decode(&next.envelope.body).unwrap();
    assert_eq!(effect.command.command_id, "pending");
    // A root prompt waits on the line's own admission, not a head.
    assert_eq!(effect.expected_locator, None);
    tree.acknowledge(&fake_line(dir, &next, true, false), 30)
        .unwrap();
    assert_eq!(tree.alarm(30).unwrap(), []);
}

#[test]
fn interrupt_and_close_before_genesis_never_start_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    tool(&tree, 1, "spawn", spawn());
    drop(tree);
    let tree = reopen(dir, 20);
    tool(&tree, 2, "interrupt", stop(StopMode::Interrupt));
    assert_eq!(
        tree.attach("c1", None).unwrap().unwrap().roster[1].status,
        crate::orchestration::protocol::NodeStatus::Interrupted
    );
    tool(&tree, 3, "close", stop(StopMode::Close));
    assert_eq!(
        tree.attach("c1", None).unwrap().unwrap().roster[1].status,
        crate::orchestration::protocol::NodeStatus::Closed
    );
    let tree = reopen(dir, 30);
    drain(&tree, dir, 30);
    let tree = reopen(dir, 40);
    let pending = tree.alarm(40).unwrap();
    assert!(matches!(pending.as_slice(), [close] if close.envelope.body["op"] == "close"));
    let fenced = fake_line(dir, &pending[0], false, false);
    tree.acknowledge(&fenced, 40).unwrap();
    let tree = reopen(dir, 50);
    assert_eq!(
        tree.attach("c1", None).unwrap().unwrap().roster[1].status,
        crate::orchestration::protocol::NodeStatus::Closed
    );
    assert_eq!(tree.alarm(50).unwrap(), []);
}

#[test]
fn bad_facts_are_applied_refusals_and_the_next_sequence_runs() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    let line = line_for_node(ID, ID).unwrap();
    let locator = head(&line_create_id(ID, ID));
    let entry: EntryId = "00000000-0000-4000-8000-000000000123".parse().unwrap();
    let record = |seq, change, facts| {
        FeedRecord::from_store(
        serde_json::from_value::<FeedHeader>(json!({
            "seq": seq, "session_id": locator.session_id(), "branch_id": locator.branch_id(), "committed_at_ms": 1,
            "change": change,
        })).unwrap(), facts,
    )
    };
    let created = record(
        1,
        json!({"created": {"genesis": locator.checkpoint_id(), "revision": 1, "line": line, "generation": 1}}),
        vec![],
    );
    let history = record(
        2,
        json!({"advanced": {"parent": locator.checkpoint_id(), "checkpoint": locator.checkpoint_id(), "revision": 2, "head": "quiescent"}}),
        vec![FeedFact::HistoryAppended {
            turn_id: None,
            segment: HistorySegmentKind::Conversation,
            first_ordinal: 0,
            count: 1,
            first_entry: entry,
            last_entry: entry,
            tool_results: vec![],
        }],
    );
    let send_facts = |tree, seq, records| {
        send(
            tree,
            &line_object(&line),
            seq,
            TreeRequest::Facts(LineFacts {
                records,
                reads: vec![],
                cell_answers: Vec::new(),
                nested_calls: Vec::new(),
                presentation: None,
                timing: None,
                notices: Vec::new(),
                resends: false,
            }),
            20 + seq,
        )
        .settlement
    };
    assert_eq!(
        send_facts(&tree, 1, vec![created]),
        Settlement::Applied(json!(1))
    );
    assert!(matches!(
        send_facts(&tree, 2, vec![history.clone(); MAX_LINE_FACT_RECORDS + 1]),
        Settlement::Applied(body) if body["code"] == "bound_exceeded"
    ));
    let tree = reopen(dir.path(), 30);
    assert!(matches!(
        send_facts(&tree, 3, vec![history]),
        Settlement::Applied(body) if body["code"] == "operation_recovery_required"
            && body["message"].as_str().is_some_and(|message| message.starts_with("projector read not loaded"))
    ));
    assert_eq!(send_facts(&tree, 4, vec![]), Settlement::Applied(json!(1)));
    assert_eq!(
        tree.attach(ID, None).unwrap().unwrap().roster[0].status,
        crate::orchestration::protocol::NodeStatus::RecoveryRequired
    );
}

fn create_contracts(
    delivery: &TreeDelivery,
) -> Vec<crate::orchestration::tree::tool_surface::ToolContract> {
    let Ok(LineControl::Create { tools, .. }) =
        serde_json::from_value(delivery.envelope.body.clone())
    else {
        panic!("not a create: {}", delivery.envelope.body);
    };
    tools
}

fn create_tools(delivery: &TreeDelivery) -> Vec<String> {
    create_contracts(delivery)
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

#[test]
fn spawn_agent_offers_only_the_fields_a_hosted_spawn_admits() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    let root = tree.alarm(10).unwrap().remove(0);
    let spawn = create_contracts(&root)
        .into_iter()
        .find(|tool| tool.name == "spawn_agent")
        .expect("the root is granted spawn_agent");
    let fields: Vec<&str> = spawn.schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        [
            "description",
            "machine",
            "output_schema",
            "prompt",
            "request_key",
            "template",
            "tier",
            "workspace",
            "workspace_path",
        ]
    );
    // Only the brief is required: tier, workspace and the result schema
    // all have defaults.
    assert_eq!(spawn.schema["required"], json!(["template", "prompt"]));
    assert_eq!(spawn.schema["additionalProperties"], json!(false));
    assert_eq!(
        spawn.schema["properties"]["tier"]["enum"],
        json!(["read_only", "mutate"])
    );
    assert_eq!(
        spawn.schema["properties"]["workspace"]["enum"],
        json!(["inherit", "fork"])
    );
    assert!(spawn.description.contains("workspace=fork"));
    assert!(spawn.description.contains("final message is its result"));
    for retired in ["output_schema_json", "turn_token", "execute", "wait_agent "] {
        assert!(
            !spawn.description.contains(retired),
            "{retired}: {}",
            spawn.description
        );
    }
}

/// Paired runners by name, with each one's stable runner id.
fn paired(runners: &[(&str, &str)]) -> BTreeMap<String, String> {
    runners
        .iter()
        .map(|(name, id)| ((*name).to_owned(), (*id).to_owned()))
        .collect()
}

/// The machine a spawned child's line is created on, from its Create.
fn created_on(tree: &TreeCoordinator<NativeDatabase>, now: i64, agent: &str) -> Option<String> {
    let line = line_for_node(ID, agent).unwrap();
    tree.alarm(now)
        .unwrap()
        .into_iter()
        .filter(|delivery| delivery.envelope.stream.dst == line_object(&line))
        .find_map(
            |delivery| match decode::<LineControl>(&delivery.envelope.body) {
                Ok(LineControl::Create { runner, .. }) => Some(runner),
                _ => None,
            },
        )
        .flatten()
}

#[test]
fn a_child_shares_or_forks_on_the_callers_runner_or_works_in_a_directory_on_a_paired_machine() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    let explore = crate::orchestration::protocol::TemplateName::parse("explore").unwrap();
    roster
        .templates
        .get_mut(&explore)
        .unwrap()
        .requires_native_mint = true;
    create_with(&tree, None, roster);
    drain(&tree, dir, 10);
    tree.pair_machines(Some(paired(&[
        ("fixture", "fixture-runner"),
        ("mac", "mac-runner"),
    ])));
    let request = |workspace, machine: Option<&str>, path: Option<&str>| {
        let mut request =
            SpawnAgentRequest::test_named("implement", Tier::Mutate, "fix", "fix the bug");
        request.workspace = workspace;
        request.machine = machine.map(str::to_owned);
        request.workspace_path = path.map(str::to_owned);
        TopologyTool::SpawnAgent(request)
    };
    let code = |settlement: &Settlement| match settlement {
        Settlement::Applied(body) => body["code"].as_str().unwrap_or_default().to_owned(),
        other => panic!("{other:?}"),
    };
    // A fork runs on the caller's runner in a copy of its own, minted
    // before its line is created.
    let fork = tool(&tree, 1, "fork", request(SpawnWorkspace::Fork, None, None));
    assert!(
        matches!(&fork, Settlement::Applied(body)
            if body["result"]["agent_id"] == "c1"
                && body["result"]["workspace"]["mode"] == "fork"
                && body["result"]["workspace"]["id"] == "ws-c1"),
        "{fork:?}"
    );
    assert!(!tree.vcs_due(100).unwrap().is_empty(), "the mint is due");
    // Another machine needs a directory on it, and has no fork to give.
    let bare = tool(
        &tree,
        2,
        "bare",
        request(SpawnWorkspace::Inherit, Some("mac"), None),
    );
    assert_eq!(code(&bare), "runner_mismatch", "{bare:?}");
    let forked = tool(
        &tree,
        3,
        "forked",
        request(SpawnWorkspace::Fork, Some("mac"), Some("/Users/me/app")),
    );
    assert_eq!(code(&forked), "cross_runner_copy_unavailable", "{forked:?}");
    let unpaired = tool(
        &tree,
        4,
        "unpaired",
        request(SpawnWorkspace::Inherit, Some("build-box"), Some("/srv/app")),
    );
    assert_eq!(code(&unpaired), "runner_not_configured", "{unpaired:?}");
    // On a paired machine the child's line is created there, in the named
    // directory.
    let remote = tool(
        &tree,
        5,
        "remote",
        request(SpawnWorkspace::Inherit, Some("mac"), Some("/Users/me/app")),
    );
    assert!(
        matches!(&remote, Settlement::Applied(body) if body["result"]["agent_id"] == "c2"),
        "{remote:?}"
    );
    assert_eq!(created_on(&tree, 100, "c2").as_deref(), Some("mac"));
    // `local` and the session's own runner name both mean the caller's
    // runner, and its line is created there.
    for (seq, machine, agent) in [(6, "local", "c3"), (7, "fixture", "c4")] {
        let local = tool(
            &tree,
            seq,
            machine,
            request(SpawnWorkspace::Inherit, Some(machine), None),
        );
        assert!(
            matches!(&local, Settlement::Applied(body) if body["result"]["agent_id"] == agent),
            "{local:?}"
        );
        assert_eq!(created_on(&tree, 100, agent).as_deref(), Some("fixture"));
    }
    // The roster shows each child's machine and directory, to the model
    // and on the wire.
    let listed = tool(&tree, 8, "list", list());
    let Settlement::Applied(body) = &listed else {
        panic!("{listed:?}")
    };
    let row = |agent: &str| {
        body["result"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["agent_id"] == agent)
            .cloned()
            .unwrap_or_else(|| panic!("{agent} in {body}"))
    };
    assert_eq!(row("c2")["machine"], "mac");
    assert_eq!(row("c2")["workspace_path"], "/Users/me/app");
    assert_eq!(row("c3")["machine"], "fixture");
    assert_eq!(row("c3")["workspace_path"], "/checkout");
    assert_eq!(row("c1")["workspace"], "fork");
    let view = tree.topology_view().unwrap().unwrap();
    let node = |agent: &str| {
        view.nodes
            .iter()
            .find(|node| node.agent_id == agent)
            .unwrap()
    };
    assert_eq!(node("c2").runner.name, "mac");
    assert_eq!(node("c2").runner.runner_id, "mac-runner");
    assert_eq!(node("c2").workspace_path, "/Users/me/app");
    assert_eq!(node("c3").runner, node(ID).runner);
    assert_eq!(node(ID).runner.name, "fixture");
    assert_eq!(node(ID).runner.runner_id, "fixture-runner");
    // A mutate request on a read_only card is clipped, never refused.
    let mut clipped = SpawnAgentRequest::test_named("review", Tier::Mutate, "read", "read it");
    clipped.request_key = Some("clipped".to_owned());
    let clipped = tool(&tree, 9, "clipped", TopologyTool::SpawnAgent(clipped));
    assert!(
        matches!(&clipped, Settlement::Applied(body) if body["result"]["tier"] == "read_only"),
        "{clipped:?}"
    );
    // A template whose native mint effect a hosted spawn cannot run.
    let native = SpawnAgentRequest::test_named("explore", Tier::ReadOnly, "map", "map it");
    let native = tool(&tree, 10, "native", TopologyTool::SpawnAgent(native));
    assert_eq!(code(&native), "mint_unavailable", "{native:?}");
}

/// Only the runners Home proved are paired, and a child placed on one
/// records that runner's stable id: a machine named like the session's
/// runner id still runs on its own runner, under its own name.
#[test]
fn a_session_runner_name_repaired_to_another_machine_places_nothing_there() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let request = || {
        TopologyTool::SpawnAgent(SpawnAgentRequest::test_named(
            "implement",
            Tier::Mutate,
            "fix",
            "fix it",
        ))
    };
    // The owner re-pairs the session's runner name with another machine: no
    // child is placed on the root's machine under that name.
    tree.pair_machines(Some(paired(&[("fixture", "other-runner")])));
    let repaired = tool(&tree, 1, "repaired", request());
    assert_eq!(refusal(&repaired), "runner_not_configured", "{repaired:?}");
    let view = tree.topology_view().unwrap().unwrap();
    let root = &view
        .nodes
        .iter()
        .find(|node| node.agent_id == ID)
        .unwrap()
        .runner;
    assert_eq!(
        (root.name.as_str(), root.runner_id.as_str()),
        ("fixture-runner", "fixture-runner")
    );
    // Paired with the root's machine again, the child's line is created there.
    tree.pair_machines(Some(paired(&[("fixture", "fixture-runner")])));
    let restored = tool(&tree, 2, "restored", request());
    assert_eq!(refusal(&restored), "", "{restored:?}");
    assert_eq!(created_on(&tree, 100, "c1").as_deref(), Some("fixture"));
}

#[test]
fn a_named_machine_is_placed_by_the_runner_id_its_pairing_proves() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let request = |machine: &str| {
        let mut request = SpawnAgentRequest::test_named("implement", Tier::Mutate, "port", "port");
        request.machine = Some(machine.to_owned());
        request.workspace_path = Some("/srv/app".to_owned());
        TopologyTool::SpawnAgent(request)
    };
    // Until Home pairs another machine, none but the session's is paired.
    let unread = tool(&tree, 1, "unread", request("mac"));
    assert_eq!(refusal(&unread), "runner_not_configured", "{unread:?}");
    // A runner Home holds no pin for is not paired either.
    tree.pair_machines(Some(paired(&[
        ("fixture", "fixture-runner"),
        ("fixture-runner", "other-runner"),
    ])));
    let unpinned = tool(&tree, 2, "unpinned", request("mac"));
    assert_eq!(refusal(&unpinned), "runner_not_configured", "{unpinned:?}");
    let lookalike = tool(&tree, 3, "lookalike", request("fixture-runner"));
    assert_eq!(refusal(&lookalike), "", "{lookalike:?}");
    assert_eq!(
        created_on(&tree, 100, "c1").as_deref(),
        Some("fixture-runner")
    );
    let view = tree.topology_view().unwrap().unwrap();
    let label = &view
        .nodes
        .iter()
        .find(|node| node.agent_id == "c1")
        .unwrap()
        .runner;
    assert_eq!(
        (label.name.as_str(), label.runner_id.as_str()),
        ("fixture-runner", "other-runner")
    );
    let listed = tool(&tree, 4, "list", list());
    let Settlement::Applied(body) = &listed else {
        panic!("{listed:?}")
    };
    let row = body["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["agent_id"] == "c1")
        .unwrap();
    assert_eq!(row["machine"], "fixture-runner", "{body}");
    // Home holds that runner's pin while the child is open.
    let directory = tree.directory().unwrap().unwrap();
    assert_eq!(
        directory.projection.body.unwrap()["remote_runners"],
        json!(["other-runner"])
    );
}

/// Home counts a session on the machines where its agents work, not on every
/// one it may use.
#[test]
fn a_session_names_the_machines_its_agents_work_on() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    tree.pair_machines(Some(paired(&[
        ("fixture", "fixture-runner"),
        ("mac", "other-runner"),
    ])));
    let working = || tree.directory().unwrap().unwrap().projection.body.unwrap();
    assert_eq!(working()["working_runners"], json!([]));
    let mut request = SpawnAgentRequest::test_named("implement", Tier::Mutate, "port", "port");
    request.machine = Some("mac".to_owned());
    request.workspace_path = Some("/srv/app".to_owned());
    let (line, start) = running(&tree, dir, 100, TopologyTool::SpawnAgent(request));
    assert_eq!(working()["busy"], true);
    assert_eq!(working()["working_runners"], json!(["other-runner"]));
    let end = ended(&start.command.command_id, turn(1), completed());
    send(&tree, &line, 2, facts("c1", 2, vec![end]), 110);
    assert_eq!(working()["working_runners"], json!([]));
}

/// Home wakes these after a sign-in, and a sub-agent's also while its root
/// waits for nothing. A follow-up behind a running turn waits for that turn.
#[test]
fn a_session_names_the_lines_whose_work_has_not_started() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let unstarted = || {
        let row = tree.directory().unwrap().unwrap().projection.body.unwrap();
        let mut lines = row["unstarted"].as_array().unwrap().clone();
        lines.sort_by_key(ToString::to_string);
        (row["busy"] == true, lines)
    };
    let [root, child] = [ID, "c1"].map(|node| line_object(&line_for_node(ID, node).unwrap()));
    assert_eq!(unstarted(), (false, vec![]));

    let first = "00000000-0000-4000-8000-0000000000d1";
    send(&tree, "home", 2, root_submission(first, "go"), 11);
    drain(&tree, dir, 11);
    assert_eq!(
        unstarted(),
        (false, vec![json!({"line": root, "account": ""})])
    );
    let start = facts(ID, 1, vec![accepted(first, turn(1))]);
    send(&tree, &root, 1, start, 12);
    assert_eq!(unstarted(), (true, vec![]));
    let next = "00000000-0000-4000-8000-0000000000d2";
    send(&tree, "home", 3, root_submission(next, "then"), 13);
    assert_eq!(unstarted(), (true, vec![]));

    tool(&tree, 2, "spawn", spawn());
    drain(&tree, dir, 100);
    let start = tree.alarm(100).unwrap().remove(0);
    let effect: CommandEffect = decode(&start.envelope.body).unwrap();
    let waiting = json!({"line": child, "account": "test-account"});
    assert_eq!(unstarted(), (true, vec![waiting]));
    let start = vec![accepted(&effect.command.command_id, turn(2))];
    send(&tree, &child, 1, facts("c1", 1, start), 100);
    assert_eq!(unstarted(), (true, vec![]));
}

#[test]
fn root_turns_carry_unread_child_mail_until_a_line_accepts_it() {
    use crate::orchestration::protocol::{AttemptId, MessagePurpose};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    tool(&tree, 1, "spawn", spawn());
    let child = line_object(&line_for_node(ID, "c1").unwrap());
    let mailed = send(
        &tree,
        &child,
        1,
        TreeRequest::Topology(TopologyCall {
            call: "finding".to_owned(),
            attempt: Some(AttemptId::new("c1", 1)),
            tool: TopologyTool::MessageAgent(MessageAgentRequest {
                agent_id: ID.to_owned(),
                message: "the cache <is> stale".to_owned(),
                purpose: Some(MessagePurpose::Finding),
                in_reply_to: None,
                refresh: None,
            }),
            nested: false,
        }),
        20,
    );
    let Settlement::Applied(mailed) = mailed.settlement else {
        panic!("{mailed:?}");
    };
    let message = mailed["result"]["message_id"].as_str().unwrap().to_owned();
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let mut seq = 1;
    let mut submit = |id: &str, text: &str, kind| {
        seq += 1;
        let mut request = root_submission(id, text);
        if let TreeRequest::Submit { submission } = &mut request {
            submission.kind = kind;
            if kind == SubmissionKind::SendNowSteer {
                submission.target_turn_id = Some("running".to_owned());
            }
        }
        assert_eq!(
            send(&tree, "home", seq, request, 30).settlement,
            Settlement::Applied(json!(id))
        );
        let command = tree.store.load(ID).unwrap().unwrap();
        let command = command.rows().command(id).unwrap();
        (command.text.clone(), command.message_ids.clone())
    };
    // A steer joins a running turn; it takes no mail.
    let steer = submit("steer", "look again", SubmissionKind::SendNowSteer);
    assert_eq!(steer, ("look again".to_owned(), vec![]));
    let (first, ids) = submit("first", "continue", SubmissionKind::RootStart);
    assert_eq!(ids, std::slice::from_ref(&message));
    assert!(
        first.starts_with("continue\n\n")
            && first.contains(&format!(
                "<child_message message_id=\"{message}\" from=\"c1\" purpose=\"finding\">\nthe cache &lt;is&gt; stale\n</child_message>"
            )),
        "{first}"
    );
    // The batch is the projector's: the operator's own text and one mail row.
    let (own, rows) = crate::hosted::projection_text::split_child_mail(&first, &ids).unwrap();
    assert_eq!((own, rows.len()), ("continue", 1));
    // The pending command reserves the mail: a second turn does not repeat it.
    assert_eq!(
        submit("second", "and then", SubmissionKind::RootStart),
        ("and then".to_owned(), vec![])
    );
    // A command the Line withdraws leaves its mail unread for the next turn.
    assert_eq!(
        send(
            &tree,
            &root,
            2,
            TreeRequest::QueueWithdrawn {
                line: line_for_node(ID, ID).unwrap(),
                command: "first".to_owned(),
            },
            40,
        )
        .settlement,
        Settlement::Applied(json!("accepted"))
    );
    let (third, ids) = submit("third", "retry", SubmissionKind::RootStart);
    assert_eq!(ids, std::slice::from_ref(&message));
    // Its effect is the framed text, matched to the operator's submission.
    let effect = tree
        .alarm(50)
        .unwrap()
        .into_iter()
        .map(|delivery| decode::<CommandEffect>(&delivery.envelope.body).unwrap())
        .find(|effect| effect.command.command_id == "steer")
        .expect("root effects are queued in order");
    assert_eq!(effect.command.text, "look again");
    tree.store
        .coordinate(|tx, rows| {
            let rows = rows.as_ref().unwrap();
            let effect = rows::command_effect(tx, rows, "third").unwrap();
            assert_eq!(effect.command.text, third);
            Ok(())
        })
        .unwrap();
    // The Line accepting the command acknowledges its mail exactly once.
    let locator = head(&line_create_id(ID, ID));
    let checkpoint = locator.checkpoint_id();
    let record = |seq, change, facts| {
        FeedRecord::from_store(
            serde_json::from_value::<FeedHeader>(json!({
                "seq": seq, "session_id": locator.session_id(), "branch_id": locator.branch_id(),
                "committed_at_ms": 100 + seq, "change": change,
            }))
            .unwrap(),
            facts,
        )
    };
    let line = line_for_node(ID, ID).unwrap();
    let accepted = TreeRequest::Facts(LineFacts {
        records: vec![
            record(
                1,
                json!({"created": {"genesis": checkpoint, "revision": 1, "line": line, "generation": 1}}),
                vec![],
            ),
            record(
                2,
                json!({"advanced": {"parent": checkpoint, "checkpoint": checkpoint, "revision": 2, "head": "working"}}),
                vec![FeedFact::CommandAccepted {
                    command_id: CommandId::new("third").unwrap(),
                    kind: FeedCommandKind::Root {
                        origin: TurnOrigin::UserPrompt,
                    },
                    turn_id: Some("00000000-0000-4000-8000-000000000147".parse().unwrap()),
                    sequence: 1,
                    operation_id: None,
                }],
            ),
        ],
        reads: vec![],
        cell_answers: Vec::new(),
        nested_calls: Vec::new(),
        presentation: None,
        timing: None,
        notices: Vec::new(),
        resends: false,
    });
    assert_eq!(
        send(&tree, &root, 3, accepted, 60).settlement,
        Settlement::Applied(json!(2))
    );
    assert_eq!(
        submit("fourth", "next", SubmissionKind::RootStart),
        ("next".to_owned(), vec![])
    );
    tree.store.assert_hosted_baseline().unwrap();
}

#[test]
fn creates_carry_each_nodes_granted_line_tools() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    let root = tree.alarm(10).unwrap().remove(0);
    let tools = create_tools(&root);
    assert!(tools.iter().any(|name| name == "spawn_agent"), "{tools:?}");
    assert!(
        !tools.iter().any(|name| name == "submit_result"),
        "{tools:?}"
    );
    let receipt = fake_line(dir, &root, true, false);
    tree.acknowledge(&receipt, 10).unwrap();
    tool(&tree, 1, "spawn", spawn());
    let child = tree
        .alarm(110)
        .unwrap()
        .into_iter()
        .find(|delivery| delivery.envelope.body["op"] == "create")
        .expect("the child's create");
    let tools = create_tools(&child);
    assert!(
        tools.iter().any(|name| name == "submit_result"),
        "{tools:?}"
    );
    // The review card spawns nothing, so the child is offered no spawn.
    assert!(!tools.iter().any(|name| name == "spawn_agent"), "{tools:?}");
    // A child spawned without a result schema is offered no submit_result.
    tree.acknowledge(&fake_line(dir, &child, true, false), 110)
        .unwrap();
    let freeform = SpawnAgentRequest::test_review().freeform();
    tool(&tree, 2, "freeform", TopologyTool::SpawnAgent(freeform));
    let line = line_object(&line_for_node(ID, "c2").unwrap());
    let freeform = tree
        .alarm(110)
        .unwrap()
        .into_iter()
        .find(|delivery| {
            delivery.envelope.stream.dst == line && delivery.envelope.body["op"] == "create"
        })
        .expect("the freeform child's create");
    let tools = create_tools(&freeform);
    assert!(
        !tools.iter().any(|name| name == "submit_result"),
        "{tools:?}"
    );
}

#[test]
fn a_line_refusal_holds_its_node_and_another_lines_refusal_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = line_for_node(ID, ID).unwrap();
    let other = line_for_node(ID, "c9").unwrap();
    let denied = send(
        &tree,
        &line_object(&line),
        1,
        TreeRequest::LineRefused {
            line: other,
            reason: "configure refused".to_owned(),
        },
        20,
    )
    .settlement;
    assert!(
        matches!(&denied, Settlement::Applied(body) if body["kind"] == "refused" && body["code"] == "grant_denied"),
        "{denied:?}"
    );
    let accepted = send(
        &tree,
        &line_object(&line),
        2,
        TreeRequest::LineRefused {
            line,
            reason: "configure refused".to_owned(),
        },
        21,
    )
    .settlement;
    assert!(
        matches!(&accepted, Settlement::Applied(body) if body["kind"] != "refused"),
        "{accepted:?}"
    );
    assert_eq!(
        tree.attach(ID, None).unwrap().unwrap().roster[0].status,
        crate::orchestration::protocol::NodeStatus::RecoveryRequired
    );
}

#[test]
fn operator_topology_controls_reach_exact_nodes_and_stop_all_children() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    tool(&tree, 1, "spawn-1", spawn());
    tool(&tree, 2, "spawn-2", spawn());
    let status = |tree: &TreeCoordinator<NativeDatabase>, id: &str| {
        tree.attach(id, None)
            .unwrap()
            .unwrap()
            .roster
            .into_iter()
            .find(|node| node.agent_id == id)
            .unwrap()
            .status
    };
    let children: Vec<String> = tree
        .attach(ID, None)
        .unwrap()
        .unwrap()
        .roster
        .into_iter()
        .filter(|node| node.parent_agent_id.is_some())
        .map(|node| node.agent_id)
        .collect();
    assert_eq!(children.len(), 2, "{children:?}");
    // A refresh reads the committed tree each time, root first.
    let view = tree.topology_view().unwrap().unwrap();
    assert!(view.solicited);
    assert_eq!(view.nodes[0].agent_id, ID);
    assert_eq!(view.nodes.len(), 3);
    assert_eq!(tree.topology_view().unwrap().unwrap(), view);

    let interrupt = TreeRequest::InterruptNode {
        caller: ID.to_owned(),
        target: children[0].clone(),
    };
    assert_eq!(
        send(&tree, "home", 2, interrupt, 20).settlement,
        Settlement::Applied(json!("accepted"))
    );
    assert_eq!(status(&tree, &children[0]), NodeStatus::Interrupted);
    assert_ne!(status(&tree, &children[1]), NodeStatus::Interrupted);
    // Only the root may stop all, and an unknown target is refused.
    let denied = send(
        &tree,
        "home",
        3,
        TreeRequest::StopAll {
            caller: children[1].clone(),
        },
        20,
    );
    assert!(
        matches!(&denied.settlement, Settlement::Applied(body) if body["code"] == "grant_denied"),
        "{denied:?}"
    );
    let unknown = TreeRequest::InterruptNode {
        caller: ID.to_owned(),
        target: "nobody".to_owned(),
    };
    assert!(matches!(
        send(&tree, "home", 4, unknown, 20).settlement,
        Settlement::Applied(body) if body["kind"] == "refused"
    ));
    assert_eq!(
        send(
            &tree,
            "home",
            5,
            TreeRequest::StopAll {
                caller: ID.to_owned()
            },
            20
        )
        .settlement,
        Settlement::Applied(json!("accepted"))
    );
    for child in &children {
        assert_eq!(status(&tree, child), NodeStatus::Closed);
    }
    assert_ne!(status(&tree, ID), NodeStatus::Closed);
    assert!(tree.topology_view().unwrap().unwrap().revision > view.revision);
}

#[test]
fn delete_waits_for_unresolved_commands_except_paused_root_followups() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    let command = "00000000-0000-4000-8000-0000000000c2";
    let mut request = root_submission(command, "later");
    if let TreeRequest::Submit { submission } = &mut request {
        submission.target_turn_id = Some("queue".to_owned());
    }
    send(&tree, "home", 2, request, 20);
    drain(&tree, dir.path(), 20);
    assert!(!tree.close_for_delete(21, &["other".to_owned()]).unwrap());
    assert!(tree.close_for_delete(22, &[command.to_owned()]).unwrap());
}

#[test]
fn only_the_owning_line_withdraws_a_queued_root_command() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let command = "00000000-0000-4000-8000-0000000000c2";
    let mut submission = root_submission(command, "later");
    if let TreeRequest::Submit { submission } = &mut submission {
        submission.target_turn_id = Some("queue".to_owned());
    }
    send(&tree, "home", 2, submission, 20);
    assert!(
        tree.store
            .load(ID)
            .unwrap()
            .unwrap()
            .rows()
            .command(command)
            .is_some_and(|c| !c.withdrawn)
    );
    let root = line_for_node(ID, ID).unwrap();
    let foreign = TreeRequest::QueueWithdrawn {
        line: root.clone(),
        command: command.to_owned(),
    };
    // The request must come from the line it names.
    let other = line_object(&line_for_node(ID, "c1").unwrap());
    assert!(matches!(
        send(&tree, &other, 1, foreign.clone(), 20).settlement,
        Settlement::Applied(body) if body["code"] == "grant_denied"
    ));
    assert_eq!(
        send(&tree, &line_object(&root), 1, foreign, 20).settlement,
        Settlement::Applied(json!("accepted"))
    );
    assert!(
        tree.store
            .load(ID)
            .unwrap()
            .unwrap()
            .rows()
            .command(command)
            .unwrap()
            .withdrawn
    );
}

#[test]
fn call_detail_targets_and_agent_views_stay_inside_the_tree() {
    use crate::hosted::cloud::call_detail::CallTarget;
    use crate::hosted::cloud::home::wire::AgentRead;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let unavailable = |target: Option<CallTarget>| match target {
        Some(CallTarget::Unavailable { reason }) => reason,
        other => panic!("expected unavailable: {other:?}"),
    };
    let root_line = line_object(&line_for_node(ID, ID).unwrap());
    assert!(matches!(
        tree.call_target(None, "call").unwrap(),
        Some(CallTarget::Line { line, preview: None }) if line == root_line
    ));
    // The root is not its own child, and an unknown agent is no child.
    assert!(unavailable(tree.call_target(Some(ID), "call").unwrap()).contains("not part"));
    assert!(unavailable(tree.call_target(Some("c1"), "call").unwrap()).contains("not part"));
    let read = || -> AgentRead {
        serde_json::from_value(json!({"attachment": 1, "generation": "1", "seq": 4, "mark": null}))
            .unwrap()
    };
    assert!(tree.wire_agent("c1", &read()).unwrap().is_none());
    assert!(tree.wire_agent(ID, &read()).unwrap().is_none());

    tool(&tree, 1, "spawn", spawn());
    let child_line = line_object(&line_for_node(ID, "c1").unwrap());
    assert!(matches!(
        tree.call_target(Some("c1"), "call").unwrap(),
        Some(CallTarget::Line { line, preview: None }) if line == child_line
    ));
    let view = serde_json::to_value(tree.wire_agent("c1", &read()).unwrap().unwrap()).unwrap();
    assert_eq!(view["seq"], 4);
    let snapshot: Value = serde_json::from_str(view["frames"][0].as_str().unwrap()).unwrap();
    assert_eq!(
        (
            &snapshot["frame"],
            &snapshot["scope"],
            &snapshot["attachment"]
        ),
        (&json!("snapshot"), &json!({"agent": "c1"}), &json!(1))
    );
    // The child did not move: the mark answers, and nothing is sent.
    let held: AgentRead = serde_json::from_value(
        json!({"attachment": 1, "generation": "1", "seq": 4, "mark": view["mark"]}),
    )
    .unwrap();
    let again = serde_json::to_value(tree.wire_agent("c1", &held).unwrap().unwrap()).unwrap();
    assert_eq!(
        (&again["seq"], &again["mark"], &again["frames"]),
        (&json!(4), &view["mark"], &json!([]))
    );
}

/// One feed record of the line created for `node`.
fn feed(node: &str, seq: u64, facts: Vec<FeedFact>) -> FeedRecord {
    let locator = head(&line_create_id(ID, node));
    let checkpoint = locator.checkpoint_id();
    let change = if seq == 1 {
        json!({"created": {"genesis": checkpoint, "revision": 1,
            "line": line_for_node(ID, node).unwrap(), "generation": 1}})
    } else {
        json!({"advanced": {"parent": checkpoint, "checkpoint": checkpoint,
            "revision": seq, "head": "working"}})
    };
    FeedRecord::from_store(
        serde_json::from_value::<FeedHeader>(json!({
            "seq": seq, "session_id": locator.session_id(), "branch_id": locator.branch_id(),
            "committed_at_ms": 100 + seq, "change": change,
        }))
        .unwrap(),
        facts,
    )
}

fn accepted(command: &str, turn: TurnId) -> FeedFact {
    FeedFact::CommandAccepted {
        command_id: CommandId::new(command).unwrap(),
        kind: FeedCommandKind::Root {
            origin: TurnOrigin::UserPrompt,
        },
        turn_id: Some(turn),
        sequence: 1,
        operation_id: None,
    }
}

/// A line's facts for `node`; a terminal carries its terminal read.
fn facts(node: &str, seq: u64, facts: Vec<FeedFact>) -> TreeRequest {
    let locator = head(&line_create_id(ID, node));
    let reads = facts
        .iter()
        .filter_map(|fact| match fact {
            FeedFact::TurnTerminal { turn_id, .. } => Some((
                ReadRequest::Terminal {
                    branch: locator.branch_id(),
                    checkpoint: locator.checkpoint_id(),
                    turn_id: *turn_id,
                },
                ReadValue::Terminal(TerminalRead::Other),
            )),
            _ => None,
        })
        .collect();
    TreeRequest::Facts(LineFacts {
        records: vec![feed(node, seq, facts)],
        reads,
        cell_answers: Vec::new(),
        nested_calls: Vec::new(),
        presentation: None,
        timing: None,
        notices: Vec::new(),
        resends: false,
    })
}

fn ended(command: &str, turn: TurnId, outcome: FeedTurnOutcome) -> FeedFact {
    FeedFact::TurnTerminal {
        turn_id: turn,
        command_id: CommandId::new(command).unwrap(),
        outcome,
        closed_exchange: true,
        steering_settled_unapplied: false,
        usage: TurnUsage::default(),
    }
}

fn completed() -> FeedTurnOutcome {
    FeedTurnOutcome::Completed {
        finish: FinishReason::Stop,
    }
}

fn turn(n: u8) -> TurnId {
    format!("00000000-0000-4000-8000-0000000002{n:02}")
        .parse()
        .unwrap()
}

/// Every command effect due now, without settling any.
fn effects(tree: &TreeCoordinator<NativeDatabase>, now: i64) -> Vec<CommandEffect> {
    tree.alarm(now)
        .unwrap()
        .into_iter()
        .filter_map(|delivery| decode::<CommandEffect>(&delivery.envelope.body).ok())
        .collect()
}

/// Spawns c1 from the root (root line sequence 1) and admits its first
/// turn, `turn(1)`, on c1's line (sequence 1). Returns c1's line.
fn running_child(tree: &TreeCoordinator<NativeDatabase>, dir: &Path, now: i64) -> String {
    running(tree, dir, now, spawn()).0
}

/// Spawns `request` from the root as c1 and admits its first turn,
/// `turn(1)`. Returns c1's line and its Start.
fn running(
    tree: &TreeCoordinator<NativeDatabase>,
    dir: &Path,
    now: i64,
    request: TopologyTool,
) -> (String, CommandEffect) {
    tool(tree, 1, "spawn", request);
    drain(tree, dir, now);
    let start = tree.alarm(now).unwrap().remove(0);
    let effect: CommandEffect = decode(&start.envelope.body).unwrap();
    assert_eq!(effect.command.kind, AgentCommandKind::Start);
    tree.acknowledge(&fake_line(dir, &start, true, false), now)
        .unwrap();
    let line = line_object(&effect.line_id);
    send(
        tree,
        &line,
        1,
        facts("c1", 1, vec![accepted(&effect.command.command_id, turn(1))]),
        now,
    );
    (line, effect)
}

/// `node`'s record `seq`: its turn says `text` and ends.
fn says_and_ends(node: &str, seq: u64, command: &str, turn: TurnId, text: &str) -> TreeRequest {
    use crate::hosted::sessions::projector::{ReadActor, ReadItem, ReadPart};
    let locator = head(&line_create_id(ID, node));
    let entry: EntryId = "00000000-0000-4000-8000-000000000380".parse().unwrap();
    let TreeRequest::Facts(mut page) = facts(
        node,
        seq,
        vec![
            FeedFact::HistoryAppended {
                turn_id: Some(turn),
                segment: HistorySegmentKind::Conversation,
                first_ordinal: 0,
                count: 1,
                first_entry: entry,
                last_entry: entry,
                tool_results: Vec::new(),
            },
            ended(command, turn, completed()),
        ],
    ) else {
        unreachable!()
    };
    page.reads.insert(
        0,
        (
            ReadRequest::Items {
                branch: locator.branch_id(),
                checkpoint: locator.checkpoint_id(),
                first_ordinal: 0,
                count: 1,
                first_entry: Some(entry),
                last_entry: Some(entry),
            },
            ReadValue::Items(Some(vec![ReadItem {
                actor: ReadActor::Assistant,
                harness_authored: false,
                parts: vec![ReadPart::Text(text.to_owned())],
            }])),
        ),
    );
    TreeRequest::Facts(page)
}

/// The refusal code of a settled tool call, or "" when it succeeded.
fn refusal(settlement: &Settlement) -> String {
    match settlement {
        Settlement::Applied(body) => body["code"].as_str().unwrap_or_default().to_owned(),
        other => panic!("{other:?}"),
    }
}

fn child_call(attempt: u32, call: &str, tool: TopologyTool) -> TreeRequest {
    TreeRequest::Topology(TopologyCall {
        call: call.to_owned(),
        attempt: Some(crate::orchestration::protocol::AttemptId::new(
            "c1", attempt,
        )),
        tool,
        nested: false,
    })
}

fn output_json(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> String {
    tree.store
        .update_with(|_, rows| Ok(rows.attempt(agent).unwrap().output_json.clone()))
        .unwrap()
        .unwrap_or_default()
}

#[test]
fn a_freeform_child_settles_on_its_final_text_without_submit_result() {
    use crate::orchestration::protocol::{NodeStatus, SubmitResultRequest};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let freeform =
        SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it").freeform();
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(freeform));
    assert!(
        !start.command.text.contains("submit_result") && start.command.text.contains("final"),
        "{}",
        start.command.text
    );
    // With no schema there is nothing to submit.
    let submit = send(
        &tree,
        &child,
        2,
        child_call(
            1,
            "submit",
            TopologyTool::SubmitResult(SubmitResultRequest {
                output: json!({"ok": true}),
            }),
        ),
        120,
    )
    .settlement;
    assert_eq!(refusal(&submit), "grant_denied", "{submit:?}");
    // The turn's last words are its result: no corrective round, no nudge.
    send(
        &tree,
        &child,
        3,
        says_and_ends(
            "c1",
            2,
            &start.command.command_id,
            turn(1),
            "two bugs, both in parse",
        ),
        121,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    assert_eq!(output_json(&tree, "c1"), r#""two bugs, both in parse""#);
    assert!(
        effects(&tree, 121)
            .iter()
            .all(|effect| effect.command.kind != AgentCommandKind::Corrective),
        "a freeform child is never nudged"
    );
    let waited = tool(
        &tree,
        2,
        "wait",
        TopologyTool::WaitAgents(WaitAgentsRequest {
            agent_ids: Some(vec!["c1".to_owned()]),
            timeout_ms: Some(1_000),
        }),
    );
    assert!(
        matches!(&waited, Settlement::Applied(body)
            if body.to_string().contains("two bugs, both in parse")),
        "{waited:?}"
    );
}

/// A freeform result that JSON escaping would expand past the output bound
/// keeps the longest prefix whose encoding fits it.
#[test]
fn a_freeform_result_fits_the_output_bound_after_escaping() {
    use crate::orchestration::protocol::{MAX_OUTPUT_JSON_BYTES, NodeStatus};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let freeform =
        SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it").freeform();
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(freeform));
    // Each control byte escapes to six (`\u0001`).
    let text = format!("a{}", "\u{1}".repeat(200_000));
    send(
        &tree,
        &child,
        2,
        says_and_ends("c1", 2, &start.command.command_id, turn(1), &text),
        121,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    let output = output_json(&tree, "c1");
    assert!(output.len() <= MAX_OUTPUT_JSON_BYTES, "{}", output.len());
    // Quotes, `a`, then as many six-byte escapes as fit.
    let escapes = (MAX_OUTPUT_JSON_BYTES - 3) / 6;
    assert_eq!(output.len(), 3 + escapes * 6);
    let kept: String = serde_json::from_str(&output).unwrap();
    assert_eq!(kept.len(), 1 + escapes);
}

#[test]
fn a_schema_child_submits_its_object_without_a_token_once() {
    use crate::orchestration::protocol::{NodeStatus, SubmitResultRequest};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let request = SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it");
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(request));
    assert!(
        start.command.text.contains("submit_result")
            && start.command.text.contains(r#""required":["ok"]"#)
            && !start.command.text.contains("turn_token"),
        "{}",
        start.command.text
    );
    let submit = |seq, output| {
        send(
            &tree,
            &child,
            seq,
            child_call(
                1,
                &format!("submit-{seq}"),
                TopologyTool::SubmitResult(SubmitResultRequest { output }),
            ),
            120,
        )
        .settlement
    };
    let wrong = submit(2, json!({"ok": "yes"}));
    assert_eq!(refusal(&wrong), "schema_mismatch", "{wrong:?}");
    let right = submit(3, json!({"ok": true}));
    assert_eq!(refusal(&right), "", "{right:?}");
    let again = submit(4, json!({"ok": false}));
    assert_eq!(refusal(&again), "submit_duplicate_conflict", "{again:?}");
    // The submitted object, not the turn's last words, is the result.
    send(
        &tree,
        &child,
        5,
        says_and_ends("c1", 2, &start.command.command_id, turn(1), "submitted"),
        121,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    assert_eq!(output_json(&tree, "c1"), r#"{"ok":true}"#);
}

/// A closed child's receipts are pruned, but its submitted object is the
/// attempt's result and survives the prune and a reopen.
#[test]
fn a_submitted_result_survives_pruning_and_reopen() {
    use super::waits::prune_closed_receipts;
    use crate::orchestration::protocol::{NodeStatus, SubmitResultRequest};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let request = SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it");
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(request));
    let submitted = send(
        &tree,
        &child,
        2,
        child_call(
            1,
            "submit",
            TopologyTool::SubmitResult(SubmitResultRequest {
                output: json!({"ok": true}),
            }),
        ),
        120,
    )
    .settlement;
    assert_eq!(refusal(&submitted), "", "{submitted:?}");
    send(
        &tree,
        &child,
        3,
        says_and_ends("c1", 2, &start.command.command_id, turn(1), "submitted"),
        121,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    tool(&tree, 2, "close", stop(StopMode::Close));
    drain(&tree, dir, 130);
    assert_eq!(status(&tree, "c1"), NodeStatus::Closed);
    let kinds = |tree: &TreeCoordinator<NativeDatabase>| {
        tree.store
            .update_with(|_, rows| {
                prune_closed_receipts(rows);
                Ok(rows
                    .operations()
                    .values()
                    .filter(|record| record.caller_agent_id == "c1")
                    .map(|record| record.tool_name.clone())
                    .collect::<Vec<_>>())
            })
            .unwrap()
    };
    assert_eq!(kinds(&tree), ["submitted"]);
    let tree = reopen(dir, 140);
    assert_eq!(kinds(&tree), ["submitted"]);
    assert_eq!(output_json(&tree, "c1"), r#"{"ok":true}"#);
}

#[test]
fn a_child_that_ends_with_running_subagents_is_asked_again_before_they_close() {
    use crate::orchestration::protocol::NodeStatus;
    use crate::orchestration::tree::AgentCommandKind;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    roster.bounds.max_depth = 2;
    create_with(&tree, None, roster);
    drain(&tree, dir, 110);
    let lead =
        SpawnAgentRequest::test_named("orchestrate", Tier::ReadOnly, "lead", "split it").freeform();
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(lead));
    let spawned = send(
        &tree,
        &child,
        2,
        child_call(
            1,
            "grandchild",
            TopologyTool::SpawnAgent(
                SpawnAgentRequest::test_named("review", Tier::ReadOnly, "look", "look").freeform(),
            ),
        ),
        120,
    )
    .settlement;
    let Settlement::Applied(body) = &spawned else {
        panic!("{spawned:?}")
    };
    let grandchild = body["result"]["agent_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{body}"))
        .to_owned();
    assert_eq!(status(&tree, &grandchild), NodeStatus::Pending);
    // c1 answers without waiting: it is asked again, naming the
    // grandchild, from its corrective budget, and the grandchild runs on.
    let corrective = |tree: &TreeCoordinator<NativeDatabase>| {
        tree.store
            .update_with(|_, rows| {
                Ok(rows
                    .commands()
                    .values()
                    .find(|command| {
                        command.recipient == "c1"
                            && command.kind == AgentCommandKind::Corrective
                            && command.fact.is_none()
                    })
                    .map(|command| (command.command_id.clone(), command.text.clone())))
            })
            .unwrap()
    };
    let mut command = start.command.command_id.clone();
    let mut seq = 2_u8;
    for round in 1..=2_u8 {
        send(
            &tree,
            &child,
            i64::from(seq) + 1,
            says_and_ends("c1", u64::from(seq), &command, turn(round), "done early"),
            121,
        );
        assert_eq!(status(&tree, "c1"), NodeStatus::Running, "round {round}");
        assert_eq!(
            status(&tree, &grandchild),
            NodeStatus::Pending,
            "round {round}"
        );
        let (next, text) =
            corrective(&tree).unwrap_or_else(|| panic!("round {round}: no corrective round"));
        assert!(
            text.contains(&grandchild) && text.contains("wait_agents"),
            "{text}"
        );
        command = next;
        send(
            &tree,
            &child,
            i64::from(seq) + 2,
            facts(
                "c1",
                u64::from(seq) + 1,
                vec![accepted(&command, turn(round + 1))],
            ),
            122,
        );
        seq += 2;
    }
    // Its corrective budget spent, its answer stands and the grandchild it
    // left behind is closed instead of refusing that answer.
    send(
        &tree,
        &child,
        i64::from(seq) + 1,
        says_and_ends("c1", u64::from(seq), &command, turn(3), "done early"),
        123,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    assert_eq!(output_json(&tree, "c1"), r#""done early""#);
    assert_eq!(status(&tree, &grandchild), NodeStatus::Closed);
}

#[test]
fn list_agents_pages_active_agents_first_within_its_byte_cap() {
    use plakd_wire_types::topology::MAX_LIST_AGENTS_BYTES;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    roster.bounds.max_attempts = 256;
    create_with(&tree, None, roster);
    drain(&tree, dir, 110);
    let long = "a long brief that would bloat an unbounded listing ".repeat(40);
    let spawn_named = |seq: &mut i64, n: usize| {
        let mut request = SpawnAgentRequest::test_named("review", Tier::ReadOnly, &long, "look");
        request.request_key = Some(format!("k{n}"));
        *seq += 1;
        let spawned = tool(
            &tree,
            *seq,
            &format!("spawn-{n}"),
            TopologyTool::SpawnAgent(request),
        );
        assert_eq!(refusal(&spawned), "", "c{n}: {spawned:?}");
    };
    let mut seq = 0;
    // 110 children spawned and closed, then three left running.
    for n in 1..=110 {
        spawn_named(&mut seq, n);
        seq += 1;
        let closed = tool(
            &tree,
            seq,
            &format!("close-{n}"),
            TopologyTool::StopAgent(StopAgentRequest {
                agent_id: format!("c{n}"),
                mode: StopMode::Close,
                discard_workspace: None,
            }),
        );
        assert_eq!(refusal(&closed), "", "{closed:?}");
    }
    for n in 111..=113 {
        spawn_named(&mut seq, n);
    }
    let mut page = |request: ListAgentsRequest| {
        seq += 1;
        match tool(
            &tree,
            seq,
            &format!("list-{seq}"),
            TopologyTool::ListAgents(request),
        ) {
            Settlement::Applied(body) => body["result"].clone(),
            other => panic!("{other:?}"),
        }
    };
    let ids = |page: &Value| -> Vec<String> {
        page["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["agent_id"].as_str().unwrap().to_owned())
            .collect()
    };
    // By default only the running children show.
    let first = page(ListAgentsRequest::default());
    assert_eq!(ids(&first), ["c111", "c112", "c113"]);
    assert_eq!(first["total"], 3);
    assert!(first.get("next_offset").is_none());
    // Closed children page in after them, each page under the cap.
    let mut seen = Vec::new();
    let mut offset = None;
    let mut pages = 0;
    loop {
        let listed = page(ListAgentsRequest {
            include_closed: Some(true),
            limit: Some(100),
            offset,
        });
        assert!(
            listed.to_string().len() <= MAX_LIST_AGENTS_BYTES,
            "{} bytes",
            listed.to_string().len()
        );
        assert_eq!(listed["total"], 113);
        seen.extend(ids(&listed));
        pages += 1;
        match listed["next_offset"].as_u64() {
            Some(next) => offset = Some(u32::try_from(next).unwrap()),
            None => break,
        }
    }
    assert!(pages > 1, "a full listing takes more than one page");
    assert_eq!(&seen[..3], ["c111", "c112", "c113"]);
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 113, "every agent is listed exactly once");
}

#[test]
fn start_prompts_name_the_childs_composition_and_machine() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    let review = crate::orchestration::protocol::TemplateName::parse("review").unwrap();
    roster.templates.get_mut(&review).unwrap().composition =
        Some(plakd_wire_types::selection::CompositionSelection::CodeModeJs);
    create_with(&tree, None, roster);
    drain(&tree, dir, 10);
    tree.pair_machines(Some(paired(&[
        ("fixture", "fixture-runner"),
        ("mac", "mac-runner"),
    ])));
    let start = |agent: &str| {
        let line = line_for_node(ID, agent).unwrap();
        effects(&tree, 100)
            .into_iter()
            .find(|effect| effect.line_id == line && effect.command.kind == AgentCommandKind::Start)
            .unwrap_or_else(|| panic!("{agent} has a Start"))
            .command
            .text
    };
    // A Code Mode reviewer sharing the checkout submits from a cell.
    let spawned = tool(
        &tree,
        1,
        "code",
        TopologyTool::SpawnAgent(SpawnAgentRequest::test_review()),
    );
    assert_eq!(refusal(&spawned), "", "{spawned:?}");
    drain(&tree, dir, 100);
    let code = start("c1");
    assert!(
        code.contains("await tools.submit_result(")
            && code.contains("Workspace: /checkout (your parent's checkout, shared)")
            && !code.contains("Machine:"),
        "{code}"
    );
    // A writer on another machine is told where it runs, and that it is
    // not in its parent's checkout.
    let mut remote = SpawnAgentRequest::test_named("implement", Tier::Mutate, "port", "port it");
    remote.machine = Some("mac".to_owned());
    remote.workspace_path = Some("/Users/me/app".to_owned());
    let spawned = tool(&tree, 2, "remote", TopologyTool::SpawnAgent(remote));
    assert_eq!(refusal(&spawned), "", "{spawned:?}");
    drain(&tree, dir, 100);
    let remote = start("c2");
    assert!(
        remote.contains("Machine: mac\n")
            && remote.contains("Workspace: /Users/me/app\n")
            && remote.contains("not in your parent's checkout")
            && remote.contains("call submit_result with"),
        "{remote}"
    );
}

/// A `plakous-default` card on an OpenAI API row its line binds to
/// JavaScript Code Mode is told to submit from a cell in its first Start,
/// before its line has reported a presentation; a Direct row is not.
#[test]
fn a_first_start_follows_the_api_rows_tool_mode() {
    use plakd_wire_types::selection::CompositionSelection;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    for (template, model) in [("review", "gpt-6.2-sol"), ("explore", "gpt-5.5")] {
        let name = crate::orchestration::protocol::TemplateName::parse(template).unwrap();
        let card = roster.templates.get_mut(&name).unwrap();
        card.account = "openai".to_owned();
        card.tuple_id = model.to_owned();
        card.composition = Some(CompositionSelection::FollowCatalog);
    }
    create_with(&tree, None, roster);
    drain(&tree, dir, 10);
    for (seq, template, agent, code_mode) in
        [(1, "review", "c1", true), (2, "explore", "c2", false)]
    {
        let request = SpawnAgentRequest::test_named(template, Tier::ReadOnly, "read", "read it");
        let spawned = tool(&tree, seq, template, TopologyTool::SpawnAgent(request));
        assert_eq!(refusal(&spawned), "", "{spawned:?}");
        drain(&tree, dir, 100);
        let line = line_for_node(ID, agent).unwrap();
        let start = effects(&tree, 100)
            .into_iter()
            .find(|effect| effect.line_id == line && effect.command.kind == AgentCommandKind::Start)
            .unwrap_or_else(|| panic!("{agent} has a Start"))
            .command
            .text;
        assert_eq!(
            start.contains("await tools.submit_result("),
            code_mode,
            "{start}"
        );
        assert_eq!(
            start.contains("call submit_result with"),
            !code_mode,
            "{start}"
        );
    }
}

/// A Codex row's tool mode is its live catalog's, which only a line reads:
/// a `plakous-default` child's first Start follows what another line on
/// the row reported presenting, and is Direct before any has.
#[test]
fn a_first_start_follows_what_a_line_on_its_row_presented() {
    use plakd_wire_types::selection::CompositionSelection;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    for template in ["review", "explore"] {
        let name = crate::orchestration::protocol::TemplateName::parse(template).unwrap();
        let card = roster.templates.get_mut(&name).unwrap();
        card.account = "codex".to_owned();
        card.tuple_id = "gpt-6.2-sol".to_owned();
        card.composition = Some(CompositionSelection::FollowCatalog);
    }
    create_with(&tree, None, roster);
    drain(&tree, dir, 10);
    let read = SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it");
    tool(&tree, 1, "review", TopologyTool::SpawnAgent(read));
    drain(&tree, dir, 100);
    let start = tree.alarm(100).unwrap().remove(0);
    let first: CommandEffect = decode(&start.envelope.body).unwrap();
    assert!(
        first.command.text.contains("call submit_result with"),
        "{}",
        first.command.text
    );
    tree.acknowledge(&fake_line(dir, &start, true, false), 100)
        .unwrap();
    let mut reported = facts("c1", 1, vec![accepted(&first.command.command_id, turn(1))]);
    if let TreeRequest::Facts(facts) = &mut reported {
        facts.presentation = Some("code-mode-js".to_owned());
    }
    send(&tree, &line_object(&first.line_id), 1, reported, 100);
    let explore = SpawnAgentRequest::test_named("explore", Tier::ReadOnly, "look", "look");
    let spawned = tool(&tree, 2, "explore", TopologyTool::SpawnAgent(explore));
    assert_eq!(refusal(&spawned), "", "{spawned:?}");
    drain(&tree, dir, 100);
    let line = line_for_node(ID, "c2").unwrap();
    let second = effects(&tree, 100)
        .into_iter()
        .find(|effect| effect.line_id == line && effect.command.kind == AgentCommandKind::Start)
        .unwrap()
        .command
        .text;
    assert!(second.contains("await tools.submit_result("), "{second}");
}

fn status(
    tree: &TreeCoordinator<NativeDatabase>,
    id: &str,
) -> crate::orchestration::protocol::NodeStatus {
    tree.attach(id, None)
        .unwrap()
        .unwrap()
        .roster
        .into_iter()
        .find(|node| node.agent_id == id)
        .unwrap()
        .status
}

fn root_intents(
    tree: &TreeCoordinator<NativeDatabase>,
) -> crate::hosted::sessions::projector::ProductIntents {
    tree.store.product_intents(ID).unwrap()
}

fn mail_to(agent: &str, message: &str) -> MessageAgentRequest {
    MessageAgentRequest {
        agent_id: agent.to_owned(),
        message: message.to_owned(),
        purpose: None,
        in_reply_to: None,
        refresh: None,
    }
}

#[test]
fn an_attachment_carries_each_agents_recorded_usage_their_sum_and_last_turn() {
    use crate::hosted::cloud::home::wire::AttachmentRead;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let used = |command: &str, turn, input, output, cost| FeedFact::TurnTerminal {
        turn_id: turn,
        command_id: CommandId::new(command).unwrap(),
        outcome: completed(),
        closed_exchange: true,
        steering_settled_unapplied: false,
        usage: TurnUsage::new(
            plakous::model::Usage::new(input, output, 0, 0, 0).with_cost_micros(cost),
            2,
            2,
            0,
        )
        .unwrap(),
    };
    send(
        &tree,
        &root,
        2,
        facts(
            ID,
            1,
            vec![
                accepted("first", turn(50)),
                used("first", turn(50), 100, 10, Some(1_500)),
            ],
        ),
        131,
    );
    // The child's line timed its turn; the root's did not.
    let timing = json!({"marks": [{"phase": "admitted", "at_ms": 120},
        {"phase": "tool_started", "at_ms": 125, "detail": "exec_command"},
        {"phase": "turn_ended", "at_ms": 131}], "elided": 0});
    let mut child_facts = facts("c1", 2, vec![used("start", turn(1), 40, 4, None)]);
    if let TreeRequest::Facts(facts) = &mut child_facts {
        facts.timing = Some(serde_json::from_value(timing.clone()).unwrap());
    }
    send(&tree, &child, 2, child_facts, 132);
    let read: AttachmentRead = serde_json::from_value(json!({
        "attachment": 1, "generation": "2", "seq": 1, "id": "1",
    }))
    .unwrap();
    let usage = |node: &str| -> Value {
        let view = serde_json::to_value(tree.wire_attach(node, &read).unwrap().unwrap()).unwrap();
        view["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| serde_json::from_str::<Value>(frame.as_str().unwrap()).unwrap())
            .find(|frame| frame["observation"]["kind"] == "session_usage")
            .unwrap()["observation"]["body"]
            .clone()
    };
    let session = usage(ID);
    let agents: Vec<_> = session["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| {
            (
                agent["agent_id"].as_str().unwrap(),
                agent["usage"]["input_tokens"].as_u64().unwrap(),
                agent["usage"]["cost_micros"].as_u64(),
            )
        })
        .collect();
    assert_eq!(agents, [(ID, 100, Some(1_500)), ("c1", 40, None)]);
    assert!(session["agents"][0].get("last_turn").is_none());
    assert_eq!(session["agents"][1]["last_turn"], timing);
    assert_eq!(
        session["total"],
        json!({"turns": 2, "model_calls": 4, "input_tokens": 140, "cached_input_tokens": 0,
            "output_tokens": 14, "reasoning_tokens": 0, "cache_write_tokens": 0,
            "cost_micros": 1_500, "costed_turns": 1})
    );
    // A child's own attachment covers only its subtree.
    let own = usage("c1");
    assert_eq!(own["agents"].as_array().unwrap().len(), 1);
    assert_eq!(own["total"]["input_tokens"], 40);
    assert_eq!(own["total"]["cost_micros"], Value::Null);
}

/// The root's transcript is sent again only when it moved: a child's work
/// brings the attachment the changed usage, when that is due, and nothing
/// else.
#[test]
fn a_childs_work_does_not_resend_the_roots_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let started = facts(ID, 1, vec![accepted("first", turn(50))]);
    send(&tree, &root, 2, started, 131);
    // One refresh of a client that holds `cursor`: its new cursor and what
    // it was sent.
    let refresh = |cursor: &Value, usage: bool| -> (Value, Vec<String>) {
        let read = serde_json::from_value(json!({
            "attachment": 1, "generation": "2", "seq": 1, "cursor": cursor,
            "turn": turn(50), "usage": usage,
        }));
        let view = encode(tree.wire_attach(ID, &read.unwrap()).unwrap()).unwrap();
        let sent = view["frames"].as_array().unwrap().iter().map(|frame| {
            let frame: Value = serde_json::from_str(frame.as_str().unwrap()).unwrap();
            let kind = frame["observation"]["kind"].as_str();
            kind.or(frame["frame"].as_str()).unwrap().to_owned()
        });
        (view["cursor"].clone(), sent.collect())
    };
    let ended = |command: &str, turn, input| FeedFact::TurnTerminal {
        turn_id: turn,
        command_id: CommandId::new(command).unwrap(),
        outcome: completed(),
        closed_exchange: true,
        steering_settled_unapplied: false,
        usage: TurnUsage::new(plakous::model::Usage::new(input, 4, 0, 0, 0), 1, 1, 0).unwrap(),
    };
    let revision = || tree.topology_view().unwrap().unwrap().revision;
    let (cursor, sent) = refresh(&Value::Null, false);
    assert_eq!(sent[0], "snapshot");
    assert!(sent.contains(&"session_usage".to_owned()));

    let before = revision();
    let work = facts("c1", 2, vec![ended("start", turn(1), 40)]);
    send(&tree, &child, 2, work, 132);
    assert!(revision() > before);
    let (held, sent) = refresh(&cursor, false);
    assert_eq!((&held, sent.len()), (&cursor, 0), "usage is not due yet");
    let (cursor, sent) = refresh(&held, true);
    assert_eq!(sent, ["session_usage"]);
    assert_eq!(refresh(&cursor, true), (cursor.clone(), Vec::new()));

    // A notice among its rows and its own next records both move it.
    let words = TreeRequest::MessageNode {
        target: "c1".to_owned(),
        text: "also the docs".to_owned(),
        sent_at_ms: 1_000,
    };
    send(&tree, "home", 3, words, 140);
    let (cursor, sent) = refresh(&cursor, false);
    assert_eq!(sent[0], "snapshot");
    let took = FeedFact::CommandAccepted {
        command_id: CommandId::new("steer").unwrap(),
        kind: FeedCommandKind::Steer,
        turn_id: Some(turn(50)),
        sequence: 2,
        operation_id: None,
    };
    send(&tree, &root, 3, facts(ID, 2, vec![took]), 141);
    assert_eq!(refresh(&cursor, false).1[0], "snapshot");
}

#[test]
fn a_root_interrupt_cascades_to_every_running_child() {
    use crate::hosted::sessions::TranscriptRow;
    use crate::hosted::sessions::projector::RootInterruptCause;
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    running_child(&tree, dir, 110);
    // The root runs its own turn.
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(
        &tree,
        &root,
        2,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        131,
    );
    assert_eq!(
        send(
            &tree,
            "home",
            3,
            TreeRequest::InterruptRoot {
                turn: turn(50).to_string()
            },
            140
        )
        .settlement,
        Settlement::Applied(json!("accepted"))
    );
    // The root's turn and the child's turn are both interrupted.
    let mut interrupts: Vec<_> = tree
        .alarm(140)
        .unwrap()
        .into_iter()
        .filter_map(
            |delivery| match decode::<LineControl>(&delivery.envelope.body).ok()? {
                LineControl::Interrupt { turn } => Some((delivery.envelope.stream.dst, turn)),
                _ => None,
            },
        )
        .collect();
    interrupts.sort();
    let mut expected = vec![
        (root.clone(), turn(50).to_string()),
        (
            line_object(&line_for_node(ID, "c1").unwrap()),
            turn(1).to_string(),
        ),
    ];
    expected.sort();
    assert_eq!(interrupts, expected);
    drain(&tree, dir, 140);
    // Interrupted, not closed: later mail resumes it.
    assert_eq!(status(&tree, "c1"), NodeStatus::Interrupted);
    let intents = root_intents(&tree);
    assert_eq!(
        intents
            .root_interrupts
            .iter()
            .map(|intent| intent.value.cause)
            .collect::<Vec<_>>(),
        [RootInterruptCause::Operator]
    );
    let notices: Vec<_> = intents
        .notices
        .iter()
        .filter_map(|notice| match &notice.row {
            TranscriptRow::Notice(notice) => Some(notice.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        ["interrupting 1 running child agent; mail resumes it after release"]
    );
}

#[test]
fn interrupt_before_acceptance_waits_for_the_line_before_retasking() {
    let dir = tempfile::tempdir().unwrap();
    let mut tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    tool(&tree, 1, "spawn", spawn());
    drain(&tree, dir.path(), 110);
    for round in 0_u8..2 {
        let start = tree.alarm(120).unwrap().remove(0);
        let effect: CommandEffect = decode(&start.envelope.body).unwrap();
        let child = line_object(&effect.line_id);
        let command = &effect.command.command_id;
        tree.acknowledge(&fake_line(dir.path(), &start, true, false), 120)
            .unwrap();
        let seq = 2 + 3 * i64::from(round);
        tool(
            &tree,
            seq,
            &format!("stop-{round}"),
            stop(StopMode::Interrupt),
        );
        // The Start stays on its way through a restart of the tree.
        drop(tree);
        tree = reopen(dir.path(), 120);
        let retask = || TopologyTool::MessageAgent(mail_to("c1", "retry"));
        let early = tool(&tree, seq + 1, &format!("early-{round}"), retask());
        assert_eq!(refusal(&early), "followup_not_idle", "{early:?}");
        let n = 1 + round * 2;
        let turn = turn(n);
        send(
            &tree,
            &child,
            i64::from(n),
            facts("c1", u64::from(n), vec![accepted(command, turn)]),
            130,
        );
        let interrupt = tree.alarm(130).unwrap().remove(0);
        assert_eq!(
            interrupt.envelope.msg_id,
            format!("interrupt-withdrawn:{}:{command}", effect.line_id)
        );
        tree.acknowledge(&fake_line(dir.path(), &interrupt, true, false), 130)
            .unwrap();
        let outcome = FeedTurnOutcome::Cancelled {
            cause: plakous::sessions::feed::FeedCancelCause::Requested,
        };
        send(
            &tree,
            &child,
            i64::from(n + 1),
            facts("c1", u64::from(n + 1), vec![ended(command, turn, outcome)]),
            140,
        );
        let retry = tool(&tree, seq + 2, &format!("retry-{round}"), retask());
        assert!(
            matches!(&retry, Settlement::Applied(body) if body["result"]["disposition"] == "started"),
            "{retry:?}"
        );
    }
}

#[test]
fn parent_mail_steers_a_running_child_and_retasks_a_finished_one() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    // Mail from the parent to its running child defaults to urgent and
    // steers the child's turn.
    let steered = tool(
        &tree,
        2,
        "steer",
        TopologyTool::MessageAgent(mail_to("c1", "use the fixture")),
    );
    assert!(
        matches!(&steered, Settlement::Applied(body) if body["result"]["disposition"] == "steered"),
        "{steered:?}"
    );
    let steer = effects(&tree, 130)
        .into_iter()
        .find(|effect| effect.command.kind == AgentCommandKind::Wake)
        .expect("the urgent mail is staged as a steer");
    assert!(
        steer.command.text.contains("use the fixture"),
        "{}",
        steer.command.text
    );
    drain(&tree, dir, 130);
    // A second message to the still-running child steers it again; it
    // never opens another attempt.
    let followup = mail_to("c1", "now check the docs");
    let busy = tool(
        &tree,
        3,
        "busy",
        TopologyTool::MessageAgent(mail_to("c1", "and the tests")),
    );
    assert!(
        matches!(&busy, Settlement::Applied(body) if body["result"]["disposition"] == "steered"),
        "{busy:?}"
    );
    drain(&tree, dir, 130);
    // The child's turn fails, so it is finished.
    let attempt = |tree: &TreeCoordinator<NativeDatabase>| {
        tree.store
            .update_with(|_, rows| Ok(rows.attempt("c1").unwrap().attempt_id.to_string()))
            .unwrap()
    };
    let first = attempt(&tree);
    let command = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .find(|command| command.kind == AgentCommandKind::Start)
                .unwrap()
                .command_id
                .clone())
        })
        .unwrap();
    send(
        &tree,
        &child,
        2,
        facts(
            "c1",
            2,
            vec![ended(&command, turn(1), FeedTurnOutcome::Refused)],
        ),
        140,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Failed);
    // A followup to the finished child opens its next attempt and starts it
    // with the new assignment.
    let started = tool(&tree, 4, "followup", TopologyTool::MessageAgent(followup));
    assert!(
        matches!(&started, Settlement::Applied(body) if body["result"]["disposition"] == "started"),
        "{started:?}"
    );
    let second = attempt(&tree);
    assert_ne!(first, second);
    assert_eq!(status(&tree, "c1"), NodeStatus::Pending);
    let effect = effects(&tree, 150)
        .into_iter()
        .find(|effect| effect.command.kind == AgentCommandKind::Followup)
        .expect("the followup starts a turn");
    assert_eq!(
        effect.command.attempt_id.as_ref().map(ToString::to_string),
        Some(second)
    );
    assert!(
        effect.command.text.contains("now check the docs")
            && effect.command.text.contains("Prompt: review this")
            && !effect.command.text.contains("Turn token"),
        "{}",
        effect.command.text
    );
    // The child's line still serves the first attempt until it accepts the
    // follow-up, so that is what the effect expects.
    let delivery = tree
        .alarm(150)
        .unwrap()
        .into_iter()
        .find(|delivery| {
            decode::<CommandEffect>(&delivery.envelope.body)
                .is_ok_and(|effect| effect.command.kind == AgentCommandKind::Followup)
        })
        .unwrap();
    assert_eq!(
        delivery
            .envelope
            .expect
            .attempt
            .as_ref()
            .map(ToString::to_string),
        Some(first)
    );
    // A follow-up its line fences is the only command that would run the
    // new attempt, so the child settles rather than staying pending.
    tree.acknowledge(&fake_line(dir, &delivery, false, false), 150)
        .unwrap();
    assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
}

/// Delivers a tree effect to its real Line object, stored beside the tree.
fn real_line(dir: &Path, delivery: &TreeDelivery, now: i64) -> Receipt {
    let frame = &delivery.envelope;
    let db = sql(&dir.join(format!("real-{}.sqlite", frame.stream.dst)));
    db.transaction(|tx| {
        let object = crate::hosted::cloud::line::admit(tx, frame.stream.dst.clone(), now)?;
        match crate::hosted::cloud::line::receive(&object.bind(tx)?, frame, delivery.ack, now)? {
            Delivery::Receipt(receipt) => Ok::<_, Error>(receipt),
            reply => panic!("unexpected line reply {reply:?}"),
        }
    })
    .unwrap()
}

/// The attempt a real Line object serves.
fn real_line_attempt(dir: &Path, line: &str) -> Option<String> {
    let db = sql(&dir.join(format!("real-{line}.sqlite")));
    db.transaction(|tx| {
        let object = crate::hosted::cloud::line::admit(tx, line.to_owned(), 0)?;
        Ok::<_, Error>(
            crate::hosted::cloud::line::state(&object.bind(tx)?)?
                .and_then(|state| state.attempt)
                .map(|attempt| attempt.to_string()),
        )
    })
    .unwrap()
}

/// Delivers every due effect to real Line objects until none is due, and
/// returns each delivered effect's settlement.
fn real_drain(
    tree: &TreeCoordinator<NativeDatabase>,
    dir: &Path,
    now: i64,
) -> Vec<(Value, Settlement)> {
    let mut settled = Vec::new();
    for _ in 0..8 {
        let due = tree.alarm(now).unwrap();
        if due.is_empty() {
            return settled;
        }
        for delivery in due {
            let receipt = real_line(dir, &delivery, now);
            settled.push((delivery.envelope.body.clone(), receipt.settlement.clone()));
            tree.acknowledge(&receipt, now).unwrap();
        }
    }
    panic!("effects kept coming due");
}

#[test]
fn a_fenced_root_wake_restages_under_a_fresh_id() {
    use crate::orchestration::protocol::MessagePurpose;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    // The child asks the idle root a question, m1, which wakes it.
    let mut question = mail_to(ID, "which fixture?");
    question.purpose = Some(MessagePurpose::Question);
    send(
        &tree,
        &child,
        2,
        TreeRequest::Topology(TopologyCall {
            call: "ask".into(),
            attempt: Some(crate::orchestration::protocol::AttemptId::new("c1", 1)),
            tool: TopologyTool::MessageAgent(question),
            nested: false,
        }),
        120,
    );
    let wake = |tree: &TreeCoordinator<NativeDatabase>, now| {
        tree.alarm(now).unwrap().into_iter().find(|delivery| {
            decode::<CommandEffect>(&delivery.envelope.body)
                .is_ok_and(|effect| effect.command.command_id.starts_with("host-wake:"))
        })
    };
    let first = wake(&tree, 120).expect("the idle root is woken");
    let first_id = decode::<CommandEffect>(&first.envelope.body)
        .unwrap()
        .command
        .command_id;
    // The root's line fences it, as while its last turn still settled.
    tree.acknowledge(&fake_line(dir, &first, false, false), 120)
        .unwrap();
    assert!(wake(&tree, 121).is_none());
    // The root's next facts restage the wake for the same unread mail.
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(&tree, &root, 2, facts(ID, 1, vec![]), 122);
    let second = wake(&tree, 122).expect("the fenced wake is restaged");
    let effect: CommandEffect = decode(&second.envelope.body).unwrap();
    assert_eq!(effect.command.command_id, format!("{first_id}:1"));
    assert_eq!(effect.command.message_ids, ["m1"]);
    assert!(
        effect.command.text.contains("which fixture?"),
        "{}",
        effect.command.text
    );
    assert!(second.envelope.expect.line_head.is_none());
    // Once it runs, m1 is read and no further wake follows.
    drain(&tree, dir, 122);
    send(
        &tree,
        &root,
        3,
        facts(ID, 2, vec![accepted(&effect.command.command_id, turn(60))]),
        123,
    );
    tree.store
        .update_with(|_, rows| {
            assert_eq!(rows.hosted_mail_ids(ID), [] as [String; 0]);
            Ok(())
        })
        .unwrap();
    assert!(wake(&tree, 124).is_none());
}

#[test]
fn a_queued_root_followup_leaves_child_mail_for_the_running_turn() {
    use crate::orchestration::protocol::MessagePurpose;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    // The root runs its own turn.
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(
        &tree,
        &root,
        2,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        131,
    );
    // The child asks the running root a question, m1.
    let mut question = mail_to(ID, "which fixture?");
    question.purpose = Some(MessagePurpose::Question);
    send(
        &tree,
        &child,
        2,
        TreeRequest::Topology(TopologyCall {
            call: "ask".into(),
            attempt: Some(crate::orchestration::protocol::AttemptId::new("c1", 1)),
            tool: TopologyTool::MessageAgent(question),
            nested: false,
        }),
        132,
    );
    // The operator queues a follow-up behind the running turn.
    let queued = TreeRequest::Submit {
        submission: Submission {
            command_id: "queued".to_owned(),
            kind: SubmissionKind::RootStart,
            queue_item_id: "queued".to_owned(),
            queue_item_revision: 1,
            target_turn_id: Some(turn(50).to_string()),
            canonical_command: "then tidy up".to_owned(),
            submitted_at_ms: 12,
        },
    };
    assert_eq!(
        send(&tree, "home", 3, queued, 133).settlement,
        Settlement::Applied(json!("queued"))
    );
    let effect = effects(&tree, 133)
        .into_iter()
        .find(|effect| effect.command.command_id == "queued")
        .expect("the follow-up is staged");
    assert_eq!(effect.command.text, "then tidy up");
    assert_eq!(effect.command.message_ids, [] as [String; 0]);
    drain(&tree, dir, 133);
    // The running root still reads m1 through wait_agents.
    let waited = tool(
        &tree,
        3,
        "wait",
        TopologyTool::WaitAgents(WaitAgentsRequest {
            agent_ids: Some(vec!["c1".to_owned()]),
            timeout_ms: Some(1_000),
        }),
    );
    let Settlement::Applied(body) = &waited else {
        panic!("{waited:?}");
    };
    let read: Vec<_> = body["result"]["mail"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|mail| mail["message_id"].clone())
        .collect();
    assert_eq!(read, [json!("m1")], "{body}");
}

#[test]
fn a_followup_to_a_finished_child_runs_on_its_real_line() {
    use crate::orchestration::protocol::{AttemptId, NodeStatus};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    real_drain(&tree, dir, 110);
    tool(&tree, 1, "spawn", spawn());
    real_drain(&tree, dir, 110);
    let child = line_object(&line_for_node(ID, "c1").unwrap());
    assert_eq!(real_line_attempt(dir, &child).as_deref(), Some("c1-a1"));
    let start = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .find(|command| command.kind == AgentCommandKind::Start)
                .unwrap()
                .command_id
                .clone())
        })
        .unwrap();
    // The first attempt runs and fails, so the child is finished.
    send(
        &tree,
        &child,
        1,
        facts("c1", 1, vec![accepted(&start, turn(1))]),
        120,
    );
    send(
        &tree,
        &child,
        2,
        facts(
            "c1",
            2,
            vec![ended(&start, turn(1), FeedTurnOutcome::Refused)],
        ),
        121,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Failed);

    let followup = mail_to("c1", "now check the docs");
    let started = tool(&tree, 2, "followup", TopologyTool::MessageAgent(followup));
    assert!(
        matches!(&started, Settlement::Applied(body) if body["result"]["disposition"] == "started"),
        "{started:?}"
    );
    // The child's own line accepts the follow-up and serves attempt 2.
    let delivered = real_drain(&tree, dir, 130);
    let (_, settlement) = delivered
        .iter()
        .find(|(body, _)| {
            decode::<CommandEffect>(body)
                .is_ok_and(|effect| effect.command.kind == AgentCommandKind::Followup)
        })
        .expect("the follow-up is delivered");
    assert_eq!(
        *settlement,
        Settlement::Applied(serde_json::to_value(ControlReply::Accepted).unwrap())
    );
    assert_eq!(real_line_attempt(dir, &child).as_deref(), Some("c1-a2"));
    assert_eq!(status(&tree, "c1"), NodeStatus::Pending);

    // Attempt 2 runs, submits under its turn token, and settles.
    let command = "followup:c1-a2";
    send(
        &tree,
        &child,
        3,
        facts("c1", 3, vec![accepted(command, turn(2))]),
        140,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Running);
    let submitted = send(
        &tree,
        &child,
        4,
        TreeRequest::Topology(TopologyCall {
            call: "submit".into(),
            attempt: Some(AttemptId::new("c1", 2)),
            tool: TopologyTool::SubmitResult(crate::orchestration::protocol::SubmitResultRequest {
                output: json!({}),
            }),
            nested: false,
        }),
        141,
    )
    .settlement;
    assert!(
        matches!(&submitted, Settlement::Applied(body) if body["result"]["attempt"] == "submitted"),
        "{submitted:?}"
    );
    send(
        &tree,
        &child,
        5,
        facts("c1", 4, vec![ended(command, turn(2), completed())]),
        142,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    let attempt = tree
        .store
        .update_with(|_, rows| Ok(rows.attempt("c1").unwrap().clone()))
        .unwrap();
    assert_eq!(
        (
            attempt.attempt_id.to_string(),
            attempt.output_json.as_deref()
        ),
        ("c1-a2".to_owned(), Some("{}"))
    );
}

#[test]
fn a_child_without_submit_gets_two_corrective_rounds_then_wakes_the_idle_root() {
    use crate::orchestration::protocol::{AttemptStatus, MessagePurpose, NodeStatus};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    let mut seq = 1;
    let mut child_send = |request: TreeRequest, now| {
        seq += 1;
        send(&tree, &child, seq, request, now).settlement
    };
    // Deferred chatter to the idle root does not wake it.
    let mut finding = mail_to(ID, "halfway there");
    finding.purpose = Some(MessagePurpose::Finding);
    child_send(
        TreeRequest::Topology(TopologyCall {
            call: "finding".into(),
            attempt: Some(crate::orchestration::protocol::AttemptId::new("c1", 1)),
            tool: TopologyTool::MessageAgent(finding),
            nested: false,
        }),
        125,
    );
    let wakes = |tree: &TreeCoordinator<NativeDatabase>| {
        tree.store
            .update_with(|_, rows| {
                Ok(rows
                    .commands()
                    .values()
                    .filter(|command| command.command_id.starts_with("host-wake:"))
                    .count())
            })
            .unwrap()
    };
    assert_eq!(wakes(&tree), 0);
    let mut command = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .find(|command| command.kind == AgentCommandKind::Start)
                .unwrap()
                .command_id
                .clone())
        })
        .unwrap();
    // Two completions without submit_result each earn a corrective turn.
    for round in 1..=2_u8 {
        child_send(
            facts(
                "c1",
                u64::from(round) * 2,
                vec![ended(&command, turn(round), completed())],
            ),
            130,
        );
        assert_eq!(status(&tree, "c1"), NodeStatus::Running);
        let corrective = effects(&tree, 130)
            .into_iter()
            .find(|effect| {
                effect.command.kind == AgentCommandKind::Corrective
                    && effect.command.command_id != command
            })
            .expect("a corrective round is staged");
        assert!(
            corrective
                .command
                .command_id
                .ends_with(&format!(":{round}"))
                && corrective.command.text.contains("submit_result"),
            "{corrective:?}"
        );
        drain(&tree, dir, 130);
        command = corrective.command.command_id;
        child_send(
            facts(
                "c1",
                u64::from(round) * 2 + 1,
                vec![accepted(&command, turn(round + 1))],
            ),
            131,
        );
    }
    assert_eq!(wakes(&tree), 0);
    // The third completion fails the attempt, and its result wakes the
    // idle root once, carrying every unread message.
    child_send(
        facts("c1", 6, vec![ended(&command, turn(3), completed())]),
        140,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Failed);
    let attempt = tree
        .store
        .update_with(|_, rows| Ok(rows.attempt("c1").unwrap().status))
        .unwrap();
    assert_eq!(attempt, AttemptStatus::CompletedWithoutSubmission);
    let wake = effects(&tree, 140)
        .into_iter()
        .find(|effect| effect.command.command_id.starts_with("host-wake:"))
        .expect("the idle root is woken");
    assert_eq!(
        wake.root.as_ref().map(|root| root.kind),
        Some(SubmissionKind::HostWake)
    );
    assert!(
        wake.command.text.starts_with(topology::WAKE_PROMPT)
            && wake.command.text.contains("halfway there")
            && wake.command.text.contains("purpose=\"result\""),
        "{}",
        wake.command.text
    );
    assert_eq!(wake.command.message_ids.len(), 2);
    // A replayed batch stages no second wake while the first is unresolved.
    child_send(
        facts("c1", 6, vec![ended(&command, turn(3), completed())]),
        141,
    );
    assert_eq!(wakes(&tree), 1);
}

#[test]
fn a_recovered_root_line_takes_submissions_again() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = line_for_node(ID, ID).unwrap();
    let root = line_object(&line);
    send(
        &tree,
        &root,
        1,
        TreeRequest::LineRefused {
            line: line.clone(),
            reason: "configure refused".to_owned(),
        },
        20,
    );
    assert_eq!(status(&tree, ID), NodeStatus::RecoveryRequired);
    let refused = send(&tree, "home", 2, root_submission("first", "go"), 21).settlement;
    assert!(
        matches!(&refused, Settlement::Applied(body) if body["code"] == "recipient_recovery_required"),
        "{refused:?}"
    );
    // Another line cannot recover this one.
    let other = line_for_node(ID, "c9").unwrap();
    let denied = send(
        &tree,
        &root,
        2,
        TreeRequest::LineRecovered {
            line: other,
            attempt: None,
        },
        22,
    )
    .settlement;
    assert!(
        matches!(&denied, Settlement::Applied(body) if body["code"] == "grant_denied"),
        "{denied:?}"
    );
    recovered(&tree, &root, 3, ID, None, 23);
    assert_eq!(status(&tree, ID), NodeStatus::Running);
    assert_eq!(
        send(&tree, "home", 3, root_submission("second", "go"), 24).settlement,
        Settlement::Applied(json!("second"))
    );
}

#[test]
fn a_root_line_refused_after_accepting_a_turn_settles_it_and_can_be_deleted() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    send(&tree, "home", 2, root_submission("first", "go"), 11);
    // The line accepted the turn before its configure was refused.
    drain(&tree, dir, 11);
    assert!(
        !tree.close_for_delete(12, &[]).unwrap(),
        "the accepted turn is open"
    );
    let line = line_for_node(ID, ID).unwrap();
    let refuse = |tree: &TreeCoordinator<NativeDatabase>, now| {
        send(
            tree,
            &line_object(&line),
            1,
            TreeRequest::LineRefused {
                line: line.clone(),
                reason: "model is not a reviewed xAI API model".to_owned(),
            },
            now,
        )
        .settlement
    };
    let refused = refuse(&tree, 20);
    assert!(
        matches!(&refused, Settlement::Applied(body) if body["kind"] != "refused"),
        "{refused:?}"
    );
    assert_eq!(status(&tree, ID), NodeStatus::RecoveryRequired);
    // The line resends the same message when its reply was lost, also to a
    // reopened tree: the recorded settlement answers it and posts nothing.
    drop(tree);
    let tree = reopen(dir, 20);
    assert_eq!(refuse(&tree, 20), refused);
    let notices = root_intents(&tree).notices;
    let posted = notices
        .iter()
        .filter(|notice| {
            serde_json::to_string(&notice.row)
                .unwrap()
                .contains("prompt was not admitted: model is not a reviewed xAI API model")
        })
        .count();
    assert_eq!(posted, 1, "{notices:?}");
    // The operator can fork the refused session.
    assert!(
        tree.fork_source().unwrap().is_some(),
        "the refused root is forkable"
    );
    assert!(
        tree.close_for_delete(21, &[]).unwrap(),
        "the session is not busy"
    );
}

/// A root prompt its line holds through an outage shows one waiting notice,
/// however often the line reports it, which says the latest reason; the
/// notice goes once the prompt starts, and a withdrawal replaces it and leaves
/// the session deletable.
#[test]
fn a_waiting_root_prompt_shows_one_notice_until_it_starts_or_is_withdrawn() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = line_for_node(ID, ID).unwrap();
    let src = line_object(&line);
    let rows = |tree: &TreeCoordinator<NativeDatabase>, text: &str| {
        root_intents(tree)
            .notices
            .into_iter()
            .filter(|notice| serde_json::to_string(&notice.row).unwrap().contains(text))
            .count()
    };
    // As a line stored it before it named a sign-in.
    let deferred = |command: &str| {
        let stored = json!({"kind": "line_deferred", "line": line, "command": command,
            "reason": "credential gateway unreachable"});
        let request: TreeRequest = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(encode(&request).unwrap(), stored);
        request
    };
    let waiting = "prompt has not started: credential gateway unreachable";

    let first = "00000000-0000-4000-8000-0000000000d1";
    send(&tree, "home", 2, root_submission(first, "go"), 11);
    drain(&tree, dir, 11);
    let before = tree.attach(ID, None).unwrap().unwrap().sequence;
    for seq in 1..=3 {
        let reply = send(&tree, &src, seq, deferred(first), 12).settlement;
        assert_eq!(reply, Settlement::Applied(json!("accepted")));
    }
    assert_eq!(rows(&tree, waiting), 1);
    // Attachments re-read the transcript once: the notice moved the cursor
    // they read at, and a repeated report posts nothing.
    let posted = tree
        .attach(ID, Some(before))
        .unwrap()
        .expect("the notice moved no cursor");
    assert_eq!(posted.sequence, before + 1);
    // The gateway is back, and says what else is missing.
    let signed_out = TreeRequest::LineDeferred {
        line: line.clone(),
        command: first.to_owned(),
        reason: "claude/work needs a sign-in".to_owned(),
        login: Some(AccountTarget::from_account("claude/work")),
    };
    for (seq, report, reason, remedy) in [
        (
            4,
            signed_out,
            "claude/work needs a sign-in",
            json!({"code": "login", "account": "claude/work"}),
        ),
        (
            5,
            deferred(first),
            "credential gateway unreachable",
            json!(null),
        ),
    ] {
        send(&tree, &src, seq, report, 12 + i64::from(seq == 5));
        let notices = root_intents(&tree).notices;
        let [notice] = &notices[..] else {
            panic!("{notices:?}");
        };
        let row = serde_json::to_value(&notice.row).unwrap();
        assert!(row["text"].as_str().unwrap().contains(reason), "{row}");
        assert_eq!(row["remedy"], remedy);
    }
    // The line starts the prompt once the gateway is back.
    let started = facts(
        ID,
        1,
        vec![accepted(first, turn(1)), ended(first, turn(1), completed())],
    );
    send(&tree, &src, 6, started, 13);
    assert_eq!(rows(&tree, waiting), 0, "the started prompt still waits");

    let second = "00000000-0000-4000-8000-0000000000d2";
    send(&tree, "home", 3, root_submission(second, "again"), 14);
    drain(&tree, dir, 14);
    send(&tree, &src, 7, deferred(second), 15);
    assert_eq!(rows(&tree, waiting), 1);
    assert!(
        !tree.close_for_delete(15, &[]).unwrap(),
        "the prompt is open"
    );
    let withdrawn = TreeRequest::QueueWithdrawn {
        line: line.clone(),
        command: second.to_owned(),
    };
    send(&tree, &src, 8, withdrawn, 16);
    assert_eq!(rows(&tree, waiting), 0);
    assert_eq!(rows(&tree, "prompt was withdrawn before it started"), 1);
    assert!(
        tree.close_for_delete(17, &[]).unwrap(),
        "the session is busy"
    );
}

/// The line can tell that a prompt waits before its receipt arrives, which may
/// still give the prompt up: the notice goes then too.
#[test]
fn a_waiting_notice_goes_with_a_prompt_that_its_receipt_gives_up() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = line_for_node(ID, ID).unwrap();
    let prompt = "00000000-0000-4000-8000-0000000000d1";
    send(&tree, "home", 2, root_submission(prompt, "go"), 11);
    let mut submitted = tree.alarm(11).unwrap().into_iter();
    let submitted = submitted
        .find(|delivery| decode::<CommandEffect>(&delivery.envelope.body).is_ok())
        .unwrap();
    let mut receipt = fake_line(dir, &submitted, true, false);
    receipt.settlement = Settlement::Applied(json!("outcome_unknown"));
    let waits = TreeRequest::LineDeferred {
        line: line.clone(),
        command: prompt.to_owned(),
        reason: "gateway unreachable".to_owned(),
        login: None,
    };
    send(&tree, &line_object(&line), 1, waits, 12);
    let waiting = || {
        let notices = root_intents(&tree).notices.into_iter();
        notices
            .filter(|notice| notice.notice_id.starts_with("prompt-waiting:"))
            .count()
    };
    assert_eq!(waiting(), 1);
    tree.acknowledge(&receipt, 20).unwrap();
    assert_eq!(waiting(), 0);
}

/// A changed reason reaches a device that is attached, one that comes back with
/// what it holds and a new one, and the notice keeps the id that the host from
/// before gave it. An unchanged one is not sent again.
#[test]
fn a_changed_reason_reaches_every_device_under_the_same_notice() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = line_for_node(ID, ID).unwrap();
    let prompt = "00000000-0000-4000-8000-0000000000d1";
    send(&tree, "home", 2, root_submission(prompt, "go"), 11);
    drain(&tree, dir, 11);
    let waits = |seq: i64, reason: &str| {
        let waits = TreeRequest::LineDeferred {
            line: line.clone(),
            command: prompt.to_owned(),
            reason: reason.to_owned(),
            login: None,
        };
        send(&tree, &line_object(&line), seq, waits, 11 + seq);
    };
    // The cursor and revision a device then holds, and the reason it was sent.
    let read = |read: Value| {
        let mut request = json!({"attachment": 1, "generation": "2", "seq": 1});
        let fields = read.as_object().unwrap().clone();
        request.as_object_mut().unwrap().extend(fields);
        let request = serde_json::from_value(request).unwrap();
        let view = serde_json::to_value(tree.wire_attach(ID, &request).unwrap().unwrap()).unwrap();
        let frames = view["frames"].as_array().unwrap().iter();
        let frames = frames.map(|frame| serde_json::from_str(frame.as_str().unwrap()).unwrap());
        let snapshot = frames
            .into_iter()
            .find(|frame: &Value| frame["items"].is_array());
        let reason = snapshot.as_ref().map(|snapshot| {
            let rows = snapshot["items"].as_array().unwrap().iter();
            let mut texts = rows.filter_map(|item| item["row"]["text"].as_str());
            let text = texts.find(|text| text.starts_with("prompt has not started"));
            let reason = text
                .unwrap()
                .strip_prefix("prompt has not started: ")
                .unwrap();
            reason.split('.').next().unwrap().to_owned()
        });
        let revision = snapshot.map(|snapshot| snapshot["revision"].clone());
        (view["cursor"].clone(), revision, reason)
    };
    waits(1, "reason 0");
    let (mut cursor, mut held, reason) = read(json!({}));
    assert_eq!(reason.unwrap(), "reason 0");
    for (seq, nth) in (2..).zip([1, 0]) {
        let reason = Some(format!("reason {nth}"));
        assert_eq!(read(json!({"cursor": cursor})).2, None, "nothing changed");
        waits(seq, &format!("reason {nth}"));
        let ids = root_intents(&tree).notices.into_iter();
        let ids: Vec<_> = ids.map(|notice| notice.notice_id).collect();
        assert_eq!(ids, [format!("prompt-waiting:{prompt}")]);

        let back = json!({"cursor": cursor, "retained": held, "id": "1"});
        assert_eq!(read(back).2, reason, "one that comes back");
        assert_eq!(read(json!({"id": "1"})).2, reason, "a new one");
        let (now, revision, sent) = read(json!({"cursor": cursor}));
        assert_eq!(sent, reason, "the attached one");
        (cursor, held) = (now, revision);
    }
}

/// A line's notices reach its session as warnings once each per message:
/// a redelivered page posts nothing again, and another message with the
/// same text, such as a second compaction failing alike, posts its own.
#[test]
fn a_lines_notices_post_one_session_warning_each_per_message() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let src = line_object(&line_for_node(ID, ID).unwrap());
    let notices = |tree: &TreeCoordinator<NativeDatabase>| {
        root_intents(tree)
            .notices
            .into_iter()
            .map(|notice| serde_json::to_value(&notice.row).unwrap())
            .filter(|row| row.to_string().contains("skill not listed"))
            .collect::<Vec<_>>()
    };
    let page = |texts: &[&str]| {
        TreeRequest::Facts(LineFacts {
            records: Vec::new(),
            reads: Vec::new(),
            cell_answers: Vec::new(),
            nested_calls: Vec::new(),
            presentation: None,
            timing: None,
            notices: texts.iter().map(|text| (*text).to_owned()).collect(),
            resends: false,
        })
    };
    let broken = "skill not listed: skill /w/.agents/skills/broken front matter is not closed";
    let empty = "skill not listed: skill /w/.agents/skills/empty has no description";
    for _ in 0..2 {
        let reply = send(&tree, &src, 1, page(&[broken, empty, broken]), 11).settlement;
        assert_eq!(reply, Settlement::Applied(json!("accepted")));
    }
    assert_eq!(notices(&tree).len(), 2);
    send(&tree, &src, 2, page(&[broken]), 12);
    let posted = notices(&tree);
    assert_eq!(posted.len(), 3, "{posted:?}");
    for (row, text) in posted.iter().zip([broken, empty, broken]) {
        assert_eq!(row["text"], text, "{row}");
        assert_eq!(row["tone"], "warning", "{row}");
        assert_eq!(row["scope"], "session", "{row}");
    }
}

/// A page of a line that carries only `notices`.
fn notices_page(notices: &[&str]) -> TreeRequest {
    let TreeRequest::Facts(mut page) = facts("c1", 1, Vec::new()) else {
        unreachable!();
    };
    page.records.clear();
    page.notices = notices.iter().map(|text| (*text).to_owned()).collect();
    TreeRequest::Facts(page)
}

/// Sends `page` as the first of `line`, and returns whether the tree leaves it
/// to be sent again.
fn sent_early(
    tree: &TreeCoordinator<NativeDatabase>,
    line: &str,
    page: &TreeRequest,
    now: i64,
) -> bool {
    let stream = Stream {
        src: line.to_owned(),
        dst: format!("tree:{ID}"),
    };
    let page = Envelope {
        proto: 1,
        stream: stream.clone(),
        seq: 1,
        msg_id: format!("{line}:1"),
        expect: Expectations::default(),
        body: encode(page).unwrap(),
    };
    tree.deliver(&stream, &[page], 0, now).is_err()
}

/// The texts of c1's transcript.
fn child_texts(tree: &TreeCoordinator<NativeDatabase>) -> Vec<String> {
    let rows = tree.attach("c1", None).unwrap().unwrap().transcript;
    rows.into_iter()
        .map(|row| serde_json::to_value(row).unwrap()["text"].to_string())
        .collect()
}

/// A child stopped before the tree has the answer to its creation still shows
/// what its line warned of meanwhile. A refused creation holds no page up.
#[test]
fn a_childs_warning_waits_for_the_answer_to_its_creation() {
    use crate::orchestration::protocol::NodeStatus;

    let page = notices_page(&["skill not listed: broken"]);
    for mode in [None, Some(StopMode::Interrupt), Some(StopMode::Close)] {
        for created in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            let tree = reopen(dir, 10);
            create(&tree, None);
            drain(&tree, dir, 10);
            tool(&tree, 1, "spawn", spawn());
            let line = line_object(&line_for_node(ID, "c1").unwrap());
            let creation = tree.alarm(110).unwrap().remove(0);
            if let Some(mode) = mode {
                tool(&tree, 2, "stop", stop(mode));
                assert_ne!(status(&tree, "c1"), NodeStatus::Pending);
            }
            assert!(sent_early(&tree, &line, &page, 111), "{mode:?}");
            drop(tree);
            let tree = reopen(dir, 112);
            assert!(sent_early(&tree, &line, &page, 113), "{mode:?}");

            let answer = fake_line(dir, &creation, created, false);
            tree.acknowledge(&answer, 114).unwrap();
            for now in [115, 116] {
                assert!(!sent_early(&tree, &line, &page, now), "{mode:?} {created}");
            }
            let shown: &[&str] = if created {
                &["\"skill not listed: broken\""]
            } else {
                &[]
            };
            assert_eq!(child_texts(&tree), shown, "{mode:?} {created}");
        }
    }
}

/// A sub-agent's line warns of the skills it left out before its first
/// record, and of a compaction that failed during a turn. Each warning is in
/// the sub-agent's own transcript once, where it happened, and what the line
/// sends after it arrives.
#[test]
fn a_childs_notices_are_in_its_own_transcript_where_they_happened() {
    use crate::hosted::cloud::home::wire::AgentRead;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    tool(&tree, 1, "spawn", spawn());
    let line = line_object(&line_for_node(ID, "c1").unwrap());
    let transcript = |tree: &TreeCoordinator<NativeDatabase>| {
        let rows = tree.attach("c1", None).unwrap().unwrap().transcript;
        rows.into_iter()
            .map(|row| {
                let row = serde_json::to_value(row).unwrap();
                format!(
                    "{}: {}",
                    row["tone"].as_str().unwrap_or("said"),
                    row["text"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
    };
    let accept = |tree: &TreeCoordinator<NativeDatabase>, seq, page: TreeRequest, now| {
        let reply = send(tree, &line, seq, page, now).settlement;
        assert_eq!(reply, Settlement::Applied(json!("accepted")));
    };

    let (broken, empty) = ("skill not listed: broken", "skill not listed: empty");
    let skills = notices_page(&[broken, empty, broken]);
    // The line can warn before the tree knows that it was created.
    assert!(sent_early(&tree, &line, &skills, 105));
    drain(&tree, dir, 110);
    accept(&tree, 1, skills.clone(), 121);
    let warned = [
        "warning: skill not listed: broken",
        "warning: skill not listed: empty",
    ];
    assert_eq!(transcript(&tree), warned);
    accept(&tree, 1, skills, 122);
    assert_eq!(transcript(&tree), warned, "the page came again");

    // The line's records follow, and its turn starts.
    let start = tree.alarm(130).unwrap().remove(0);
    let effect: CommandEffect = decode(&start.envelope.body).unwrap();
    tree.acknowledge(&fake_line(dir, &start, true, false), 130)
        .unwrap();
    let command = effect.command.command_id;
    send(
        &tree,
        &line,
        2,
        facts("c1", 1, vec![accepted(&command, turn(1))]),
        131,
    );

    // A client that has the transcript open is sent the next warning.
    let read = |mark: Value| -> AgentRead {
        serde_json::from_value(json!({"attachment": 1, "generation": "1", "seq": 4, "mark": mark}))
            .unwrap()
    };
    let shown = serde_json::to_value(tree.wire_agent("c1", &read(json!(null))).unwrap()).unwrap();
    let failed = "compaction failed: no summary";
    accept(&tree, 3, notices_page(&[failed]), 132);
    let next = tree.wire_agent("c1", &read(shown["mark"].clone())).unwrap();
    let next = serde_json::to_value(next).unwrap();
    assert!(next["frames"].to_string().contains(failed), "{next}");

    // The turn ends after it, in a tree that was opened again.
    drop(tree);
    let tree = reopen(dir, 140);
    accept(&tree, 3, notices_page(&[failed]), 141);
    send(
        &tree,
        &line,
        4,
        says_and_ends("c1", 2, &command, turn(1), "all done"),
        142,
    );
    let failed = format!("warning: {failed}");
    assert_eq!(
        transcript(&tree),
        [warned[0], warned[1], &failed, "said: all done"]
    );
    // Only the sub-agent was warned.
    assert_eq!(root_intents(&tree).notices.len(), 0);
}

/// A line whose feed the tree refused in mid-turn leaves no open turn and no
/// row of its feed. Its warnings stay in order, those before the refusal too,
/// also a long one that the store keeps in chunks.
#[test]
fn a_child_refused_in_mid_turn_keeps_its_warnings() {
    use crate::hosted::cloud::home::wire::AgentRead;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let line = running_child(&tree, dir, 110);
    let long = format!("compaction failed: {}", "long ".repeat(10_000));
    let texts = ["skill not listed: broken", &long, "compaction failed: late"];
    let accept = |tree: &TreeCoordinator<NativeDatabase>, seq, text: &str, now| {
        let reply = send(tree, &line, seq, notices_page(&[text]), now).settlement;
        assert_eq!(reply, Settlement::Applied(json!("accepted")));
    };
    accept(&tree, 2, texts[0], 111);
    accept(&tree, 3, texts[1], 112);
    let warned = child_texts(&tree);
    let read = |mark: Value| -> AgentRead {
        serde_json::from_value(json!({"attachment": 1, "generation": "1", "seq": 4, "mark": mark}))
            .unwrap()
    };
    let shown = serde_json::to_value(tree.wire_agent("c1", &read(json!(null))).unwrap()).unwrap();

    let gap = facts("c1", 3, vec![ended("start", turn(1), completed())]);
    let Settlement::Applied(refused) = send(&tree, &line, 4, gap, 113).settlement else {
        panic!("the page was not applied");
    };
    assert!(refused.to_string().contains("noncontiguous"), "{refused}");
    let next = tree.wire_agent("c1", &read(shown["mark"].clone())).unwrap();
    let next = serde_json::to_value(next).unwrap();
    assert_ne!(next["mark"], shown["mark"], "an open view is not told");
    drop(tree);
    let tree = reopen(dir, 120);
    accept(&tree, 2, texts[0], 121);
    accept(&tree, 5, texts[2], 122);
    assert_eq!(child_texts(&tree)[..2], warned[warned.len() - 2..]);
    assert_eq!(child_texts(&tree)[2..], [format!("{:?}", texts[2])]);
    let open = tree
        .store
        .read_with(|tx| {
            Ok(
                tx.optional("SELECT turn_id FROM session_open_turn_views", &[], |_| {
                    Ok(())
                })?,
            )
        })
        .unwrap();
    assert_eq!(open, None);
}

#[test]
fn a_child_at_its_max_turns_ends_blocked_and_takes_no_further_turn() {
    use crate::orchestration::protocol::{AttemptStatus, NodeStatus, TemplateName};

    for ceiling in 1..=2_u8 {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tree = reopen(dir, 10);
        let mut roster = RosterInput::test_working_set("fixture-tuple");
        let review = TemplateName::parse("review").unwrap();
        roster.templates.get_mut(&review).unwrap().max_turns = Some(u32::from(ceiling));
        create_with(&tree, None, roster);
        drain(&tree, dir, 10);
        let child = running_child(&tree, dir, 110);
        let attempt = || {
            tree.store
                .update_with(|_, rows| Ok(rows.attempt("c1").unwrap().clone()))
                .unwrap()
        };
        let correctives = || {
            effects(&tree, 130)
                .into_iter()
                .filter(|effect| effect.command.kind == AgentCommandKind::Corrective)
                .count()
        };
        let mut command = tree
            .store
            .update_with(|_, rows| {
                Ok(rows
                    .commands()
                    .values()
                    .find(|command| command.kind == AgentCommandKind::Start)
                    .unwrap()
                    .command_id
                    .clone())
            })
            .unwrap();
        // Each turn below the ceiling that ends without submit_result still
        // earns its corrective round, which spends a turn of its own.
        let mut seq = 1;
        for round in 1..ceiling {
            seq += 1;
            let batch = facts("c1", seq, vec![ended(&command, turn(round), completed())]);
            send(&tree, &child, i64::try_from(seq).unwrap(), batch, 130);
            assert_eq!(correctives(), 1, "ceiling {ceiling}, turn {round}");
            command = format!("corrective:c1-a1:{round}");
            drain(&tree, dir, 130);
            seq += 1;
            let batch = facts("c1", seq, vec![accepted(&command, turn(round + 1))]);
            send(&tree, &child, i64::try_from(seq).unwrap(), batch, 131);
        }
        assert_eq!(attempt().usage.turns, u32::from(ceiling));
        // The turn that reaches the ceiling ends the attempt blocked on
        // `max_turns`, with no corrective round although the submit
        // harness has one left.
        seq += 1;
        let last = facts("c1", seq, vec![ended(&command, turn(ceiling), completed())]);
        send(
            &tree,
            &child,
            i64::try_from(seq).unwrap(),
            last.clone(),
            140,
        );
        assert_eq!(status(&tree, "c1"), NodeStatus::Failed, "ceiling {ceiling}");
        let ended_attempt = attempt();
        assert_eq!(ended_attempt.status, AttemptStatus::Blocked);
        assert_eq!(
            ended_attempt
                .blocked
                .as_ref()
                .map(|blocked| blocked.quota.as_str()),
            Some("max_turns")
        );
        assert!(ended_attempt.submit_harness_nudge.next().is_some());
        assert_eq!(correctives(), 0, "ceiling {ceiling}");
        // A replayed terminal stages nothing either.
        send(&tree, &child, i64::try_from(seq).unwrap(), last, 141);
        assert_eq!(correctives(), 0);
        // A message re-tasks the idle child on a fresh attempt; the spent
        // one takes no further turn.
        let retask = tool(
            &tree,
            2,
            "retask",
            TopologyTool::MessageAgent(mail_to("c1", "keep going")),
        );
        assert!(
            matches!(&retask, Settlement::Applied(body) if body["result"]["disposition"] == "started"),
            "{retask:?}"
        );
        let spent = tree
            .store
            .update_with(|_, rows| {
                Ok(
                    rows.attempts()[&crate::orchestration::protocol::AttemptId::new("c1", 1)]
                        .clone(),
                )
            })
            .unwrap();
        assert_eq!(spent.status, AttemptStatus::Blocked);
        assert_eq!(spent.usage.turns, u32::from(ceiling));
    }
}

#[test]
fn fork_carries_projected_transcript_into_wire_attach() {
    use crate::hosted::cloud::home::wire::AttachmentRead;
    use crate::hosted::sessions::TranscriptRow;
    use crate::hosted::sessions::projector::OperatorNotice;

    let src_dir = tempfile::tempdir().unwrap();
    let src = reopen(src_dir.path(), 10);
    create(&src, None);
    drain(&src, src_dir.path(), 10);
    // Write projected user/assistant rows into the source root session.
    src.store
        .read_with(|tx| {
            rows::notice(
                tx,
                ID,
                &OperatorNotice::imported(
                    0,
                    TranscriptRow::user(
                        "hello fork
[image: png 1x1 1 KB]",
                    ),
                ),
            )?;
            rows::notice(
                tx,
                ID,
                &OperatorNotice::imported(
                    1,
                    TranscriptRow::Assistant {
                        text: "DIAG_FORK_OK".to_owned(),
                    },
                ),
            )?;
            Ok(())
        })
        .unwrap();

    let source = src.fork_source().unwrap().expect("idle root is forkable");
    assert_eq!(source.imported_rows.len(), 2);

    let fork_dir = tempfile::tempdir().unwrap();
    let fork = reopen(fork_dir.path(), 2);
    let fork_request = CreateTree {
        home_id: "fixture-home".to_owned(),
        tree_id: ID.to_owned(),
        session_id: ID.to_owned(),
        settings_revision: source.settings_revision,
        profile: TreeProfile {
            composition: plakd_wire_types::CompositionSelection::CodeModePy,
            ..source.profile.clone()
        },
        runner: source.runner.clone(),
        seed: Some(HistorySeed {
            source_line: line_for_node("other-tree", "other-tree").unwrap(),
            source_head: source.source_head.clone(),
            history_digest: "ab".repeat(32),
            moved: None,
        }),
        imported_rows: source.imported_rows.clone(),
        clone: None,
    };
    send(
        &fork,
        "home",
        1,
        TreeRequest::CreateTree(Box::new(fork_request)),
        3,
    );

    let delivery = fork.alarm(3).unwrap().pop().unwrap();
    assert!(matches!(
        decode::<LineControl>(&delivery.envelope.body).unwrap(),
        LineControl::Create {
            composition: Some(plakd_wire_types::CompositionSelection::CodeModePy),
            ..
        }
    ));
    // Immediately on attach (even before the forked Line finishes seeding),
    // wire_attach renders the carried transcript rows in order.
    let read: AttachmentRead = serde_json::from_value(json!({
        "attachment": 1,
        "generation": "2",
        "seq": 1,
        "from_start": true,
    }))
    .unwrap();
    let view = serde_json::to_value(fork.wire_attach(ID, &read).unwrap().unwrap()).unwrap();
    let snapshot: Value = serde_json::from_str(view["frames"][0].as_str().unwrap()).unwrap();
    let items = snapshot["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0]["row"]["text"],
        "hello fork
[image: png 1x1 1 KB]"
    );
    assert_eq!(items[1]["row"]["text"], "DIAG_FORK_OK");

    // Neither a held cursor nor a point read may decode the unrelated row.
    fork.store
        .read_with(|tx| {
            tx.run(
                r#"UPDATE operator_notices SET row='{"kind":"unknown"}' WHERE ordinal=1"#,
                &[],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(fork.wire_attach(ID, &read).is_err());
    let held = serde_json::from_value(json!({
        "attachment": 1, "generation": "2", "seq": 1, "cursor": view["cursor"],
    }))
    .unwrap();
    let unchanged = encode(fork.wire_attach(ID, &held).unwrap()).unwrap();
    assert_eq!(unchanged["frames"], json!([]));
    let point = serde_json::from_value(json!({
        "attachment": 1, "generation": "2", "seq": 1, "id": "2",
        "history": {"kind":"row", "row":items[0]["key"], "offset":6},
    }))
    .unwrap();
    let answer = encode(fork.wire_attach(ID, &point).unwrap()).unwrap();
    assert!(
        answer["frames"][0]
            .as_str()
            .unwrap()
            .contains("\"text\":\"fork\\n[image: ")
    );

    // Its first message is the one it carried, not the next one it is sent.
    send(&fork, "home", 2, root_submission("next", "go on"), 4);
    let listed = fork.directory().unwrap().unwrap().projection.body.unwrap();
    assert_eq!(listed["title"], "hello fork");
}

#[test]
fn a_child_result_the_roots_wait_read_starts_no_wake_but_a_later_one_does() {
    use crate::hosted::cloud::line::topology::call_identity;
    use crate::hosted::sessions::projector::reads::{CallRead, CallTarget};
    use crate::orchestration::protocol::{AttemptId, SubmitResultRequest};
    use plakous::model::CallId;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let wakes = |tree: &TreeCoordinator<NativeDatabase>| {
        tree.store
            .update_with(|_, rows| {
                Ok(rows
                    .commands()
                    .values()
                    .filter(|command| command.command_id.starts_with("host-wake:"))
                    .count())
            })
            .unwrap()
    };
    let start = |tree: &TreeCoordinator<NativeDatabase>, kind| {
        tree.store
            .update_with(|_, rows| {
                Ok(rows
                    .commands()
                    .values()
                    .filter(|command| command.kind == kind)
                    .map(|command| command.command_id.clone())
                    .next_back()
                    .unwrap())
            })
            .unwrap()
    };
    // The root's committed tool result for `call`, as a Line publishes it.
    let committed = |seq: u64, turn: TurnId, call: CallId| {
        let locator = head(&line_create_id(ID, ID));
        let entry: EntryId = "00000000-0000-4000-8000-000000000390".parse().unwrap();
        TreeRequest::Facts(LineFacts {
            records: vec![feed(
                ID,
                seq,
                vec![FeedFact::HistoryAppended {
                    turn_id: Some(turn),
                    segment: HistorySegmentKind::ToolExchange,
                    first_ordinal: 0,
                    count: 1,
                    first_entry: entry,
                    last_entry: entry,
                    tool_results: vec![call],
                }],
            )],
            reads: vec![
                (
                    ReadRequest::Items {
                        branch: locator.branch_id(),
                        checkpoint: locator.checkpoint_id(),
                        first_ordinal: 0,
                        count: 1,
                        first_entry: Some(entry),
                        last_entry: Some(entry),
                    },
                    ReadValue::Items(None),
                ),
                (
                    ReadRequest::Call {
                        branch: locator.branch_id(),
                        checkpoint: locator.checkpoint_id(),
                        target: CallTarget::Call(call),
                    },
                    ReadValue::Call(CallRead::NotRetained),
                ),
            ],
            cell_answers: Vec::new(),
            nested_calls: Vec::new(),
            presentation: None,
            timing: None,
            notices: Vec::new(),
            resends: false,
        })
    };
    // The text-only last record of a turn closes no tool exchange.
    let text_end = |command: &str, turn: TurnId| FeedFact::TurnTerminal {
        turn_id: turn,
        command_id: CommandId::new(command).unwrap(),
        outcome: completed(),
        closed_exchange: false,
        steering_settled_unapplied: false,
        usage: TurnUsage::default(),
    };
    let wait = |call: &str| {
        TreeRequest::Topology(TopologyCall {
            call: call.to_owned(),
            attempt: None,
            tool: TopologyTool::WaitAgents(WaitAgentsRequest {
                agent_ids: Some(vec!["c1".to_owned()]),
                timeout_ms: Some(60_000),
            }),
            nested: false,
        })
    };
    let submit = |attempt: u8| {
        TreeRequest::Topology(TopologyCall {
            call: format!("submit-{attempt}"),
            attempt: Some(AttemptId::new("c1", attempt.into())),
            tool: TopologyTool::SubmitResult(SubmitResultRequest { output: json!({}) }),
            nested: false,
        })
    };

    // The root's turn waits for c1, which submits and ends; the wait
    // returns c1's result inside the turn, under the Line's call identity.
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    send(
        &tree,
        &root,
        2,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        131,
    );
    let call: CallId = "00000000-0000-4000-8000-000000000391".parse().unwrap();
    let pending = send(
        &tree,
        &root,
        3,
        wait(&call_identity(&turn(50).to_string(), &call.to_string())),
        132,
    )
    .settlement;
    assert_eq!(pending, Settlement::Applied(json!({ "kind": "pending" })));
    send(&tree, &child, 2, submit(1), 133);
    let first = start(&tree, AgentCommandKind::Start);
    send(
        &tree,
        &child,
        3,
        facts("c1", 2, vec![ended(&first, turn(1), completed())]),
        134,
    );
    drain(&tree, dir, 134);
    // The wait's result is committed, then the turn ends on text.
    send(&tree, &root, 4, committed(2, turn(50), call), 135);
    send(
        &tree,
        &root,
        5,
        facts(ID, 3, vec![text_end("first", turn(50))]),
        136,
    );
    assert_eq!(
        wakes(&tree),
        0,
        "a result the root's turn read starts no wake"
    );

    // A follow-up's result that arrives once the root is idle wakes it.
    send(
        &tree,
        &root,
        6,
        TreeRequest::Topology(TopologyCall {
            call: "followup".into(),
            attempt: None,
            tool: TopologyTool::MessageAgent(mail_to("c1", "again")),
            nested: false,
        }),
        137,
    );
    drain(&tree, dir, 137);
    let again = start(&tree, AgentCommandKind::Followup);
    send(
        &tree,
        &child,
        4,
        facts("c1", 3, vec![accepted(&again, turn(2))]),
        138,
    );
    send(&tree, &child, 5, submit(2), 139);
    send(
        &tree,
        &child,
        6,
        facts("c1", 4, vec![ended(&again, turn(2), completed())]),
        140,
    );
    assert_eq!(wakes(&tree), 1, "a result after the root's turn wakes it");
}

/// The texts of the host wakes the tree staged.
fn host_wake_texts(tree: &TreeCoordinator<NativeDatabase>) -> Vec<String> {
    tree.store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .filter(|command| command.command_id.starts_with("host-wake:"))
                .map(|command| command.text.clone())
                .collect())
        })
        .unwrap()
}

/// A `wait_agents` on c1 that a Code Mode cell of the root sends: the Line
/// names it by the cell's origin turn and the nested call id Code Mode
/// derives from the starting call, the cell and the call's ordinal.
fn nested_wait(origin: TurnId) -> (String, TreeRequest) {
    let nested = "00000000-0000-8000-8000-000000000393";
    let call = crate::hosted::cloud::line::topology::call_identity(&origin.to_string(), nested);
    let request = TreeRequest::Topology(TopologyCall {
        call: call.clone(),
        attempt: None,
        tool: TopologyTool::WaitAgents(WaitAgentsRequest {
            agent_ids: Some(vec!["c1".to_owned()]),
            timeout_ms: Some(60_000),
        }),
        nested: true,
    });
    (call, request)
}

/// c1 submits its result and ends its first turn.
fn child_submits_and_ends(tree: &TreeCoordinator<NativeDatabase>, child: &str, now: i64) {
    use crate::orchestration::protocol::{AttemptId, SubmitResultRequest};
    send(
        tree,
        child,
        2,
        TreeRequest::Topology(TopologyCall {
            call: "submit-1".into(),
            attempt: Some(AttemptId::new("c1", 1)),
            tool: TopologyTool::SubmitResult(SubmitResultRequest { output: json!({}) }),
            nested: false,
        }),
        now,
    );
    let start = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .filter(|command| command.kind == AgentCommandKind::Start)
                .map(|command| command.command_id.clone())
                .next_back()
                .unwrap())
        })
        .unwrap();
    send(
        tree,
        child,
        3,
        facts("c1", 2, vec![ended(&start, turn(1), completed())]),
        now + 1,
    );
}

/// The root's turn ends on a text-only record, which closes no exchange.
fn text_end(command: &str, turn: TurnId) -> FeedFact {
    FeedFact::TurnTerminal {
        turn_id: turn,
        command_id: CommandId::new(command).unwrap(),
        outcome: completed(),
        closed_exchange: false,
        steering_settled_unapplied: false,
        usage: TurnUsage::default(),
    }
}

/// A root line's facts page that also reports the cell answers it stored.
fn with_cell_answers(request: TreeRequest, answers: &[&str]) -> TreeRequest {
    let TreeRequest::Facts(mut page) = request else {
        panic!("expected facts");
    };
    page.cell_answers = answers.iter().map(|call| (*call).to_owned()).collect();
    TreeRequest::Facts(page)
}

/// A tree with a running c1 whose root runs turn 50 of command `first`.
fn root_turn_with_child(dir: &Path) -> (TreeCoordinator<NativeDatabase>, String, String) {
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    send(
        &tree,
        &root,
        2,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        131,
    );
    (tree, child, root)
}

#[test]
fn a_child_result_the_roots_cell_took_starts_no_wake() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let (tree, child, root) = root_turn_with_child(dir);
    let (call, wait) = nested_wait(turn(50));
    let pending = send(&tree, &root, 3, wait, 132).settlement;
    assert_eq!(pending, Settlement::Applied(json!({ "kind": "pending" })));
    child_submits_and_ends(&tree, &child, 133);
    drain(&tree, dir, 135);
    // The cell stored the wait's answer; the page that ends the turn on
    // text reports it ahead of its records.
    send(
        &tree,
        &root,
        4,
        with_cell_answers(facts(ID, 2, vec![text_end("first", turn(50))]), &[&call]),
        136,
    );
    assert_eq!(
        host_wake_texts(&tree),
        Vec::<String>::new(),
        "a result the root's cell took starts no wake"
    );
}

#[test]
fn a_child_result_a_cell_took_in_a_later_turn_starts_no_wake() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let (tree, child, root) = root_turn_with_child(dir);
    // Turn 50's `exec` returned with the cell still running, and the turn
    // ended; turn 51's `wait` drives the cell, which sends the wait under
    // its origin turn's identity.
    send(
        &tree,
        &root,
        3,
        facts(ID, 2, vec![text_end("first", turn(50))]),
        132,
    );
    send(&tree, "home", 3, root_submission("second", "go on"), 133);
    drain(&tree, dir, 133);
    send(
        &tree,
        &root,
        4,
        facts(ID, 3, vec![accepted("second", turn(51))]),
        134,
    );
    let (call, wait) = nested_wait(turn(50));
    let pending = send(&tree, &root, 5, wait, 135).settlement;
    assert_eq!(pending, Settlement::Applied(json!({ "kind": "pending" })));
    child_submits_and_ends(&tree, &child, 136);
    drain(&tree, dir, 138);
    send(
        &tree,
        &root,
        6,
        with_cell_answers(facts(ID, 4, vec![text_end("second", turn(51))]), &[&call]),
        139,
    );
    assert_eq!(
        host_wake_texts(&tree),
        Vec::<String>::new(),
        "a result a cell took in a later turn starts no wake"
    );
}

#[test]
fn a_nested_wait_pending_at_its_turns_end_is_refused_and_its_result_wakes_once() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let (tree, child, root) = root_turn_with_child(dir);
    let (call, wait) = nested_wait(turn(50));
    let pending = send(&tree, &root, 3, wait, 132).settlement;
    assert_eq!(pending, Settlement::Applied(json!({ "kind": "pending" })));
    // The `exec` call returns while the cell still waits; the turn ends.
    send(
        &tree,
        &root,
        4,
        facts(ID, 2, vec![text_end("first", turn(50))]),
        133,
    );
    // The tree answers the cell's call, so its `await` does not hang.
    let mut refusals = Vec::new();
    for delivery in tree.alarm(134).unwrap() {
        if let Ok(LineControl::WaitRefused {
            call: refused,
            code,
            message,
        }) = decode(&delivery.envelope.body)
        {
            refusals.push((refused, code, message));
        }
        tree.acknowledge(&fake_line(dir, &delivery, true, false), 134)
            .unwrap();
    }
    assert_eq!(refusals.len(), 1, "one refusal for the cell's call");
    let (refused, code, message) = refusals.remove(0);
    assert_eq!(
        (refused.as_str(), code),
        (call.as_str(), TopologyErrorCode::WaitCallerSettled)
    );
    assert!(message.contains("wait_agents"), "{message}");
    // The child's result reaches the idle root once, as a host wake.
    child_submits_and_ends(&tree, &child, 135);
    let wakes = host_wake_texts(&tree);
    assert_eq!(wakes.len(), 1, "{wakes:#?}");
    assert!(
        wakes[0].contains("from=\"c1\" purpose=\"result\""),
        "{}",
        wakes[0]
    );
}

#[test]
fn a_child_result_delivered_to_a_parked_cell_wakes_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let (tree, child, root) = root_turn_with_child(dir);
    let (_, wait) = nested_wait(turn(50));
    send(&tree, &root, 3, wait, 132);
    child_submits_and_ends(&tree, &child, 133);
    drain(&tree, dir, 135);
    // The wait's result reached the Line, but no call drove the cell to
    // take it before the turn ended: the root is woken with the result.
    send(
        &tree,
        &root,
        4,
        facts(ID, 2, vec![text_end("first", turn(50))]),
        136,
    );
    let wakes = host_wake_texts(&tree);
    assert_eq!(wakes.len(), 1, "{wakes:#?}");
    assert!(
        wakes[0].contains("from=\"c1\" purpose=\"result\""),
        "{}",
        wakes[0]
    );
}

/// A cell's nested calls reach the tree in a message without records, as
/// the cell makes them: the root's transcript shows each as its own row
/// under the `exec` call, and an attach also gets the line's presentation.
#[test]
fn a_cells_nested_calls_show_under_their_exec_call_on_attach() {
    use plakous::model::{CallId, ToolName};
    use plakous::sessions::feed::{FeedCallerLineage, FeedOperationKind, FeedOperationState};

    use crate::hosted::cloud::home::wire::AttachmentRead;
    use crate::hosted::cloud::tree::{NestedCallFact, NestedCallStep};
    use crate::hosted::sessions::projector::reads::{CallRead, CallTarget};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let exec: CallId = "00000000-0000-4000-8000-0000000003e0".parse().unwrap();
    let started = FeedFact::OperationAdvanced {
        operation_id: 7,
        turn_id: Some(turn(1)),
        kind: FeedOperationKind::Effect {
            call_id: exec,
            exposed_name: ToolName::new("exec").unwrap(),
            lineage: FeedCallerLineage::Direct,
            subject: None,
        },
        state: FeedOperationState::Dispatched,
    };
    let mut first = facts(ID, 1, vec![accepted("first", turn(1)), started]);
    if let TreeRequest::Facts(facts) = &mut first {
        let locator = head(&line_create_id(ID, ID));
        facts.reads.push((
            ReadRequest::Call {
                branch: locator.branch_id(),
                checkpoint: locator.checkpoint_id(),
                target: CallTarget::Operation(7),
            },
            ReadValue::Call(CallRead::Tool {
                canonical: "exec".to_owned(),
                exposed: "exec".to_owned(),
                arguments: None,
                result: None,
            }),
        ));
    }
    let receipt = send(&tree, &root, 1, first, 100);
    assert_eq!(receipt.settlement, Settlement::Applied(json!(1)));
    let step = |n: u8, tool: &str, step: NestedCallStep| NestedCallFact {
        parent: exec.to_string(),
        cell: "cell-1".to_owned(),
        call: format!("00000000-0000-4000-8000-0000000003f{n}"),
        tool: tool.to_owned(),
        canonical: tool.to_owned(),
        at_ms: 200 + u64::from(n),
        step,
    };
    let cells = TreeRequest::Facts(LineFacts {
        records: Vec::new(),
        reads: Vec::new(),
        cell_answers: Vec::new(),
        nested_calls: vec![
            step(
                1,
                "exec_command",
                NestedCallStep::Sent {
                    input: r#"{"cmd":"ls"}"#.to_owned(),
                },
            ),
            step(
                1,
                "exec_command",
                NestedCallStep::Answered {
                    succeeded: true,
                    text: "a.png".to_owned(),
                },
            ),
            step(
                2,
                "read",
                NestedCallStep::Sent {
                    input: r#"{"path":"a.png"}"#.to_owned(),
                },
            ),
        ],
        presentation: Some("code-mode-js".to_owned()),
        timing: None,
        notices: Vec::new(),
        resends: false,
    });
    let receipt = send(&tree, &root, 2, cells, 101);
    assert_eq!(receipt.settlement, Settlement::Applied(json!(1)));

    let read: AttachmentRead = serde_json::from_value(json!({
        "attachment": 1, "generation": "2", "seq": 1, "id": "1",
    }))
    .unwrap();
    let view = serde_json::to_value(tree.wire_attach(ID, &read).unwrap().unwrap()).unwrap();
    let frames: Vec<Value> = view["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| serde_json::from_str(frame.as_str().unwrap()).unwrap())
        .collect();
    let snapshot = frames
        .iter()
        .find(|frame| frame["frame"] == "snapshot")
        .unwrap();
    let rows: Vec<&Value> = snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["row"])
        .filter(|row| row.get("call_id").is_some())
        .collect();
    let summary: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["call_id"].as_str().unwrap(),
                row["parent_call_id"].as_str(),
                row["cell_id"].as_str(),
                row["state"].as_str().unwrap(),
            )
        })
        .collect();
    let exec = exec.to_string();
    assert_eq!(
        summary,
        [
            (exec.as_str(), None, None, "running"),
            (
                "00000000-0000-4000-8000-0000000003f1",
                Some(exec.as_str()),
                Some("cell-1"),
                "succeeded"
            ),
            (
                "00000000-0000-4000-8000-0000000003f2",
                Some(exec.as_str()),
                Some("cell-1"),
                "running"
            ),
        ],
        "{rows:#?}"
    );
    let binding = frames
        .iter()
        .find(|frame| frame["observation"]["kind"] == "binding")
        .unwrap_or_else(|| panic!("no binding in {frames:#?}"));
    assert_eq!(
        binding["observation"]["body"]["effective_presentation"],
        "code-mode-js"
    );
    assert_eq!(
        binding["observation"]["body"]["composition"],
        "code-mode-js"
    );
}

/// Stopping an `inherit` child with `discard_workspace = true` refuses
/// `workspace_not_owned` without closing the child first.
#[test]
fn stop_agent_discard_workspace_refuses_inherit_child_without_closing() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let spawned = tool(
        &tree,
        1,
        "spawn",
        TopologyTool::SpawnAgent(SpawnAgentRequest::test_named(
            "review",
            Tier::ReadOnly,
            "look",
            "read",
        )),
    );
    assert_eq!(refusal(&spawned), "", "{spawned:?}");
    let stopped = tool(
        &tree,
        2,
        "stop",
        TopologyTool::StopAgent(StopAgentRequest {
            agent_id: "c1".to_owned(),
            mode: StopMode::Close,
            discard_workspace: Some(true),
        }),
    );
    assert_eq!(refusal(&stopped), "workspace_not_owned", "{stopped:?}");
    assert_ne!(status(&tree, "c1"), NodeStatus::Closed);
}

/// A freeform child whose turn ends with empty or whitespace-only assistant
/// text fails with `completed_without_submission` instead of succeeding empty.
#[test]
fn a_freeform_child_with_empty_final_text_fails() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let freeform =
        SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it").freeform();
    let (child, start) = running(&tree, dir, 110, TopologyTool::SpawnAgent(freeform));
    send(
        &tree,
        &child,
        2,
        says_and_ends("c1", 2, &start.command.command_id, turn(1), "   \n  "),
        121,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Failed);
}

#[test]
fn an_operator_interrupt_keeps_unread_child_mail_from_waking_the_root() {
    use crate::orchestration::protocol::{AttemptId, SubmitResultRequest};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(&tree, "home", 2, root_submission("first", "go"), 130);
    drain(&tree, dir, 130);
    send(
        &tree,
        &root,
        2,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        131,
    );
    // c1 submits while the root's turn runs; nothing reads its result.
    send(
        &tree,
        &child,
        2,
        TreeRequest::Topology(TopologyCall {
            call: "submit-1".into(),
            attempt: Some(AttemptId::new("c1", 1)),
            tool: TopologyTool::SubmitResult(SubmitResultRequest { output: json!({}) }),
            nested: false,
        }),
        132,
    );
    send(
        &tree,
        &child,
        3,
        facts(
            "c1",
            2,
            vec![ended(&start.command.command_id, turn(1), completed())],
        ),
        133,
    );
    assert_eq!(
        send(
            &tree,
            "home",
            3,
            TreeRequest::InterruptRoot {
                turn: turn(50).to_string()
            },
            140
        )
        .settlement,
        Settlement::Applied(json!("accepted"))
    );
    send(
        &tree,
        &root,
        3,
        facts(
            ID,
            2,
            vec![ended(
                "first",
                turn(50),
                FeedTurnOutcome::Cancelled {
                    cause: plakous::sessions::feed::FeedCancelCause::Requested,
                },
            )],
        ),
        141,
    );
    assert_eq!(
        host_wake_texts(&tree),
        Vec::<String>::new(),
        "the interrupted root woke for unread mail"
    );
}

#[test]
fn stop_all_refuses_spawns_until_the_next_user_prompt_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(&tree, "home", 2, root_submission("first", "go"), 20);
    drain(&tree, dir, 20);
    send(
        &tree,
        &root,
        1,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        21,
    );
    let spawned = |settlement: &Settlement| matches!(settlement, Settlement::Applied(body) if body["result"].get("agent_id").is_some());
    let first = tool(&tree, 2, "spawn-1", spawn());
    assert!(spawned(&first), "{first:?}");
    assert_eq!(
        send(
            &tree,
            "home",
            3,
            TreeRequest::StopAll {
                caller: ID.to_owned()
            },
            30
        )
        .settlement,
        Settlement::Applied(json!("accepted"))
    );
    // The root's turn still runs, and may not delegate again in it.
    let refused = tool(&tree, 3, "spawn-2", spawn());
    assert!(
        matches!(&refused, Settlement::Applied(body) if body["code"] == "grant_denied"),
        "{refused:?}"
    );
    send(
        &tree,
        &root,
        4,
        facts(ID, 2, vec![ended("first", turn(50), completed())]),
        40,
    );
    // The next user prompt restores delegation.
    send(&tree, "home", 4, root_submission("second", "again"), 41);
    drain(&tree, dir, 41);
    send(
        &tree,
        &root,
        5,
        facts(ID, 3, vec![accepted("second", turn(51))]),
        42,
    );
    let again = tool(&tree, 6, "spawn-3", spawn());
    assert!(spawned(&again), "{again:?}");
}

#[test]
fn a_child_whose_line_is_refused_before_it_starts_fails_and_tells_its_parent() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    tool(&tree, 1, "spawn", spawn());
    drain(&tree, dir, 20);
    let line = line_for_node(ID, "c1").unwrap();
    send(
        &tree,
        &line_object(&line),
        1,
        TreeRequest::LineRefused {
            line,
            reason: "model is not a reviewed xAI API model".to_owned(),
        },
        30,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Failed);
    let wakes = host_wake_texts(&tree);
    assert!(
        wakes.len() == 1
            && wakes[0].contains("purpose=\"result\"")
            && wakes[0].contains("&quot;status&quot;:&quot;failed&quot;"),
        "{wakes:?}"
    );
    let failure = tree
        .store
        .load(ID)
        .unwrap()
        .unwrap()
        .rows()
        .attempt("c1")
        .and_then(|attempt| attempt.failure.clone())
        .map(|failure| failure.message);
    assert!(
        failure
            .as_deref()
            .is_some_and(|message| message.contains("model is not a reviewed xAI API model")),
        "{failure:?}"
    );
}

#[test]
fn a_result_a_full_mailbox_cannot_take_is_recorded_on_its_attempt() {
    use crate::orchestration::protocol::{AttemptId, MAX_MAILBOX_RECORDS, SubmitResultRequest};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let attempt = Some(AttemptId::new("c1", 1));
    let call = |seq: i64, id: String, tool: TopologyTool| {
        send(
            &tree,
            &child,
            seq,
            TreeRequest::Topology(TopologyCall {
                call: id,
                attempt: attempt.clone(),
                tool,
                nested: false,
            }),
            120,
        )
        .settlement
    };
    // c1 fills the root's mailbox with plain messages.
    let mut seq = 1;
    for n in 0..MAX_MAILBOX_RECORDS {
        seq += 1;
        call(
            seq,
            format!("note-{n}"),
            TopologyTool::MessageAgent(mail_to(ID, "note")),
        );
    }
    seq += 1;
    call(
        seq,
        "submit".into(),
        TopologyTool::SubmitResult(SubmitResultRequest { output: json!({}) }),
    );
    seq += 1;
    send(
        &tree,
        &child,
        seq,
        facts(
            "c1",
            2,
            vec![ended(&start.command.command_id, turn(1), completed())],
        ),
        130,
    );
    let failure = tree
        .store
        .load(ID)
        .unwrap()
        .unwrap()
        .rows()
        .attempt("c1")
        .and_then(|attempt| attempt.failure.clone())
        .map(|failure| failure.kind);
    assert_eq!(failure.as_deref(), Some("result_undelivered"));
    let listed = tool(
        &tree,
        2,
        "list",
        TopologyTool::ListAgents(serde_json::from_value(json!({})).unwrap()),
    );
    assert!(
        matches!(&listed, Settlement::Applied(body)
            if body["result"]["agents"].as_array().unwrap().iter()
                .any(|row| row["agent_id"] == "c1" && row["failure"] == "result_undelivered")),
        "{listed:?}"
    );
}

#[test]
fn a_child_line_refused_mid_turn_does_not_block_session_delete() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    let line = line_for_node(ID, "c1").unwrap();
    // c1's line gave up after its turn started; no terminal will come.
    send(
        &tree,
        &child,
        2,
        TreeRequest::LineRefused {
            line,
            reason: "the line's session store failed".to_owned(),
        },
        120,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
    assert!(
        tree.close_for_delete(130, &[]).unwrap(),
        "a faulted child's turn blocks delete"
    );
}

#[test]
fn mail_a_withheld_wake_never_showed_reaches_the_next_prompt() {
    use crate::orchestration::protocol::{AttemptId, SubmitResultRequest};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    send(
        &tree,
        &child,
        2,
        TreeRequest::Topology(TopologyCall {
            call: "submit".into(),
            attempt: Some(AttemptId::new("c1", 1)),
            tool: TopologyTool::SubmitResult(SubmitResultRequest { output: json!({}) }),
            nested: false,
        }),
        120,
    );
    send(
        &tree,
        &child,
        3,
        facts(
            "c1",
            2,
            vec![ended(&start.command.command_id, turn(1), completed())],
        ),
        121,
    );
    let wake = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .find(|command| command.command_id.starts_with("host-wake:"))
                .map(|command| command.command_id.clone()))
        })
        .unwrap()
        .expect("the idle root's wake");
    drain(&tree, dir, 122);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    send(
        &tree,
        &root,
        2,
        facts(ID, 1, vec![accepted(&wake, turn(60))]),
        123,
    );
    // The wake's prompt did not fit and was withheld from history: the
    // model never read the result it carried.
    send(
        &tree,
        &root,
        3,
        facts(
            ID,
            2,
            vec![ended(
                &wake,
                turn(60),
                FeedTurnOutcome::Failed {
                    kind: plakous::agent::AgentErrorKind::Model,
                    model_kind: Some(plakous::model::ModelErrorKind::ContextLimit),
                    context: Some(
                        serde_json::from_value(
                            json!({"withheld": true, "remedy": "resend_shorter"}),
                        )
                        .unwrap(),
                    ),
                },
            )],
        ),
        124,
    );
    send(&tree, "home", 2, root_submission("next", "go on"), 130);
    let text = tree
        .store
        .update_with(|_, rows| Ok(rows.command("next").map(|command| command.text.clone())))
        .unwrap()
        .unwrap();
    assert!(
        text.contains("purpose=\"result\""),
        "the next prompt lost c1's result: {text}"
    );
}

#[test]
fn the_attempt_bound_counts_attempts_since_the_last_user_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    roster.bounds.max_attempts = 1;
    create_with(&tree, None, roster);
    drain(&tree, dir, 10);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let spawned = |settlement: &Settlement| matches!(settlement, Settlement::Applied(body) if body["result"].get("agent_id").is_some());
    send(&tree, "home", 2, root_submission("first", "go"), 20);
    drain(&tree, dir, 20);
    send(
        &tree,
        &root,
        1,
        facts(ID, 1, vec![accepted("first", turn(50))]),
        21,
    );
    let first = tool(&tree, 2, "spawn-1", spawn());
    assert!(spawned(&first), "{first:?}");
    let over = tool(&tree, 3, "spawn-2", spawn());
    assert!(
        matches!(&over, Settlement::Applied(body) if body["code"] == "spawn_budget"),
        "{over:?}"
    );
    send(
        &tree,
        &root,
        4,
        facts(ID, 2, vec![ended("first", turn(50), completed())]),
        130,
    );
    // A new prompt, submitted after the first prompt's spawns, gets the
    // whole bound again.
    let TreeRequest::Submit { mut submission } = root_submission("second", "again") else {
        unreachable!()
    };
    submission.submitted_at_ms = 150;
    send(&tree, "home", 3, TreeRequest::Submit { submission }, 150);
    drain(&tree, dir, 150);
    send(
        &tree,
        &root,
        5,
        facts(ID, 3, vec![accepted("second", turn(51))]),
        160,
    );
    let again = send(
        &tree,
        &root,
        6,
        TreeRequest::Topology(TopologyCall {
            call: "spawn-3".to_owned(),
            attempt: None,
            tool: spawn(),
            nested: false,
        }),
        200,
    )
    .settlement;
    assert!(spawned(&again), "{again:?}");
}

#[test]
fn a_failed_childs_result_says_why_and_a_quota_refusal_blocks_it() {
    use plakous::agent::AgentErrorKind;
    use plakous::model::ModelErrorKind;

    use crate::orchestration::protocol::AttemptStatus;

    for (model_kind, label) in [
        (Some(ModelErrorKind::Unavailable), "overloaded"),
        (Some(ModelErrorKind::RateLimited), "rate_limited"),
        (Some(ModelErrorKind::Transport), "provider_unreachable"),
        (Some(ModelErrorKind::ContextLimit), "context_limit"),
        (Some(ModelErrorKind::QuotaExceeded), "quota_exceeded"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tree = reopen(dir, 10);
        create(&tree, None);
        drain(&tree, dir, 110);
        let (child, start) = running(&tree, dir, 110, spawn());
        send(
            &tree,
            &child,
            2,
            facts(
                "c1",
                2,
                vec![ended(
                    &start.command.command_id,
                    turn(1),
                    FeedTurnOutcome::Failed {
                        kind: AgentErrorKind::Model,
                        model_kind,
                        context: None,
                    },
                )],
            ),
            121,
        );
        let (attempt, mail) = tree
            .store
            .update_with(|_, rows| {
                let attempt = rows.attempt("c1").unwrap().clone();
                let mail: Vec<Value> = rows
                    .messages()
                    .values()
                    .filter(|mail| mail.to == ID)
                    .map(|mail| serde_json::from_str(&mail.body).unwrap())
                    .collect();
                Ok((attempt, mail))
            })
            .unwrap();
        let result = mail
            .iter()
            .find(|body| body["purpose"] == "result")
            .unwrap_or_else(|| panic!("{label}: no result mail: {mail:?}"));
        if label == "quota_exceeded" {
            assert_eq!(attempt.status, AttemptStatus::Blocked, "{label}");
            assert_eq!(attempt.blocked.as_ref().unwrap().quota, label);
            assert_eq!(result["blocked"]["quota"], label, "{result}");
        } else {
            assert_eq!(attempt.status, AttemptStatus::Failed, "{label}");
            let failure = attempt.failure.as_ref().expect(label);
            assert_eq!(failure.kind, label);
            assert_eq!(result["failure"], label, "{result}");
            assert_eq!(result["reason"], failure.message.as_str(), "{result}");
        }
    }
}

#[test]
fn a_parent_reopens_its_child_that_needs_recovery_on_the_same_conversation() {
    use crate::orchestration::protocol::{AttemptStatus, NodeStatus};
    use crate::orchestration::tree::AgentCommandKind;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let end = ends_in_doubt("c1", 2, &start.command.command_id);
    send(&tree, &child, 2, end, 120);
    assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
    let reopened = tool(
        &tree,
        2,
        "reopen",
        TopologyTool::MessageAgent(mail_to("c1", "check what landed, then finish")),
    );
    assert!(
        matches!(&reopened, Settlement::Applied(body) if body["result"]["disposition"] == "started"),
        "{reopened:?}"
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Pending);
    assert_eq!(controls(&tree, dir), [json!({"op": "recover", "after": 2})]);
    recovered(&tree, &child, 3, "c1", Some(1), 130);
    let prior = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .attempts()
                .values()
                .find(|attempt| attempt.attempt_id.to_string() == "c1-a1")
                .map(|attempt| attempt.status))
        })
        .unwrap();
    assert_eq!(prior, Some(AttemptStatus::RecoveryRequired));
    let effect = effects(&tree, 130)
        .into_iter()
        .find(|effect| effect.command.kind == AgentCommandKind::Followup)
        .expect("the reopen starts a turn");
    assert_eq!(effect.line_id, start.line_id, "the same conversation");
    let text = &effect.command.text;
    assert!(
        text.starts_with(crate::hosted::child_prompts::PLAK_CHILD_REOPENED_AFTER_RECOVERY_NOTE)
            && text.contains("check what landed, then finish"),
        "{text}"
    );
}

/// A node stopped at a page the tree refused gets the missing records once it
/// can run again, and only from a line that sends them again.
#[test]
fn a_node_that_runs_again_after_a_refused_page_gets_its_records() {
    use std::cell::Cell;

    use crate::hosted::cloud::tree::FactsGap;
    use crate::orchestration::protocol::AttemptId;
    use crate::orchestration::protocol::NodeStatus::RecoveryRequired;

    for node in [ID, "c1"] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tree = reopen(dir, 10);
        create(&tree, None);
        drain(&tree, dir, 110);
        let (child, start) = running(&tree, dir, 110, spawn());
        let (line, command, first) = if node == ID {
            let page = facts(ID, 1, vec![accepted("first", turn(1))]);
            let line = line_object(&line_for_node(ID, ID).unwrap());
            let taken = send(&tree, &line, 2, page, 111).settlement;
            assert_eq!(taken, Settlement::Applied(json!(1)));
            (line, "first".to_owned(), 3)
        } else {
            (child, start.command.command_id, 2)
        };
        let seq = Cell::new(first);
        let page = |record: u64, whole: bool, resends: bool| {
            let locator = head(&line_create_id(ID, node));
            let ends = ended(&command, turn(1), FeedTurnOutcome::RecoveryRequired);
            let said = if record == 2 { vec![ends] } else { Vec::new() };
            let TreeRequest::Facts(mut page) = facts(node, record, said) else {
                unreachable!()
            };
            if whole {
                page.reads.push((
                    ReadRequest::Abandoned {
                        branch: locator.branch_id(),
                        checkpoint: locator.checkpoint_id(),
                        turn_id: turn(1),
                    },
                    ReadValue::Abandoned(None),
                ));
            }
            page.resends = resends;
            seq.set(seq.get() + 1);
            send(&tree, &line, seq.get() - 1, TreeRequest::Facts(page), 120).settlement
        };
        let run_again = || {
            if node == ID {
                seq.set(seq.get() + 1);
                let answer = recovered(&tree, &line, seq.get() - 1, ID, None, 130);
                assert_eq!(answer, Settlement::Applied(json!({"resend_after": 1})));
            } else {
                let text = TopologyTool::MessageAgent(mail_to("c1", "go on"));
                tool(&tree, 2, "again", text);
            }
            assert_ne!(status(&tree, node), RecoveryRequired);
        };
        // A stopped child's saved transcript is dropped, so it needs all of it.
        let had = u64::from(node == ID);
        let gap = Settlement::Applied(json!(FactsGap { resend_after: had }));
        let missing = "operation_recovery_required";

        assert_eq!(refusal(&page(2, false, true)), missing);
        assert_eq!(
            refusal(&page(3, false, true)),
            missing,
            "a stopped node asks nothing"
        );
        run_again();
        if node == ID {
            assert_eq!(refusal(&page(3, false, false)), missing, "an older line");
            assert_eq!(status(&tree, node), RecoveryRequired);
            run_again();
            assert_eq!(page(3, false, true), gap);
            assert_eq!(refusal(&page(2, false, true)), missing);
            assert_eq!(refusal(&page(3, false, true)), missing, "it asks once");
            assert_eq!(status(&tree, node), RecoveryRequired);
            run_again();
        }
        assert_eq!(page(3, false, true), gap);
        for record in had + 1..=3 {
            let taken = page(record, record == 2, true);
            assert_eq!(taken, Settlement::Applied(json!(record)));
        }
        // The old turn's end does not stop what runs now.
        assert_ne!(status(&tree, node), RecoveryRequired);
        if node == "c1" {
            // The message starts its turn once the tree has every record.
            assert_eq!(controls(&tree, dir), [json!({"op": "recover", "after": 0})]);
            assert_eq!(effects(&tree, 140), []);
            recovered(&tree, &line, seq.get(), "c1", Some(1), 140);
            let effect = effects(&tree, 140).remove(0);
            assert_eq!(effect.command.command_id, "followup:c1-a2");
            assert_eq!(effect.expected_attempt, Some(AttemptId::new("c1", 1)));
        }
    }
}

/// The user can stop a sub-agent whose line still recovers for a message, and
/// write to it again. The message that starts it names the attempt that its
/// line serves, and it runs once.
#[test]
fn a_child_stopped_while_its_line_recovers_starts_with_the_next_message() {
    use crate::orchestration::protocol::{AttemptId, NodeStatus};

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let end = ends_in_doubt("c1", 2, &start.command.command_id);
    send(&tree, &child, 2, end, 120);
    let message = |seq, call: &str| {
        let mail = TopologyTool::MessageAgent(mail_to("c1", call));
        let sent = tool(&tree, seq, &format!("mail-{seq}"), mail);
        assert!(
            matches!(&sent, Settlement::Applied(body)
            if body["result"]["disposition"] == "started"),
            "{sent:?}"
        );
    };
    message(2, "go on");
    tool(&tree, 3, "stop", stop(StopMode::Interrupt));
    assert_eq!(status(&tree, "c1"), NodeStatus::Interrupted);
    let recover = json!({"op": "recover", "after": 2});
    assert_eq!(controls(&tree, dir), std::slice::from_ref(&recover));
    recovered(&tree, &child, 3, "c1", Some(1), 130);
    assert_eq!(effects(&tree, 130), [], "a stopped child stays stopped");

    message(4, "once more");
    assert_eq!(controls(&tree, dir), [recover]);
    recovered(&tree, &child, 4, "c1", Some(1), 140);
    recovered(&tree, &child, 5, "c1", Some(1), 141);
    let effects = effects(&tree, 141);
    assert_eq!(effects.len(), 1, "{effects:?}");
    assert_eq!(effects[0].command.command_id, "followup:c1-a3");
    assert_eq!(effects[0].expected_attempt, Some(AttemptId::new("c1", 1)));
    let text = &effects[0].command.text;
    assert!(
        text.contains("go on") && text.contains("once more"),
        "{text}"
    );
}

/// Closing a child reaches its line while that still serves the attempt before
/// the one a message opened.
#[test]
fn a_child_closed_while_its_line_recovers_closes_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let end = ends_in_doubt("c1", 2, &start.command.command_id);
    send(&tree, &child, 2, end, 120);
    let mail = TopologyTool::MessageAgent(mail_to("c1", "go on"));
    tool(&tree, 2, "mail", mail);
    tool(&tree, 3, "close", stop(StopMode::Close));
    assert_eq!(controls(&tree, dir), [json!({"op": "recover", "after": 2})]);
    let close = tree.alarm(130).unwrap().remove(0).envelope;
    assert_eq!(close.body, json!({"op": "close"}));
    assert_eq!(close.expect, Expectations::default());
}

/// A line that cannot recover, or whose feed no longer has what the tree
/// needs, says so: the child stops with a reason, which its parent, the user
/// and the next message to it get.
#[test]
fn a_child_whose_line_cannot_recover_says_why() {
    use crate::orchestration::protocol::NodeStatus;

    for (case, reason) in [
        ("rejects", "its line was refused"),
        ("refuses", "the settings changed"),
        ("trimmed", "the records of its last turn are gone"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tree = reopen(dir, 10);
        create(&tree, None);
        drain(&tree, dir, 110);
        let (child, start) = running(&tree, dir, 110, spawn());
        let end = ends_in_doubt("c1", 2, &start.command.command_id);
        send(&tree, &child, 2, end, 120);
        let mail = || TopologyTool::MessageAgent(mail_to("c1", "go on"));
        tool(&tree, 2, "on", mail());
        if case == "rejects" {
            let delivery = tree.alarm(130).unwrap().remove(0);
            tree.acknowledge(&fake_line(dir, &delivery, false, false), 130)
                .unwrap();
        } else {
            controls(&tree, dir);
        }
        if case == "refuses" {
            let refused = TreeRequest::LineRefused {
                line: line_for_node(ID, "c1").unwrap(),
                reason: reason.to_owned(),
            };
            send(&tree, &child, 3, refused, 130);
        }
        if case == "trimmed" {
            // Record 3 is gone.
            send(&tree, &child, 3, facts("c1", 4, Vec::new()), 130);
            recovered(&tree, &child, 4, "c1", Some(1), 131);
            assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
        } else {
            assert_eq!(status(&tree, "c1"), NodeStatus::Failed);
        }
        let started = |effect: &CommandEffect| effect.command.recipient == "c1";
        assert!(!effects(&tree, 140).iter().any(started));
        let (failure, fault, saved) = tree
            .store
            .update_with(|_, rows| {
                let view = navigator::tree_view(rows, HostedRunners::default());
                let mut nodes = view.nodes.into_iter();
                let node = nodes.find(|node| node.agent_id == "c1").unwrap();
                let attempt = rows.attempt("c1").cloned().unwrap();
                Ok((attempt.failure, node.fault, rows.messages().len()))
            })
            .unwrap();
        assert_eq!(failure.unwrap().kind, "line_refused", "{case}");

        // Nobody would read more mail.
        let from_user = TreeRequest::MessageNode {
            target: "c1".to_owned(),
            text: "are you there?".to_owned(),
            sent_at_ms: 1_000,
        };
        for answer in [
            tool(&tree, 3, "more", mail()),
            send(&tree, "home", 2, from_user, 150).settlement,
        ] {
            let Settlement::Applied(body) = answer else {
                panic!("{case}: {answer:?}")
            };
            let body = body.to_string();
            assert!(
                body.contains("recipient_recovery_required"),
                "{case}: {body}"
            );
            assert!(body.contains(reason), "{case}: {body}");
        }
        let now = tree
            .store
            .update_with(|_, rows| Ok(rows.messages().len()))
            .unwrap();
        assert_eq!(now, saved, "{case}");
        assert!(
            fault.as_ref().is_some_and(|fault| fault.contains(reason)),
            "{case}: {fault:?}"
        );
    }
}

/// Once a child ran again after a recovery, its next message starts it like any
/// other: nothing recovers and nothing warns of an unknown outcome.
#[test]
fn a_recovered_child_takes_later_messages_as_any_other() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let end = ends_in_doubt("c1", 2, &start.command.command_id);
    send(&tree, &child, 2, end, 120);
    let mail = |words| TopologyTool::MessageAgent(mail_to("c1", words));
    tool(&tree, 2, "first", mail("go on"));
    assert_eq!(controls(&tree, dir).len(), 1);
    recovered(&tree, &child, 3, "c1", Some(1), 130);
    let note = crate::hosted::child_prompts::PLAK_CHILD_REOPENED_AFTER_RECOVERY_NOTE;
    let (mut seq, mut record) = (4, 3);
    for (n, words) in [(2, "and on"), (3, "and on again")] {
        let started = effects(&tree, 130);
        assert_eq!(started.len(), 1, "attempt {n}: {started:?}");
        let command = &started[0].command;
        assert_eq!(command.command_id, format!("followup:c1-a{n}"));
        assert_eq!(command.text.contains(note), n == 2, "{}", command.text);
        assert_eq!(controls(&tree, dir), [] as [Value; 0]);
        let stopped = FeedTurnOutcome::Cancelled {
            cause: plakous::sessions::feed::FeedCancelCause::Requested,
        };
        for fact in [
            accepted(&command.command_id, turn(n)),
            ended(&command.command_id, turn(n), stopped),
        ] {
            send(&tree, &child, seq, facts("c1", record, vec![fact]), 130);
            (seq, record) = (seq + 1, record + 1);
        }
        tool(&tree, i64::from(n) + 1, &format!("mail-{n}"), mail(words));
    }
}

/// A tree that must not send a recovery, because lines from before it may still
/// run, starts a child whose turn needs one at once, on the attempt and head it
/// knows. If the line refuses that start, the next message starts another.
#[test]
fn a_tree_that_sends_no_recovery_starts_the_child_at_once() {
    use crate::orchestration::protocol::AttemptId;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut tree = reopen(dir, 10);
    tree.sends_recover = false;
    create(&tree, None);
    drain(&tree, dir, 110);
    let (child, start) = running(&tree, dir, 110, spawn());
    let end = ends_in_doubt("c1", 2, &start.command.command_id);
    send(&tree, &child, 2, end, 120);
    for (seq, start, prior) in [(2, "followup:c1-a2", 1), (3, "followup:c1-a3", 2)] {
        let mail = TopologyTool::MessageAgent(mail_to("c1", "go on"));
        tool(&tree, seq, start, mail);
        let mut due = tree.alarm(130).unwrap();
        assert_eq!(due.len(), 1, "{start}: {due:?}");
        let delivery = due.remove(0);
        let effect: CommandEffect = decode(&delivery.envelope.body).unwrap();
        assert_eq!(effect.command.command_id, start);
        assert_eq!(effect.expected_attempt, Some(AttemptId::new("c1", prior)));
        // Refused, it holds up no later message.
        tree.acknowledge(&fake_line(dir, &delivery, false, false), 130)
            .unwrap();
    }
}

/// Two deployments on one store. In the first, the line refuses the Start of a
/// message, because it names an old head. After the second the child's line
/// recovers and takes both messages once. A message sent while that Start was
/// on its way needs no other for that, whether the refusal comes before the
/// restart or after it. Nor does a store that kept no word of the refusal.
/// The message that was tried in vain waits for another one.
#[test]
fn a_child_whose_start_was_refused_recovers_after_the_second_deployment() {
    use crate::orchestration::protocol::{AttemptId, NodeStatus};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Refusal {
        Kept,
        Forgotten,
        Late,
    }
    let message = |tree: &TreeCoordinator<NativeDatabase>, seq: i64, words: &str| {
        let request = TreeRequest::MessageNode {
            target: "c1".to_owned(),
            text: words.to_owned(),
            sent_at_ms: 1_000 + seq.unsigned_abs(),
        };
        let sent = send(tree, "home", seq, request, 130).settlement;
        assert_eq!(sent, Settlement::Applied(json!("accepted")));
    };
    for (refusal, waits) in [
        (Refusal::Kept, false),
        (Refusal::Kept, true),
        (Refusal::Forgotten, false),
        (Refusal::Forgotten, true),
        (Refusal::Late, true),
    ] {
        let case = format!("{refusal:?}, waits {waits}");
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let mut tree = reopen(dir, 10);
        tree.sends_recover = false;
        create(&tree, None);
        drain(&tree, dir, 110);
        let (child, start) = running(&tree, dir, 110, spawn());
        let end = ends_in_doubt("c1", 2, &start.command.command_id);
        send(&tree, &child, 2, end, 120);
        message(&tree, 2, "go on");
        let refused = tree.alarm(130).unwrap().remove(0);
        assert_eq!(refused.envelope.msg_id, "followup:c1-a2");
        let receipt = fake_line(dir, &refused, false, false);
        assert_eq!(receipt.settlement, Settlement::Fenced);
        if waits {
            message(&tree, 3, "and on");
        }
        if refusal != Refusal::Late {
            tree.acknowledge(&receipt, 130).unwrap();
            assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired, "{case}");
            assert_eq!(effects(&tree, 130), [], "{case}");
        }
        drop(tree);
        if refusal == Refusal::Forgotten {
            let forget = "UPDATE agent_commands SET fact=NULL WHERE command_id=?1 AND withdrawn=1";
            let changed = sql(&dir.join("tree.sqlite"))
                .transaction(|tx| tx.run(forget, &[Bind::Text("followup:c1-a2")]));
            assert_eq!(changed.unwrap(), 1, "{case}");
        }

        let tree = reopen(dir, 130);
        if refusal == Refusal::Late {
            assert_eq!(tree.alarm(130).unwrap(), [refused], "{case}");
            tree.acknowledge(&receipt, 130).unwrap();
        }
        if !waits {
            assert_eq!(tree.alarm(130).unwrap(), [], "{case}");
            message(&tree, 3, "and on");
        }
        let recover = json!({"op": "recover", "after": 2});
        assert_eq!(controls(&tree, dir), [recover], "{case}");
        recovered(&tree, &child, 3, "c1", Some(1), 140);
        let started = effects(&tree, 140);
        assert_eq!(started.len(), 1, "{case}: {started:?}");
        let command = &started[0].command;
        assert_eq!(command.command_id, "followup:c1-a3", "{case}");
        assert_eq!(started[0].expected_attempt, Some(AttemptId::new("c1", 1)));
        assert!(command.text.ends_with("go on"), "{case}: {}", command.text);
        drain(&tree, dir, 140);
        let runs = accepted(&command.command_id, turn(2));
        send(&tree, &child, 4, facts("c1", 3, vec![runs]), 150);
        assert_eq!(status(&tree, "c1"), NodeStatus::Running, "{case}");
        // The later message joins the turn.
        let joins = effects(&tree, 150);
        assert_eq!(joins.len(), 1, "{case}: {joins:?}");
        assert!(joins[0].command.text.ends_with("and on"), "{case}");
    }
}

/// `node`'s record `seq`: `turn(1)` of `command` ends as one that needs a
/// recovery.
fn ends_in_doubt(node: &str, seq: u64, command: &str) -> TreeRequest {
    let locator = head(&line_create_id(ID, node));
    let end = ended(command, turn(1), FeedTurnOutcome::RecoveryRequired);
    let TreeRequest::Facts(mut page) = facts(node, seq, vec![end]) else {
        unreachable!()
    };
    page.reads.push((
        ReadRequest::Abandoned {
            branch: locator.branch_id(),
            checkpoint: locator.checkpoint_id(),
            turn_id: turn(1),
        },
        ReadValue::Abandoned(None),
    ));
    TreeRequest::Facts(page)
}

/// Delivers what is due to `dir`'s lines and answers the controls among it.
fn controls(tree: &TreeCoordinator<NativeDatabase>, dir: &Path) -> Vec<Value> {
    let mut found = Vec::new();
    for delivery in tree.alarm(130).unwrap() {
        if delivery.envelope.body.get("op").is_some() {
            found.push(delivery.envelope.body.clone());
        }
        tree.acknowledge(&fake_line(dir, &delivery, true, false), 130)
            .unwrap();
    }
    found
}

/// `node`'s line says that it recovered, still on `attempt`.
fn recovered(
    tree: &TreeCoordinator<NativeDatabase>,
    line: &str,
    seq: i64,
    node: &str,
    attempt: Option<u32>,
    now: i64,
) -> Settlement {
    use crate::orchestration::protocol::AttemptId;

    let request = TreeRequest::LineRecovered {
        line: line_for_node(ID, node).unwrap(),
        attempt: attempt.map(|number| AttemptId::new(node, number)),
    };
    send(tree, line, seq, request, now).settlement
}

#[test]
fn a_child_whose_line_stopped_mid_turn_says_why_and_is_not_reopened() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    // c1's line gives up mid-turn. A child line never recovers, so it
    // refuses every command from now on.
    send(
        &tree,
        &child,
        2,
        TreeRequest::LineRefused {
            line: line_for_node(ID, "c1").unwrap(),
            reason: "the line's session store failed".to_owned(),
        },
        120,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
    // The parent's wait returns at once and says why.
    let waited = tool(
        &tree,
        2,
        "wait",
        TopologyTool::WaitAgents(WaitAgentsRequest {
            agent_ids: Some(vec!["c1".to_owned()]),
            timeout_ms: Some(1_000),
        }),
    );
    let Settlement::Applied(body) = &waited else {
        panic!("{waited:?}")
    };
    let row = &body["result"]["agents"][0];
    assert_eq!(row["status"], "recovery_required", "{body}");
    assert_eq!(row["attempt"]["failure"]["kind"], "line_refused", "{body}");
    // Reopening it is refused with that reason, rather than starting an
    // attempt its line would reject.
    let reopened = tool(
        &tree,
        3,
        "reopen",
        TopologyTool::MessageAgent(mail_to("c1", "inspect, then finish")),
    );
    if let Settlement::Applied(body) = &reopened
        && body["result"]["disposition"] == "started"
    {
        let delivery = tree
            .alarm(130)
            .unwrap()
            .into_iter()
            .find(|delivery| {
                decode::<CommandEffect>(&delivery.envelope.body)
                    .is_ok_and(|effect| effect.command.kind == AgentCommandKind::Followup)
            })
            .expect("the reopen's Start");
        tree.acknowledge(&fake_line(dir, &delivery, false, false), 130)
            .unwrap();
        let attempt = tree
            .store
            .update_with(|_, rows| Ok(rows.attempt("c1").cloned()))
            .unwrap()
            .unwrap();
        panic!(
            "the reopen started; its line rejected it and c1 is {:?} with attempt {} {:?}, failure {:?}",
            status(&tree, "c1"),
            attempt.attempt_id,
            attempt.status,
            attempt.failure
        );
    }
    assert!(
        matches!(&reopened, Settlement::Applied(body)
            if body["code"] == "recipient_recovery_required"
                && body["message"].as_str().is_some_and(|text| text.contains("session store failed"))),
        "{reopened:?}"
    );
}

#[test]
fn a_late_job_wake_cannot_replace_a_child_result() {
    use crate::orchestration::protocol::NodeStatus;

    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    let request =
        SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it").freeform();
    let (child, start) = running(&tree, dir.path(), 110, TopologyTool::SpawnAgent(request));
    send(
        &tree,
        &child,
        2,
        says_and_ends("c1", 2, &start.command.command_id, turn(1), "done"),
        120,
    );
    let messages = || {
        tree.store
            .update_with(|_, rows| Ok(rows.messages().len()))
            .unwrap()
    };
    let before = messages();
    assert_eq!(before, 1);
    let command = "jobs:0123456789abcdef01234567";
    let mut wake = accepted(command, turn(7));
    if let FeedFact::CommandAccepted { kind, .. } = &mut wake {
        *kind = FeedCommandKind::Root {
            origin: TurnOrigin::HostWake,
        };
    }
    send(&tree, &child, 3, facts("c1", 3, vec![wake]), 130);
    send(
        &tree,
        &child,
        4,
        facts("c1", 4, vec![text_end(command, turn(7))]),
        140,
    );
    assert_eq!(status(&tree, "c1"), NodeStatus::Completed);
    assert_eq!(output_json(&tree, "c1"), r#""done""#);
    assert_eq!(messages(), before);
    tree.store
        .update_with(|_, rows| {
            assert!(!rows.node("c1").unwrap().active_turn);
            Ok(())
        })
        .unwrap();
}

#[test]
fn local_job_wake_fences_stop_and_delete_until_its_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let command = "jobs:0123456789abcdef01234567";
    let mut wake = accepted(command, turn(7));
    if let FeedFact::CommandAccepted { kind, .. } = &mut wake {
        *kind = FeedCommandKind::Root {
            origin: TurnOrigin::HostWake,
        };
    }
    send(&tree, &root, 1, facts(ID, 1, vec![wake]), 20);
    assert_eq!(tree.root_turn().unwrap(), Some(turn(7).to_string()));
    assert!(!tree.close_for_delete(21, &[]).unwrap());
    send(
        &tree,
        &root,
        2,
        facts(ID, 2, vec![text_end(command, turn(7))]),
        22,
    );
    assert_eq!(tree.root_turn().unwrap(), None);
    assert!(tree.close_for_delete(23, &[]).unwrap());
}

#[test]
fn a_runtime_refusal_after_line_acceptance_settles_the_child_start() {
    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    create(&tree, None);
    drain(&tree, dir.path(), 10);
    tool(&tree, 1, "spawn", spawn());
    drain(&tree, dir.path(), 110);
    let start = tree.alarm(110).unwrap().remove(0);
    let effect: CommandEffect = decode(&start.envelope.body).unwrap();
    tree.acknowledge(&fake_line(dir.path(), &start, true, false), 110)
        .unwrap();
    let rejected = FeedFact::CommandRejected {
        command_id: CommandId::new(effect.command.command_id).unwrap(),
        kind: FeedCommandKind::Root {
            origin: TurnOrigin::UserPrompt,
        },
        error: plakous::agent::ControlErrorKind::StoragePressure,
    };
    send(
        &tree,
        &line_object(&effect.line_id),
        1,
        facts("c1", 1, vec![rejected]),
        111,
    );
    assert!(status(&tree, "c1").settles_a_wait());
}

#[test]
fn tree_publication_debt_forget_and_redelivery_failures_persist_in_sqlite() {
    use super::OwedPublication;

    let dir = tempfile::tempdir().unwrap();
    let tree = reopen(dir.path(), 10);
    assert_eq!(tree.schema_revision(), 4);
    assert!(!tree.forgetting().unwrap());
    assert_eq!(tree.owed_publication().unwrap(), None);
    assert_eq!(tree.next_alarm().unwrap(), None);

    // Owed publication folds into next_alarm and survives reopen.
    assert!(tree.owe_publication(5, 2_000, false).unwrap());
    assert!(!tree.owe_publication(4, 1_500, false).unwrap());
    assert!(tree.owe_publication(6, 2_500, false).unwrap());
    assert_eq!(
        tree.owed_publication().unwrap(),
        Some(OwedPublication {
            revision: 6,
            due_at: 2_000,
        })
    );
    assert_eq!(tree.next_alarm().unwrap(), Some(2_000));

    // A failed publication updates backoff deadline and counts per destination.
    assert_eq!(tree.delivery_failed("home").unwrap(), 1);
    assert_eq!(tree.delivery_failed("home").unwrap(), 2);
    assert_eq!(tree.delivery_failed("line:x").unwrap(), 1);
    assert!(tree.owe_publication(6, 5_000, true).unwrap());
    assert_eq!(
        tree.owed_publication().unwrap(),
        Some(OwedPublication {
            revision: 6,
            due_at: 5_000,
        })
    );
    assert_eq!(tree.next_alarm().unwrap(), Some(5_000));

    // Forget flag persists across reopen.
    tree.mark_forgetting().unwrap();
    assert!(tree.forgetting().unwrap());
    drop(tree);

    let reopened = reopen(dir.path(), 100);
    assert!(reopened.forgetting().unwrap());
    assert_eq!(
        reopened.owed_publication().unwrap(),
        Some(OwedPublication {
            revision: 6,
            due_at: 5_000,
        })
    );
    assert_eq!(reopened.next_alarm().unwrap(), Some(5_000));
    assert_eq!(reopened.delivery_failed("home").unwrap(), 3);

    // Paying an older revision keeps the debt; paying >= owed clears debt and home failures.
    assert!(!reopened.paid_publication(5).unwrap());
    assert!(reopened.owed_publication().unwrap().is_some());
    assert!(reopened.paid_publication(6).unwrap());
    assert_eq!(reopened.owed_publication().unwrap(), None);
    assert_eq!(reopened.next_alarm().unwrap(), None);
    let counts = reopened.redelivery_failure_counts().unwrap();
    assert_eq!(counts.get("home"), None);
    assert_eq!(counts.get("line:x"), Some(&1));

    reopened.delivery_settled("line:x").unwrap();
    assert!(reopened.redelivery_failure_counts().unwrap().is_empty());
}
