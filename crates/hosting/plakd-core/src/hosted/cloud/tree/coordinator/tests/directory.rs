//! The session list's row, from line facts through the tree's projection and
//! Home's revision fence to the wire.

use plakd_wire_types::views::transcript::NoticeTone;
use plakous::agent::AgentErrorKind;
use plakous::model::ModelErrorKind;

use super::*;
use crate::hosted::cloud::home::{HistoryToolCall, HistoryToolReply, Home, wire};
use crate::hosted::sessions::TranscriptRow;
use crate::hosted::sessions::projector::OperatorNotice;
use crate::orchestration::protocol::{AttemptId, MessagePurpose};

mod moves;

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
        Self::with(RosterInput::test_working_set("fixture-tuple"))
    }

    fn with(mut roster: RosterInput) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tree = reopen(dir.path(), 10);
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
        self.send(
            ms,
            TreeRequest::LineRefused {
                line,
                reason,
                reseed: false,
                unrecoverable: false,
            },
        )
    }

    fn recover(&mut self, ms: u64) -> Value {
        let line = self.line.clone();
        self.send(
            ms,
            TreeRequest::LineRecovered {
                line,
                attempt: None,
            },
        )
    }

    /// The row a client sees.
    fn listed(&self) -> Value {
        let rows = self.rows();
        rows.into_iter().find(|row| row["session"] == ID).unwrap()
    }

    /// The list a client sees, with this tree's row published: Home keeps
    /// the last row whose revision rose.
    fn rows(&self) -> Vec<Value> {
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
        answer["outcome"]["ok"]["rows"].as_array().unwrap().clone()
    }

    /// Publishes another session, last active at `ms`.
    fn other(&self, revision: u64, ms: u64) {
        let mut row = self.tree.directory().unwrap().unwrap().projection;
        row.stream.src = "tree:other".to_owned();
        row.revision = revision;
        let body = row.body.as_mut().unwrap();
        body["session"] = json!("other");
        body["node"] = json!({"tree_id": "other", "agent_id": "other"});
        body["updated_at"] = json!(ms);
        self.db
            .transaction(|tx| self.home.bind(tx)?.project_directory(&row))
            .unwrap();
    }

    /// Whether this session leads the list, and its last activity.
    fn first(&self) -> (bool, u64) {
        let (rows, listed) = (self.rows(), self.listed());
        assert_eq!(rows.len(), 2);
        (rows[0] == listed, listed["updated_at"].as_u64().unwrap())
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

fn steered(command: &str, turn: TurnId) -> FeedFact {
    let mut steer = accepted(command, turn);
    if let FeedFact::CommandAccepted { kind, .. } = &mut steer {
        *kind = FeedCommandKind::Steer;
    }
    steer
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
    let refused = json!([{"reason": "recovery_required", "since": 9}]);
    assert_eq!(row["attention"], refused);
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

#[test]
fn a_session_moves_up_when_a_turn_starts_and_when_it_ends() {
    let mut session = Session::new();
    session.other(1, 5_000);
    assert_eq!(session.first(), (false, 0));
    session.fact(6_000, accepted("first", turn(1)));
    assert_eq!(session.first(), (true, 6));
    session.other(2, 7_000);
    // Work inside the turn is not a boundary.
    session.fact(7_500, steered("first-steer", turn(1)));
    assert_eq!(session.first(), (false, 6));
    session.fact(8_000, ended("first", turn(1), completed()));
    assert_eq!(session.first(), (true, 8));
    session.other(3, 9_000);
    session
        .db
        .transaction(|tx| {
            let home = session.home.bind(tx)?;
            home.rename_session(ID, Some("renamed"), 10_000)?;
            home.archive_session(ID, true, 11_000)?;
            home.archive_session(ID, false, 12_000)
        })
        .unwrap();
    assert_eq!(session.listed()["title"], "renamed");
    assert_eq!(session.first(), (false, 8));
    // A clock that went back does not take the session with it.
    session.fact(3_000, accepted("second", turn(2)));
    assert_eq!(session.first(), (false, 8));
    session.fact(13_000, ended("second", turn(2), completed()));
    assert_eq!(session.first(), (true, 13));
}

#[test]
fn a_subagents_turn_is_activity_of_its_session() {
    let session = Session::new();
    // It owes a structured result, so a corrective turn follows its first.
    let (child, start) = running(&session.tree, session.dir.path(), 110, spawn());
    session.other(1, 5_000);
    let fact = |seq: u32, ms, fact| {
        let request = at("c1", seq.into(), ms, fact);
        let now = i64::try_from(ms).unwrap();
        send(&session.tree, &child, seq.into(), request, now);
    };
    let command = &start.command.command_id;
    fact(2, 6_000, ended(command, turn(1), completed()));
    assert_eq!(session.first(), (true, 6));
    session.other(2, 7_000);
    let round = effects(&session.tree, 7_500).remove(0).command;
    assert_eq!(round.kind, AgentCommandKind::Corrective);
    fact(3, 8_000, accepted(&round.command_id, turn(2)));
    assert_eq!(session.first(), (true, 8));
}

/// Three of the paths that refuse the root's line: the line says so, its
/// facts do not follow on, or it cannot say what became of a prompt.
#[test]
fn a_refused_root_line_is_activity_whichever_path_refused_it() {
    type Refuse = fn(&mut Session);
    let paths: [Refuse; 3] = [
        |session| {
            session.refuse(6_000);
        },
        |session| {
            session.records = 7;
            session.fact(6_000, accepted("first", turn(1)));
        },
        |session| {
            let prompt = root_submission("first", "hello");
            send(&session.tree, "home", 2, prompt, 4_000);
            let start = session.tree.alarm(4_000).unwrap().remove(0);
            let mut receipt = fake_line(session.dir.path(), &start, true, false);
            receipt.settlement = Settlement::Applied(json!("outcome_unknown"));
            session.tree.acknowledge(&receipt, 6_000).unwrap();
        },
    ];
    for (path, refuse) in paths.into_iter().enumerate() {
        let mut session = Session::new();
        session.other(1, 5_000);
        refuse(&mut session);
        assert_eq!(session.first(), (true, 6), "path {path}");
        assert_eq!(
            session.listed()["attention"],
            json!([{"reason": "recovery_required", "since": 6}]),
            "path {path}"
        );
        // The same refusal again, or its recovery, is no new activity.
        session.refuse(8_000);
        session.recover(9_000);
        assert_eq!(session.first(), (true, 6), "path {path}");
    }
}

#[test]
fn an_unnamed_session_is_listed_with_the_start_of_its_first_message() {
    let long = "word ".repeat(20);
    let key = &format!("sk-{}", "a1B2".repeat(30));
    for (message, title) in [
        (
            "Fix the login\n\n\tredirect  loop",
            "Fix the login redirect loop",
        ),
        // Eighty characters fit; one more drops the word it is part of.
        (&"é".repeat(80), &*"é".repeat(80)),
        (
            &format!("{} {}", "a".repeat(40), "b".repeat(40)),
            &format!("{}…", "a".repeat(40)),
        ),
        (&long, &format!("{}…", "word ".repeat(16).trim_end())),
        // One word longer than a title has no word to cut at.
        (&"c".repeat(40_000), &format!("{}…", "c".repeat(80))),
        // Nothing of a credential is left, wherever the title ends and
        // whichever line gives it away.
        (&format!("check {key} please"), "check [redacted] please"),
        (
            &format!("{} {key} please", "word ".repeat(14).trim_end()),
            &format!("{} [redacted]…", "word ".repeat(14).trim_end()),
        ),
        (
            &format!("Authorization: Bearer {}\n is refused", "a1B2".repeat(300)),
            "Authorization: [redacted] is refused",
        ),
    ] {
        let mut session = Session::new();
        assert_eq!(session.listed()["title"], json!(null));
        session.sent = 1;
        let submit = |session: &Session, seq, id: &str, text: &str| {
            send(&session.tree, "home", seq, root_submission(id, text), 11);
        };
        submit(&session, 2, "first", message);
        assert_eq!(session.listed()["title"], title);
        submit(&session, 3, "second", "a later message");
        assert_eq!(session.listed()["title"], title);
        let rename = |name| {
            session
                .db
                .transaction(|tx| session.home.bind(tx)?.rename_session(ID, name, 20))
                .unwrap()
        };
        rename(Some("mine"));
        assert_eq!(session.listed()["title"], "mine");
        rename(None);
        assert_eq!(session.listed()["title"], title);
        // What the tool of the agents reads.
        let call = HistoryToolCall {
            tool: "sessions_list".into(),
            arguments: json!({}),
        };
        let HistoryToolReply::Ok(list) = session.home.history_tool(&session.db, &call).unwrap()
        else {
            panic!("no list");
        };
        assert_eq!(list["sessions"][0]["title"], title);

        // A fork or an import carries its first message.
        let carried = Session::new();
        let row = OperatorNotice::imported(0, TranscriptRow::user(message));
        let store = &carried.tree.store;
        store.read_with(|tx| rows::notice(tx, ID, &row)).unwrap();
        assert_eq!(carried.listed()["title"], title);
    }
}

/// A session whose root's first turn a usage limit stopped at second 2; the
/// provider named second 100 for its reset.
fn limited() -> Session {
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    session.fact(2_000, ended("first", turn(1), quota()));
    session.send(2_001, reset(1, 100));
    session
}

fn reset(n: u8, resets_at: u64) -> TreeRequest {
    let turn = turn(n).to_string();
    TreeRequest::LimitReset { turn, resets_at }
}

/// The reply that a limit broke off, the limit, the same request once more and
/// its reply stand apart, also after a restart. What a sub-agent found
/// meanwhile comes with the request that is sent again, and no model gets the
/// broken off reply.
#[test]
fn a_reply_after_a_limit_stands_apart_from_what_the_limit_broke_off() {
    use crate::hosted::cloud::tree::coordinator::tests::unfinished::{breaks_off, transcript};

    let mut session = Session::new();
    tool(&session.tree, 1, "spawn", spawn());
    session.sent = 1;
    let first = root_submission("first", "hello");
    send(&session.tree, "home", 2, first, 3_000);
    let mut sent = session.started(3_000);
    sent.retain(|effect| effect.root.is_some());
    let [start] = &sent[..] else {
        panic!("not one start: {sent:?}")
    };
    session.fact(3_000, accepted("first", turn(1)));
    session.records = 3;
    session.send(
        3_001,
        user_mail::heard(ID, 2, turn(1), false, &start.command.text),
    );
    session.send(3_002, breaks_off(ID, 3, "first", turn(1), quota()));
    session.send(3_003, reset(1, 100));
    session.tree = reopen(session.dir.path(), 3_004);
    session.finds(1, "the docs are stale");
    assert_eq!(session.continue_at_reset(3, 1), "accepted");
    let mut sent = session.started(100_000);
    sent.retain(|effect| effect.root.is_some());
    let [again] = &sent[..] else {
        panic!("not sent again once: {sent:?}")
    };
    let (command, text) = (&again.command.command_id, &again.command.text);
    assert!(text.contains("the docs are stale"), "{text}");
    assert!(!text.contains("Half"), "{text}");
    session.fact(101_000, accepted(command, turn(2)));
    session.send(101_001, user_mail::heard(ID, 5, turn(2), false, text));
    let whole = says_and_ends(ID, 6, command, turn(2), "Half a reply, and the rest.");
    session.send(102_000, whole);

    let rows = transcript(&session.tree, ID);
    let [
        TranscriptRow::User { text: first, .. },
        TranscriptRow::Assistant { text: half },
        TranscriptRow::Notice(limit),
        TranscriptRow::User { text: again, .. },
        TranscriptRow::Notice(mail),
        TranscriptRow::Assistant { text: whole },
    ] = &rows[..]
    else {
        panic!("{rows:?}")
    };
    assert_eq!([first, again], ["hello", "hello"]);
    assert_eq!(half, "Half a reply");
    assert_eq!(limit.tone, NoticeTone::Error);
    assert_eq!(mail.text, "finding · #c1 · the docs are stale");
    assert_eq!(whole, "Half a reply, and the rest.");
    session.tree = reopen(session.dir.path(), 102_001);
    assert_eq!(transcript(&session.tree, ID), rows);
}

impl Session {
    /// c1's call `seq` tells the root what it found.
    fn finds(&self, seq: i64, words: &str) {
        let mut finding = mail_to(ID, words);
        finding.purpose = Some(MessagePurpose::Finding);
        let call = TreeRequest::Topology(TopologyCall {
            call: format!("finding-{seq}"),
            attempt: Some(AttemptId::new("c1", 1)),
            tool: TopologyTool::MessageAgent(finding),
            nested: false,
        });
        let child = line_object(&line_for_node(ID, "c1").unwrap());
        send(&self.tree, &child, seq, call, 2_500);
    }

    /// Sends the user's `request` about the root's account as Home does.
    fn ask(&self, seq: i64, request: RootAccountRequest) -> Value {
        let request = TreeRequest::RootAccount(request);
        let Settlement::Applied(reply) = send(&self.tree, "home", seq, request, 3_000).settlement
        else {
            panic!("the request was not applied")
        };
        reply
    }

    fn continue_at_reset(&self, seq: i64, n: u8) -> Value {
        let turn = turn(n).to_string();
        self.ask(seq, RootAccountRequest::ContinueAtReset { turn })
    }

    fn cancel(&self, seq: i64) -> Value {
        let turn = Some(turn(1).to_string());
        self.ask(seq, RootAccountRequest::CancelContinue { turn })
    }

    /// The limit the row names, whose `continue_at` is null without a wait.
    fn waits_until(&self) -> Value {
        let reason = &self.listed()["attention"][0];
        assert_eq!(reason["reason"], "usage_limit");
        reason["continue_at"].clone()
    }

    /// The root commands due at `ms`, which its line accepts.
    fn started(&self, ms: i64) -> Vec<CommandEffect> {
        let mut effects = Vec::new();
        // What a timer stages is sent by the alarm after it.
        for _ in 0..2 {
            for delivery in self.tree.alarm(ms).unwrap() {
                effects.extend(decode::<CommandEffect>(&delivery.envelope.body).ok());
                let receipt = fake_line(self.dir.path(), &delivery, true, false);
                self.tree.acknowledge(&receipt, ms).unwrap();
            }
        }
        effects
    }
}

fn account_refused(reason: &str) -> Value {
    json!({"account_refused": {"refusal": reason}})
}

#[test]
fn a_limited_session_goes_on_once_at_the_reset_also_after_a_restart() {
    let mut session = limited();
    assert_eq!(session.waits_until(), json!(null));
    assert_eq!(session.continue_at_reset(2, 1), "accepted");
    assert_eq!(session.waits_until(), 100);
    assert_eq!(
        session.continue_at_reset(3, 1),
        account_refused("already_continued")
    );
    assert_eq!(session.started(99_999).len(), 0);

    session.tree = reopen(session.dir.path(), 99_999);
    assert_eq!(session.waits_until(), 100);
    assert_eq!(session.started(99_999).len(), 0);
    let mut started = session.started(100_000);
    started.extend(session.started(100_001));
    let [start] = &started[..] else {
        panic!("not one start: {started:?}")
    };
    let root = start.root.as_ref().unwrap();
    assert_eq!(root.kind, SubmissionKind::RootStart);
    assert_eq!(root.queue, Some(QueueStep::Resume));
    // The row shows the wait until the turn runs, and it is too late to
    // cancel.
    assert_eq!(session.waits_until(), 100);
    assert_eq!(session.cancel(4), account_refused("already_continued"));
    let command = start.command.command_id.clone();
    let row = session.fact(101_000, accepted(&command, turn(2)));
    assert_eq!(row["attention"], json!([]));

    // The next limit is a new one: nobody asked to wait for it.
    session.fact(102_000, ended(&command, turn(2), quota()));
    session.send(102_001, reset(2, 200));
    assert_eq!(session.waits_until(), json!(null));
    session.tree = reopen(session.dir.path(), 300_000);
    assert_eq!(session.started(300_000).len(), 0);
}

#[test]
fn a_cancelled_wait_leaves_the_list_and_nothing_starts() {
    let session = limited();
    session.continue_at_reset(2, 1);
    assert_eq!(session.cancel(3), "accepted");
    assert_eq!(session.waits_until(), json!(null));
    assert_eq!(session.cancel(4), "accepted", "nothing waits any more");
    assert_eq!(session.started(200_000).len(), 0);
    // The user may change their mind again.
    assert_eq!(session.continue_at_reset(5, 1), "accepted");
    assert_eq!(session.waits_until(), 100);
}

/// A wait moves nothing in the transcript, so an attached client is sent the
/// root's account alone, and only when it changed.
#[test]
fn an_attached_client_is_told_of_a_wait_without_the_transcript() {
    let session = limited();
    // One refresh of a client that holds `cursor`: its new cursor, and the
    // `continue_at` of the only frame it was sent.
    let refresh = |cursor: &Value, takes: bool| -> (Value, Vec<Value>) {
        let read = serde_json::from_value(json!({
            "attachment": 1, "generation": "2", "seq": 1, "cursor": cursor,
            "root_account": takes,
        }));
        let view = encode(session.tree.wire_attach(ID, &read.unwrap()).unwrap()).unwrap();
        let sent = view["frames"].as_array().unwrap().iter().map(|frame| {
            let frame: Value = serde_json::from_str(frame.as_str().unwrap()).unwrap();
            match frame["observation"]["kind"].as_str() {
                Some("root_account") => {
                    json!({"until": frame["observation"]["body"]["limit"]["continue_at"]})
                }
                kind => json!(kind.or(frame["frame"].as_str())),
            }
        });
        (view["cursor"].clone(), sent.collect())
    };
    let until = |at: Value| vec![json!({"until": at})];
    let (cursor, sent) = refresh(&Value::Null, true);
    assert_eq!(sent[0], "snapshot");
    assert!(sent.contains(&until(Value::Null)[0]));
    let (old, _) = refresh(&Value::Null, false);

    session.continue_at_reset(2, 1);
    let (held, sent) = refresh(&cursor, true);
    assert_eq!(sent, until(json!(100)));
    assert_eq!(refresh(&held, true), (held.clone(), Vec::new()));
    assert_eq!(refresh(&old, false), (old, Vec::new()));
    session.cancel(3);
    assert_eq!(refresh(&held, true).1, until(Value::Null));
}

#[test]
fn only_a_limit_with_a_known_reset_can_be_waited_for() {
    let mut session = Session::new();
    let first = root_submission("first", "hello");
    send(&session.tree, "home", 2, first, 500);
    session.started(500);
    session.fact(1_000, accepted("first", turn(1)));
    assert_eq!(
        session.continue_at_reset(3, 1),
        account_refused("root_busy")
    );
    session.fact(2_000, ended("first", turn(1), quota()));
    assert_eq!(
        session.continue_at_reset(4, 1),
        account_refused("no_reset_time")
    );
    session.send(2_001, reset(1, 100));
    assert_eq!(
        session.continue_at_reset(5, 9),
        account_refused("no_failed_turn")
    );
    session.fact(3_000, accepted("second", turn(2)));
    session.fact(4_000, ended("second", turn(2), failed(None, None)));
    assert_eq!(
        session.continue_at_reset(6, 2),
        account_refused("no_failed_turn"),
        "that turn met no limit"
    );
}

#[test]
fn a_prompt_ends_the_wait_and_a_follow_up_joins_it() {
    let session = limited();
    session.continue_at_reset(2, 1);
    let mut follow_up = root_submission("later", "and then this");
    if let TreeRequest::Submit { submission } = &mut follow_up {
        submission.target_turn_id = Some("queue".to_owned());
    }
    send(&session.tree, "home", 3, follow_up, 4_000);
    let held = session.started(4_000).remove(0);
    assert_eq!(held.root.unwrap().queue, Some(QueueStep::Hold));
    assert_eq!(session.waits_until(), 100);

    let prompt = root_submission("now", "do this instead");
    send(&session.tree, "home", 4, prompt, 5_000);
    assert_eq!(session.waits_until(), json!(null));
    let prompt = session.started(5_000).remove(0);
    assert_eq!(prompt.root.unwrap().queue, None);
    assert_eq!(session.started(200_000).len(), 0);
}

#[test]
fn a_prompt_that_starts_nothing_keeps_the_wait() {
    let mut session = limited();
    session.fact(3_000, accepted("second", turn(2)));
    session.fact(4_000, ended("second", turn(2), quota()));
    let first = root_submission("sent-before", "hello");
    send(&session.tree, "home", 2, first.clone(), 4_000);
    session.send(4_001, reset(2, 100));
    assert_eq!(session.continue_at_reset(3, 2), "accepted");
    // Home repeats a request whose answer it lost.
    assert_eq!(session.waits_until(), 100);
    let again = send(&session.tree, "home", 4, first, 5_000);
    assert_eq!(again.settlement, Settlement::Applied(json!("sent-before")));
    assert_eq!(session.waits_until(), 100);
    // One the session refuses starts nothing either.
    let other = root_submission("sent-before", "something else");
    send(&session.tree, "home", 5, other, 5_000);
    assert_eq!(session.waits_until(), 100);
}

/// A background job that ends starts a turn of its own on the limited root.
#[test]
fn a_turn_the_host_starts_keeps_the_wait_and_its_success_ends_it_early() {
    let job = "jobs:000000000000000000000002";
    let mut session = limited();
    session.continue_at_reset(2, 1);
    session.fact(10_000, woke(job, turn(2)));
    assert_eq!(session.waits_until(), 100);
    session.fact(11_000, ended(job, turn(2), quota()));
    session.send(11_001, reset(2, 500));
    assert_eq!(session.waits_until(), 500, "that turn met a later limit");
    assert_eq!(session.started(499_999).len(), 0);
    assert_eq!(session.started(500_000).len(), 1);

    let mut session = limited();
    session.continue_at_reset(2, 1);
    session.fact(10_000, woke(job, turn(2)));
    session.fact(11_000, ended(job, turn(2), completed()));
    let start = session.started(11_000).remove(0);
    assert!(start.command.command_id.starts_with("continue:"));
    assert_eq!(session.started(200_000).len(), 0);
}
