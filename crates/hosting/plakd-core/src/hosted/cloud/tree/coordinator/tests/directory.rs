//! The session list's row, from line facts through the tree's projection and
//! Home's revision fence to the wire.

use plakous::agent::AgentErrorKind;
use plakous::model::ModelErrorKind;

use super::*;
use crate::hosted::cloud::home::{Home, wire};

/// The root's account and the subagents' differ, so a row that names the
/// wrong one shows it.
const ACCOUNT: &str = "claude/root";

struct Session {
    dir: tempfile::TempDir,
    tree: TreeCoordinator<NativeDatabase>,
    line: NodeLineId,
    db: NativeDatabase,
    home: Home,
    sent: i64,
    records: u64,
}

impl Session {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tree = reopen(dir.path(), 10);
        let mut roster = RosterInput::test_working_set("fixture-tuple");
        roster.root.account = ACCOUNT.to_owned();
        create_with(&tree, None, roster);
        drain(&tree, dir.path(), 10);
        let db = NativeDatabase::hosted(rusqlite::Connection::open_in_memory().unwrap());
        let home = Home::open(&db, "home-id", 0).unwrap();
        Self {
            dir,
            tree,
            line: line_for_node(ID, ID).unwrap(),
            db,
            home,
            sent: 0,
            records: 0,
        }
    }

    /// Delivers the root line's request at `ms` and returns the listed row.
    fn send(&mut self, ms: u64, request: TreeRequest) -> Value {
        self.sent += 1;
        let now = i64::try_from(ms).unwrap();
        send(
            &self.tree,
            &line_object(&self.line),
            self.sent,
            request,
            now,
        );
        self.listed()
    }

    /// Commits `fact` on the root line at `ms` and returns the listed row.
    fn fact(&mut self, ms: u64, fact: FeedFact) -> Value {
        self.records += 1;
        self.send(ms, at(ID, self.records, ms, fact))
    }

    fn refuse(&mut self, ms: u64) -> Value {
        let line = self.line.clone();
        let reason = "configure refused".to_owned();
        self.send(ms, TreeRequest::LineRefused { line, reason })
    }

    fn recover(&mut self, ms: u64) -> Value {
        let line = self.line.clone();
        self.send(ms, TreeRequest::LineRecovered { line })
    }

    /// The row a client sees: Home keeps the last row whose revision rose.
    fn listed(&self) -> Value {
        let update = self.tree.directory().unwrap().unwrap();
        let rows = self
            .db
            .transaction(|tx| {
                let home = self.home.bind(tx)?;
                home.project_directory(&update.projection)?;
                home.directory()
            })
            .unwrap();
        let read = serde_json::from_value(
            json!({"runner": null, "workspace": null, "include_archived": false}),
        )
        .unwrap();
        let answer: Value = serde_json::from_str(&wire::list(1, rows, &read).unwrap()).unwrap();
        answer["outcome"]["ok"]["rows"][0].clone()
    }
}

/// `node`'s facts page whose one record committed at `ms`.
fn at(node: &str, seq: u64, ms: u64, fact: FeedFact) -> TreeRequest {
    let TreeRequest::Facts(mut page) = facts(node, seq, vec![fact]) else {
        unreachable!()
    };
    let record = page.records.remove(0);
    let mut header = *record.header();
    header.committed_at_ms = ms;
    if let [
        FeedFact::TurnTerminal {
            turn_id,
            outcome: FeedTurnOutcome::RecoveryRequired,
            ..
        },
    ] = record.facts()
    {
        page.reads.push((
            ReadRequest::Abandoned {
                branch: header.branch_id,
                checkpoint: head(&line_create_id(ID, node)).checkpoint_id(),
                turn_id: *turn_id,
            },
            ReadValue::Abandoned(None),
        ));
    }
    page.records
        .push(FeedRecord::from_store(header, record.facts().to_vec()));
    TreeRequest::Facts(page)
}

fn woke(command: &str, turn: TurnId) -> FeedFact {
    let mut wake = accepted(command, turn);
    if let FeedFact::CommandAccepted { kind, .. } = &mut wake {
        *kind = FeedCommandKind::Root {
            origin: TurnOrigin::HostWake,
        };
    }
    wake
}

fn failed(model_kind: Option<ModelErrorKind>, context: Option<Value>) -> FeedTurnOutcome {
    FeedTurnOutcome::Failed {
        kind: AgentErrorKind::Model,
        model_kind,
        context: context.map(|context| serde_json::from_value(context).unwrap()),
    }
}

fn quota() -> FeedTurnOutcome {
    failed(Some(ModelErrorKind::QuotaExceeded), None)
}

#[test]
fn a_usage_limit_is_listed_until_a_later_turn_completes_or_the_operator_prompts() {
    let mut session = Session::new();
    let limit = |since: u64| json!([{"reason": "usage_limit", "account": ACCOUNT, "since": since}]);
    assert_eq!(
        session.fact(1_000, accepted("first", turn(1)))["attention"],
        json!([])
    );
    // Milliseconds in the store, whole seconds on the wire.
    let row = session.fact(2_900, ended("first", turn(1), quota()));
    assert_eq!(row["attention"], limit(2));
    // A wake neither ends the limit by starting nor restarts it by failing.
    for (n, end) in [
        (2, quota()),
        (3, failed(Some(ModelErrorKind::Transport), None)),
    ] {
        let wake = format!("jobs:{n:024}");
        let row = session.fact(u64::from(n) * 10_000, woke(&wake, turn(n)));
        assert_eq!(row["attention"], limit(2));
        let row = session.fact(u64::from(n) * 10_000 + 1, ended(&wake, turn(n), end));
        assert_eq!(row["attention"], limit(2));
    }
    let wake = "jobs:000000000000000000000004";
    let row = session.fact(40_000, woke(wake, turn(4)));
    assert_eq!(row["attention"], limit(2));
    let row = session.fact(41_000, ended(wake, turn(4), completed()));
    assert_eq!(row["attention"], json!([]));

    session.fact(50_000, accepted("second", turn(5)));
    let row = session.fact(51_000, ended("second", turn(5), quota()));
    assert_eq!(row["attention"], limit(51));
    let row = session.fact(60_000, accepted("third", turn(6)));
    assert_eq!(row["attention"], json!([]));
}

#[test]
fn a_full_context_is_listed_until_the_operator_prompts() {
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    let full = failed(None, Some(json!({"withheld": false, "remedy": "compact"})));
    let row = session.fact(2_000, ended("first", turn(1), full));
    let reason = json!([{"reason": "context_capacity", "since": 2}]);
    assert_eq!(row["attention"], reason);
    let wake = "jobs:000000000000000000000002";
    session.fact(3_000, woke(wake, turn(2)));
    let row = session.fact(4_000, ended(wake, turn(2), completed()));
    assert_eq!(row["attention"], reason);
    let row = session.fact(5_000, accepted("second", turn(3)));
    assert_eq!(row["attention"], json!([]));
}

#[test]
fn a_stopped_turn_and_a_refused_line_list_one_recovery_until_both_clear() {
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    let stopped = ended("first", turn(1), FeedTurnOutcome::RecoveryRequired);
    let row = session.fact(2_000, stopped);
    let reason = json!([{"reason": "recovery_required", "since": 2}]);
    assert_eq!(row["attention"], reason);
    // The refused line adds no second reason and keeps the pause's time, and
    // recovering it leaves the turn stopped.
    assert_eq!(session.refuse(5_000)["attention"], reason);
    assert_eq!(session.recover(6_000)["attention"], reason);
    let row = session.fact(7_000, accepted("second", turn(2)));
    assert_eq!(row["attention"], json!([]));
    session.fact(8_000, ended("second", turn(2), completed()));

    let row = session.refuse(9_000);
    assert_eq!(row["attention"][0]["reason"], "recovery_required");
    assert_eq!(row["attention"][0]["since"], row["updated_at"]);
    assert_eq!(row["attention"].as_array().unwrap().len(), 1);
    assert_eq!(session.recover(10_000)["attention"], json!([]));
}

/// The tree already counts a refused line's turn as over, so its late
/// terminal changes no node: the row must still replace the one Home holds.
#[test]
fn a_refused_lines_late_terminal_still_reaches_the_list() {
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    session.refuse(2_000);
    let row = session.fact(3_000, ended("first", turn(1), quota()));
    assert_eq!(
        row["attention"][0],
        json!({"reason": "usage_limit", "account": ACCOUNT, "since": 3})
    );
    assert_eq!(row["attention"][1]["reason"], "recovery_required");
}

#[test]
fn working_subagents_are_counted_until_they_end() {
    let mut session = Session::new();
    let children = |row: &Value| row["live_work"]["children"].clone();
    assert_eq!(children(&session.listed()), 0);
    let request =
        || SpawnAgentRequest::test_named("review", Tier::ReadOnly, "read", "read it").freeform();
    let (first, start) = running(
        &session.tree,
        session.dir.path(),
        110,
        TopologyTool::SpawnAgent(request()),
    );
    session.sent = 1;
    let row = session.send(
        120,
        TreeRequest::Topology(TopologyCall {
            call: "spawn-2".to_owned(),
            attempt: None,
            tool: TopologyTool::SpawnAgent(request()),
            nested: false,
        }),
    );
    // One runs and one has not started.
    assert_eq!(children(&row), 2);
    send(
        &session.tree,
        &first,
        2,
        says_and_ends("c1", 2, &start.command.command_id, turn(1), "done"),
        130,
    );
    assert_eq!(children(&session.listed()), 1);
    let row = session.send(
        140,
        TreeRequest::Topology(TopologyCall {
            call: "stop-2".to_owned(),
            attempt: None,
            tool: TopologyTool::StopAgent(StopAgentRequest {
                agent_id: "c2".to_owned(),
                mode: StopMode::Close,
                discard_workspace: None,
            }),
            nested: false,
        }),
    );
    drain(&session.tree, session.dir.path(), 150);
    drain(&session.tree, session.dir.path(), 150);
    assert_eq!(children(&session.listed()), 0, "{row}");
}
