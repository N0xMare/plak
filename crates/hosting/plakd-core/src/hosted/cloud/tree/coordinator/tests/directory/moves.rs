//! A move of the root to another account, as Home, both lines and a client
//! see it.

use plakous::sessions::feed::FeedCancelCause;

use super::*;
use crate::hosted::cloud::tree::{HeldInput, HoldOutcome};

const NEXT: &str = "claude/next";

/// What names the line of the root's `n`th move.
fn moved(n: u64) -> String {
    format!("{ID}#{n}")
}

/// Moves the root from its first account to `to`, and resubmits its `n`th
/// turn there.
fn choose(to: &str, n: Option<u8>) -> RootAccountRequest {
    choose_from(ACCOUNT, to, n)
}

fn choose_from(from: &str, to: &str, n: Option<u8>) -> RootAccountRequest {
    RootAccountRequest::Move {
        from: from.to_owned(),
        to: to.to_owned(),
        turn: n.map(|n| turn(n).to_string()),
    }
}

fn follow_up(id: &str) -> TreeRequest {
    let mut request = root_submission(id, id);
    if let TreeRequest::Submit { submission } = &mut request {
        submission.target_turn_id = Some("queue".to_owned());
    }
    request
}

/// One message to a line, by what a reader would call it. A command that may
/// queue behind a turn ends in `+`.
#[derive(Debug, Eq, PartialEq)]
enum Sent {
    Command(String),
    Create(String, Box<HistorySeed>),
    Control(String),
}

impl Session {
    /// The root's `n`th line: the first is 0.
    fn line_of(n: u64) -> NodeLineId {
        let node = if n == 0 { ID.to_owned() } else { moved(n) };
        line_for_node(ID, &node).unwrap()
    }

    /// Everything due at `ms`, which its line accepts, with that line's
    /// number.
    fn messages(&self, ms: i64) -> Vec<(u64, Sent)> {
        let mut messages = Vec::new();
        while self.tree.next_alarm().unwrap().is_some_and(|at| at <= ms) {
            for delivery in self.tree.alarm(ms).unwrap() {
                let dst = &delivery.envelope.stream.dst;
                let line = (0..4).find(|n| line_object(&Self::line_of(*n)) == *dst);
                let body = &delivery.envelope.body;
                let sent = match decode::<LineControl>(body) {
                    Ok(LineControl::Create { node, seed, .. }) => {
                        Sent::Create(node.account, Box::new(seed.unwrap()))
                    }
                    Ok(LineControl::Adopt { input }) => {
                        let (HeldInput::Turn { command, .. } | HeldInput::Steer { command, .. }) =
                            input;
                        Sent::Control(format!("adopt {command}"))
                    }
                    Ok(_) => Sent::Control(body["op"].as_str().unwrap().to_owned()),
                    Err(_) => {
                        let effect = decode::<CommandEffect>(body).unwrap();
                        let queues = effect.root.unwrap().target_turn_id.is_some();
                        let mark = if queues { "+" } else { "" };
                        Sent::Command(effect.command.command_id + mark)
                    }
                };
                messages.push((line.unwrap(), sent));
                let receipt = fake_line(self.dir.path(), &delivery, true, false);
                self.tree.acknowledge(&receipt, ms).unwrap();
            }
        }
        messages
    }

    /// The root's line answers the hold of move `move_no`.
    fn held(&mut self, move_no: u64, inputs: &[&str]) {
        for command in inputs {
            let input = HeldInput::Turn {
                command: (*command).to_owned(),
                revision: 1,
                text: (*command).to_owned(),
                instruction: false,
                held: true,
            };
            self.send(5_000, TreeRequest::HeldInput { move_no, input });
        }
        let node = if move_no == 1 {
            ID.to_owned()
        } else {
            moved(move_no - 1)
        };
        let outcome = HoldOutcome::Held {
            head: head(&line_create_id(ID, &node)).to_string(),
            history_digest: "2".repeat(64),
            pinned_composition: None,
            pinned_mcp: None,
        };
        self.send(5_000, TreeRequest::LineHeld { move_no, outcome });
    }

    /// The line of move `n` commits `facts` as the session's next record,
    /// in its message `sent`.
    fn on(&mut self, n: u64, sent: i64, facts: Vec<FeedFact>) -> Receipt {
        self.records += 1;
        let page = page(&moved(n), self.records, sent == 1, facts);
        let line = line_object(&Self::line_of(n));
        send(&self.tree, &line, sent, page, 6_000)
    }

    fn view(&self) -> Value {
        let account = self.tree.store.inspect(|tx, tree| {
            let tree = tree.unwrap();
            let id = rows::root_session_id(tx, tree)?;
            let (_, state) = rows::view_state(tx, &id)?.unwrap();
            account::view(tree, &state)
        });
        json!(account.unwrap().unwrap())
    }

    /// Finishes the first move, and returns what its new line is told to run.
    fn moved_on(&mut self) -> Vec<(u64, Sent)> {
        self.messages(12_000);
        self.held(1, &[]);
        self.messages(12_000);
        self.on(1, 1, Vec::new());
        let mut sent = self.messages(600_000);
        sent.retain(|(_, sent)| matches!(sent, Sent::Command(_)));
        sent
    }

    /// Makes the stored limit one of a host that did not keep its turn.
    fn forget_limited_turn(&self) {
        let store = &self.tree.store;
        store
            .update_with(|tx, _| {
            let forgot = tx.run(
                "UPDATE session_views SET state=json_remove(state,'$.directory_attention.quota_turn')
                 WHERE json_extract(state,'$.directory_attention.quota_turn') IS NOT NULL",
                &[],
            )?;
            assert_eq!(forgot, 1);
            Ok(())
            })
            .unwrap();
    }

    fn warned(&self, words: &str) -> bool {
        let frame = self.tree.attach(ID, None).unwrap().unwrap();
        json!(frame.transcript).to_string().contains(words)
    }
}

/// `node`'s page at the session's record `seq`; its line's genesis when
/// `first`.
fn page(node: &str, seq: u64, first: bool, committed: Vec<FeedFact>) -> TreeRequest {
    let TreeRequest::Facts(mut page) = facts(node, seq, committed) else {
        unreachable!()
    };
    if first {
        let record = feed(node, 1, Vec::new());
        let mut header = *record.header();
        header.seq = page.records[0].header().seq;
        page.records = vec![FeedRecord::from_store(header, Vec::new())];
    }
    TreeRequest::Facts(page)
}

#[test]
fn a_moved_session_goes_on_once_on_the_new_account_with_everything_the_user_sent() {
    let mut session = limited();
    send(&session.tree, "home", 2, follow_up("queued"), 2_500);
    send(&session.tree, "home", 3, follow_up("queued-too"), 2_600);
    session.messages(3_000);
    assert_eq!(session.continue_at_reset(4, 1), "accepted");
    assert_eq!(session.ask(5, choose(NEXT, Some(1))), "accepted");
    assert_eq!(session.view()["account"], ACCOUNT);
    assert_eq!(session.view()["moving_to"], NEXT);
    assert_eq!(
        session.messages(3_000),
        [(0, Sent::Control("hold".to_owned()))]
    );
    // What arrives now waits, whatever the old account's reset does.
    send(&session.tree, "home", 6, follow_up("later"), 4_000);
    assert_eq!(session.messages(100_000), []);

    session.held(1, &["queued", "queued-too"]);
    session.tree = reopen(session.dir.path(), 5_001);
    let created = session.messages(5_001);
    let [(1, first), (1, second), (1, Sent::Create(account, seed))] = &created[..] else {
        panic!("not handed over: {created:?}")
    };
    assert_eq!(*first, Sent::Control("adopt queued".to_owned()));
    assert_eq!(*second, Sent::Control("adopt queued-too".to_owned()));
    assert_eq!(account, NEXT);
    assert_eq!(seed.source_line, Session::line_of(0));
    let continued = seed.moved.as_ref().unwrap();
    assert_eq!(continued.feed_base, 2, "the records the session has");
    assert!(continued.notice.contains(ACCOUNT) && continued.notice.contains(NEXT));
    assert_eq!(session.view()["moving_to"], NEXT, "nothing is decided yet");
    assert_eq!(session.listed()["account"], ACCOUNT);

    let title = session.listed()["title"].clone();
    session.on(1, 1, Vec::new());
    assert_eq!(session.view(), json!({"kind": "claude", "account": NEXT}));
    assert_eq!(session.listed()["account"], NEXT);
    assert_eq!(session.listed()["attention"], json!([]));
    assert_eq!(session.listed()["title"], title);
    let again = format!("continue:{}", turn(1));
    let mut sent = session.messages(6_000);
    sent.sort_by_key(|(line, _)| *line);
    assert_eq!(
        sent,
        [
            (0, Sent::Control("retire".to_owned())),
            (1, Sent::Command(again.clone())),
            (1, Sent::Command("later+".to_owned())),
        ]
    );
    let old = line_object(&Session::line_of(0));
    assert_eq!(
        session.tree.directory().unwrap().unwrap().closed_lines,
        [old]
    );

    // The new line's records follow the old one's in one transcript.
    session.on(1, 2, vec![accepted(&again, turn(2))]);
    let settled = session.on(1, 3, vec![ended(&again, turn(2), completed())]);
    assert_eq!(settled.settlement, Settlement::Applied(json!(5)));
    // The old account's reset, and its line, change nothing any more.
    session.tree = reopen(session.dir.path(), 200_000);
    assert_eq!(session.messages(200_000), []);
    let late = session.send(200_001, reset(1, 300));
    assert_eq!(late["attention"], json!([]));

    session.on(1, 4, vec![accepted("later", turn(3))]);
    session.on(1, 5, vec![ended("later", turn(3), quota())]);
    assert_eq!(session.listed()["attention"][0]["account"], NEXT);
}

#[test]
fn a_move_without_a_continue_forks_spawns_and_moves_again_from_the_new_account() {
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    for (name, card) in &mut roster.templates {
        let own = if name.as_str() == "review" {
            ACCOUNT
        } else {
            "codex/work"
        };
        own.clone_into(&mut card.account);
    }
    let mut session = Session::with(roster);
    session.fact(1_000, accepted("first", turn(1)));
    session.fact(2_000, ended("first", turn(1), completed()));
    for (n, from, account) in [(1, ACCOUNT, NEXT), (2, NEXT, "claude/last")] {
        assert_eq!(
            session.ask(
                i64::try_from(n).unwrap() + 1,
                choose_from(from, account, None)
            ),
            "accepted"
        );
        assert_eq!(
            session.messages(3_000),
            [(n - 1, Sent::Control("hold".to_owned()))]
        );
        if n == 1 {
            session.held(1, &[]);
        } else {
            let outcome = HoldOutcome::Held {
                head: head(&line_create_id(ID, &moved(1))).to_string(),
                history_digest: "2".repeat(64),
                pinned_composition: None,
                pinned_mcp: None,
            };
            let held = TreeRequest::LineHeld {
                move_no: 2,
                outcome,
            };
            let line = line_object(&Session::line_of(1));
            send(&session.tree, &line, 2, held, 5_000);
        }
        let created = session.messages(5_000);
        let [(line, Sent::Create(to, seed))] = &created[..] else {
            panic!("not created: {created:?}")
        };
        assert_eq!((*line, to.as_str()), (n, account));
        assert_eq!(seed.moved.as_ref().unwrap().feed_base, n + 1);
        assert!(!session.tree.close_for_delete(5_001, &[]).unwrap());
        assert_eq!(session.tree.fork_source().unwrap(), None);
        session.on(n, 1, Vec::new());
        assert_eq!(
            session.messages(6_000),
            [(n - 1, Sent::Control("retire".to_owned()))]
        );
    }
    assert_eq!(session.view()["account"], "claude/last");

    let fork = session.tree.fork_source().unwrap().unwrap();
    assert_eq!(fork.source_line, Session::line_of(2));
    assert_eq!(fork.profile.epoch.root_account, "claude/last");
    assert!(fork.profile.epoch.digest_matches());

    // A sub-agent of the root's provider follows it; another's does not.
    let line = line_object(&Session::line_of(2));
    for (seq, template, account) in [(2, "review", "claude/last"), (3, "explore", "codex/work")] {
        let TopologyTool::SpawnAgent(mut request) = spawn() else {
            unreachable!()
        };
        request.template = crate::orchestration::protocol::TemplateName::parse(template).unwrap();
        let call = TreeRequest::Topology(TopologyCall {
            call: template.to_owned(),
            attempt: None,
            tool: TopologyTool::SpawnAgent(request),
            nested: false,
        });
        send(&session.tree, &line, seq, call, 7_000);
        let due = session.tree.alarm(7_000).unwrap();
        let node = due
            .iter()
            .find_map(|delivery| match decode(&delivery.envelope.body) {
                Ok(LineControl::Create { node, .. }) => Some(node),
                _ => None,
            })
            .unwrap();
        assert_eq!(node.account, account);
        drain(&session.tree, session.dir.path(), 7_000);
    }

    // Deletion erases every line the session ever had.
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    session.fact(2_000, ended("first", turn(1), completed()));
    session.ask(2, choose(NEXT, None));
    session.messages(3_000);
    session.held(1, &[]);
    session.messages(5_000);
    session.on(1, 1, Vec::new());
    session.messages(6_000);
    assert!(session.tree.close_for_delete(8_000, &[]).unwrap());
    session.messages(8_000);
    let lines = session.tree.lines_after_close(8_000).unwrap();
    for n in 0..=1 {
        let line = line_object(&Session::line_of(n));
        assert!(lines.as_ref().is_some_and(|lines| lines.contains(&line)));
    }
}

/// Every way a move ends early leaves the session as it was.
#[test]
fn a_failed_move_leaves_the_session_and_what_was_sent_on_the_old_account() {
    for fails in ["hold refused", "line refused", "seed refused", "deadline"] {
        let mut session = limited();
        send(&session.tree, "home", 2, follow_up("queued"), 2_500);
        session.messages(3_000);
        session.continue_at_reset(3, 1);
        session.ask(4, choose(NEXT, Some(1)));
        session.messages(3_000);
        send(&session.tree, "home", 5, follow_up("later"), 4_000);
        let reason = "no such model there".to_owned();
        let started = fails != "hold refused";
        if started {
            session.held(1, &["queued"]);
            session.messages(5_000);
        }
        let line = Session::line_of(1);
        let refused = match fails {
            "hold refused" => {
                let outcome = HoldOutcome::Refused {
                    reason,
                    unrecoverable: false,
                };
                let held = TreeRequest::LineHeld {
                    move_no: 1,
                    outcome,
                };
                session.send(5_000, held);
                None
            }
            "line refused" => Some(TreeRequest::LineRefused {
                line,
                reason,
                reseed: false,
                unrecoverable: false,
            }),
            "seed refused" => Some(TreeRequest::SeedRefused { line, reason }),
            _ => {
                session.tree = reopen(session.dir.path(), 5_000);
                assert_eq!(session.messages(99_000), []);
                None
            }
        };
        if let Some(refused) = refused {
            let line = line_object(&Session::line_of(1));
            send(&session.tree, &line, 1, refused, 5_500);
        }
        // The deadline passes after the reset the user also waits for.
        let now = if fails == "deadline" { 183_000 } else { 5_500 };
        let mut sent = session.messages(now);
        sent.sort_by_key(|(line, _)| *line);
        let mut expected = vec![
            (0, Sent::Control("release".to_owned())),
            (0, Sent::Command("later+".to_owned())),
        ];
        let again = (0, Sent::Command(format!("continue:{}", turn(1))));
        if fails == "deadline" {
            expected.push(again);
        } else {
            assert_eq!(session.waits_until(), 100, "{fails}");
        }
        if started {
            expected.push((1, Sent::Control("retire".to_owned())));
        }
        assert_eq!(sent, expected, "{fails}");
        assert_eq!(session.view()["account"], ACCOUNT);
        assert_eq!(session.view()["moving_to"], json!(null));
        let root = session
            .tree
            .attach(ID, None)
            .unwrap()
            .unwrap()
            .roster
            .remove(0);
        assert_ne!(json!(root.status), "recovery_required", "{fails}");
        assert!(session.warned("stays on claude/root"), "{fails}");

        // A line that comes too late takes nothing over.
        if fails == "deadline" {
            session.on(1, 1, Vec::new());
            assert_eq!(session.view()["account"], ACCOUNT);
            assert_eq!(session.messages(now), []);
        }
        let choice = session.ask(6, choose("claude/other", None));
        if fails == "deadline" {
            assert_eq!(choice, account_refused("root_busy"));
        } else {
            assert_eq!(choice, "accepted", "the user may try again");
        }
    }
}

#[test]
fn a_prompt_sent_during_the_move_replaces_the_failed_turn() {
    let mut session = limited();
    session.messages(3_000);
    session.ask(2, choose(NEXT, Some(1)));
    session.messages(3_000);
    let prompt = root_submission("now", "do this instead");
    send(&session.tree, "home", 3, prompt, 4_000);
    session.held(1, &[]);
    session.messages(5_000);
    session.on(1, 1, Vec::new());
    let sent = session.messages(6_000);
    assert!(sent.contains(&(1, Sent::Command("now".to_owned()))));
    assert_eq!(sent.len(), 2, "{sent:?}");
}

/// The new line starts what it is sent first, and refuses a prompt while a
/// turn runs.
#[test]
fn a_prompt_sent_during_the_move_goes_ahead_of_an_earlier_follow_up() {
    for fails in [false, true] {
        let mut session = limited();
        session.messages(3_000);
        session.ask(2, choose(NEXT, Some(1)));
        session.messages(3_000);
        send(&session.tree, "home", 3, follow_up("later"), 4_000);
        let prompt = root_submission("now", "do this instead");
        send(&session.tree, "home", 4, prompt, 4_000);
        send(&session.tree, "home", 5, follow_up("last"), 4_000);
        let prompt = root_submission("too", "and this");
        send(&session.tree, "home", 6, prompt, 4_000);
        let line = if fails {
            let outcome = HoldOutcome::Refused {
                reason: "it is busy".to_owned(),
                unrecoverable: false,
            };
            let held = TreeRequest::LineHeld {
                move_no: 1,
                outcome,
            };
            session.send(5_000, held);
            0
        } else {
            session.held(1, &[]);
            session.messages(5_000);
            session.on(1, 1, Vec::new());
            1
        };
        let sent: Vec<String> = session
            .messages(6_000)
            .into_iter()
            .filter_map(|(to, sent)| match sent {
                Sent::Command(command) if to == line => Some(command),
                _ => None,
            })
            .collect();
        assert_eq!(sent, ["now", "later+", "last+", "too+"], "fails: {fails}");
    }
}

#[test]
fn a_cancel_during_the_move_keeps_the_failed_turn_from_running_again() {
    for turn_id in [None, Some(turn(1).to_string())] {
        let mut session = limited();
        session.messages(3_000);
        session.ask(2, choose(NEXT, Some(1)));
        session.messages(3_000);
        let other = RootAccountRequest::CancelContinue {
            turn: Some(turn(9).to_string()),
        };
        assert_eq!(session.ask(3, other), account_refused("no_failed_turn"));
        let cancel = RootAccountRequest::CancelContinue { turn: turn_id };
        assert_eq!(session.ask(4, cancel), "accepted");
        session.held(1, &[]);
        session.messages(5_000);
        session.on(1, 1, Vec::new());
        assert_eq!(session.view()["account"], NEXT);
        assert_eq!(
            session.messages(200_000),
            [(0, Sent::Control("retire".to_owned()))]
        );
    }
}

#[test]
fn a_move_that_cannot_start_says_why_and_changes_nothing() {
    let invalid = |account: &str, reason: &str| {
        json!({"account_refused": {"refusal": "account_choice_invalid", "kind": "claude",
            "account": account, "reason": reason}})
    };
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    session.fact(2_000, ended("first", turn(1), completed()));
    session.messages(2_000);
    assert_eq!(
        session.ask(2, choose(NEXT, Some(1))),
        account_refused("no_failed_turn")
    );
    assert_eq!(
        session.ask(3, choose(ACCOUNT, None)),
        invalid(ACCOUNT, "the session already runs on it")
    );
    assert_eq!(
        session.ask(4, choose("codex/work", None)),
        invalid(
            "codex/work",
            "it is not an account of the session's provider"
        )
    );
    assert_eq!(session.messages(3_000), []);

    let first = root_submission("second", "hello");
    send(&session.tree, "home", 5, first, 3_000);
    session.messages(3_000);
    session.fact(3_000, accepted("second", turn(2)));
    assert_eq!(
        session.ask(6, choose(NEXT, None)),
        account_refused("root_busy")
    );

    let mut session = limited();
    session.continue_at_reset(2, 1);
    session.messages(100_000);
    let again = format!("continue:{}", turn(1));
    assert_eq!(
        session.ask(3, choose(NEXT, Some(1))),
        account_refused("root_busy"),
        "the continued turn is on its way"
    );
    session.fact(101_000, accepted(&again, turn(2)));
    session.fact(102_000, ended(&again, turn(2), quota()));
    assert_eq!(
        session.ask(4, choose(NEXT, Some(1))),
        account_refused("already_continued")
    );
    assert_eq!(session.ask(5, choose(NEXT, Some(2))), "accepted");
    let refused = session.ask(6, choose("claude/other", None));
    let reason = &refused["account_refused"]["reason"];
    assert_eq!(*reason, "the session is moving to claude/next");
}

/// Another device can have sent more, or moved the session, since the user
/// was shown the limit.
#[test]
fn a_move_names_the_account_and_the_turn_the_user_saw() {
    let failed =
        |reason: String| json!({"account_refused": {"refusal": "failed", "reason": reason}});
    let mut session = limited();
    session.fact(3_000, accepted("second", turn(2)));
    session.fact(4_000, ended("second", turn(2), quota()));
    session.messages(4_000);
    assert_eq!(
        session.ask(2, choose(NEXT, Some(1))),
        account_refused("no_failed_turn")
    );
    assert_eq!(
        session.ask(3, choose_from("claude/other", NEXT, Some(2))),
        failed(format!("the session runs on {ACCOUNT} now"))
    );
    assert_eq!(session.messages(4_000), []);
    // Without a turn it moves, and a limit since resubmits nothing.
    assert_eq!(session.ask(4, choose(NEXT, None)), "accepted");
    session.messages(4_000);
    let node = head(&line_create_id(ID, ID)).to_string();
    let outcome = HoldOutcome::Held {
        head: node,
        history_digest: "2".repeat(64),
        pinned_composition: None,
        pinned_mcp: None,
    };
    let held = TreeRequest::LineHeld {
        move_no: 1,
        outcome,
    };
    session.send(5_000, held);
    session.messages(5_000);
    session.on(1, 1, Vec::new());
    assert_eq!(
        session.messages(200_000),
        [(0, Sent::Control("retire".to_owned()))]
    );
    assert_eq!(
        session.ask(5, choose("claude/last", None)),
        failed(format!("the session runs on {NEXT} now"))
    );
    assert_eq!(session.view(), json!({"kind": "claude", "account": NEXT}));
}

/// The line has no history to hand over before its first record.
#[test]
fn a_session_that_is_still_starting_does_not_move() {
    let mut session = Session::new();
    let refused = session.ask(2, choose(NEXT, None));
    let reason = &refused["account_refused"]["reason"];
    assert_eq!(*reason, "the session is still starting");
    assert_eq!(session.messages(3_000), []);
    session.records = 1;
    session.send(3_000, page(ID, 1, true, Vec::new()));
    assert_eq!(session.ask(3, choose(NEXT, None)), "accepted");
}

/// The turn a wait resubmits stays the one the user is shown, whatever
/// becomes of a turn the host starts meanwhile.
#[test]
fn a_wait_is_shown_ended_and_moved_by_its_own_turn() {
    let job = "jobs:000000000000000000000002";
    let cancelled = FeedTurnOutcome::Cancelled {
        cause: FeedCancelCause::Requested,
    };
    for outcome in [
        None,
        Some(cancelled),
        Some(failed(None, None)),
        Some(quota()),
    ] {
        let case = format!("{outcome:?}");
        for moves in [false, true] {
            let mut session = limited();
            session.continue_at_reset(2, 1);
            session.messages(9_000);
            session.fact(10_000, woke(job, turn(2)));
            let runs = outcome.is_none();
            if let Some(outcome) = outcome {
                session.fact(11_000, ended(job, turn(2), outcome));
            }
            assert_eq!(
                session.view()["limit"],
                json!({"turn_id": turn(1), "since": 2, "resets_at": 100, "alternatives": [],
                    "continue_at": 100}),
                "{case}"
            );
            let other = RootAccountRequest::CancelContinue {
                turn: Some(turn(2).to_string()),
            };
            assert_eq!(session.ask(3, other), account_refused("no_failed_turn"));
            if !moves {
                assert_eq!(session.cancel(4), "accepted", "{case}");
                assert_eq!(session.waits_until(), json!(null));
                assert_eq!(session.messages(200_000), [], "{case}");
            } else if !runs {
                assert_eq!(session.ask(4, choose(NEXT, Some(1))), "accepted", "{case}");
                session.messages(12_000);
                session.held(1, &[]);
                session.messages(12_000);
                session.on(1, 1, Vec::new());
                let again = Sent::Command(format!("continue:{}", turn(1)));
                assert!(session.messages(13_000).contains(&(1, again)), "{case}");
            }
        }
    }
}

/// Until the limit is over, a turn the host starts meanwhile neither replaces
/// the turn it stopped nor hides it.
#[test]
fn a_limit_keeps_its_turn_and_reset_through_the_turns_the_host_starts() {
    let job = "jobs:000000000000000000000002";
    let cancelled = FeedTurnOutcome::Cancelled {
        cause: FeedCancelCause::Requested,
    };
    let transport = failed(Some(ModelErrorKind::Transport), None);
    for outcome in [None, Some(cancelled), Some(transport), Some(quota())] {
        for scheduled in [false, true] {
            for moves in [false, true] {
                let case = format!("{outcome:?}, scheduled: {scheduled}, moves: {moves}");
                let mut session = limited();
                // Home numbers its messages without a gap.
                let mut seq = 1;
                if scheduled {
                    assert_eq!(session.continue_at_reset(2, 1), "accepted");
                    seq = 3;
                }
                session.messages(9_000);
                session.fact(10_000, woke(job, turn(2)));
                let mut resets_at = 100;
                if outcome == Some(quota()) {
                    // The line can tell the reset ahead of the turn's end.
                    resets_at = 500;
                    session.send(10_999, reset(2, resets_at));
                }
                if let Some(outcome) = outcome {
                    session.fact(11_000, ended(job, turn(2), outcome));
                }
                if scheduled {
                    assert_eq!(session.cancel(3), "accepted", "{case}");
                }
                session.tree = reopen(session.dir.path(), 11_001);
                assert_eq!(session.waits_until(), json!(null), "{case}");
                assert_eq!(
                    session.view()["limit"],
                    json!({"turn_id": turn(1), "since": 2, "resets_at": resets_at,
                        "alternatives": []}),
                    "{case}"
                );
                if outcome.is_none() {
                    let refused = if moves {
                        session.ask(seq + 1, choose(NEXT, Some(1)))
                    } else {
                        session.continue_at_reset(seq + 1, 1)
                    };
                    assert_eq!(refused, account_refused("root_busy"), "{case}");
                    continue;
                }
                assert_eq!(
                    session.ask(seq + 1, choose(NEXT, Some(2))),
                    account_refused("no_failed_turn"),
                    "{case}"
                );
                assert_eq!(
                    session.continue_at_reset(seq + 2, 2),
                    account_refused("no_failed_turn"),
                    "{case}"
                );
                let again = Sent::Command(format!("continue:{}", turn(1)));
                if moves {
                    assert_eq!(
                        session.ask(seq + 3, choose(NEXT, Some(1))),
                        "accepted",
                        "{case}"
                    );
                    session.messages(12_000);
                    session.held(1, &[]);
                    session.messages(12_000);
                    session.on(1, 1, Vec::new());
                    assert_eq!(session.view()["limit"], json!(null), "{case}");
                    let sent = session.messages(600_000);
                    assert_eq!(sent.len(), 2, "{case}: {sent:?}");
                    assert!(sent.contains(&(1, again)), "{case}: {sent:?}");
                } else {
                    assert_eq!(session.continue_at_reset(seq + 3, 1), "accepted", "{case}");
                    let due = i64::try_from(resets_at).unwrap() * 1000;
                    assert_eq!(session.messages(due - 1), [], "{case}");
                    assert_eq!(session.messages(due), [(0, again)], "{case}");
                }
            }
        }
    }
}

#[test]
fn a_limit_ends_with_an_answer_or_a_prompt_and_the_next_one_has_its_own_turn() {
    let job = "jobs:000000000000000000000002";
    for answered in [true, false] {
        let mut session = limited();
        session.messages(9_000);
        // A turn of the host that got an answer, or a prompt of the user.
        let next = if answered {
            session.fact(10_000, woke(job, turn(2)));
            session.fact(11_000, ended(job, turn(2), completed()));
            woke("jobs:000000000000000000000003", turn(3))
        } else {
            accepted("second", turn(3))
        };
        let FeedFact::CommandAccepted { command_id, .. } = &next else {
            unreachable!()
        };
        let command = command_id.as_str().to_owned();
        session.fact(12_000, next);
        assert_eq!(session.view()["limit"], json!(null), "{answered}");
        session.fact(13_000, ended(&command, turn(3), quota()));
        // The reset of the first limit is not that of the second.
        assert_eq!(
            session.view()["limit"],
            json!({"turn_id": turn(3), "since": 13, "alternatives": []}),
            "{answered}"
        );
        session.send(13_001, reset(3, 200));
        let shown = session.view();
        assert_eq!(shown["limit"]["resets_at"], 200, "{answered}");
        let job = "jobs:000000000000000000000004";
        session.fact(14_000, woke(job, turn(4)));
        session.fact(15_000, ended(job, turn(4), failed(None, None)));
        assert_eq!(session.view(), shown, "{answered}");
    }
}

/// The wall clock says nothing about which turn met the limit.
#[test]
fn a_limit_belongs_to_its_own_turn_when_the_clock_went_back() {
    for moves in [false, true] {
        let mut session = limited();
        session.messages(2_400);
        session.fact(2_500, accepted("second", turn(2)));
        assert_eq!(session.view()["limit"], json!(null));
        session.fact(2_000, ended("second", turn(2), quota()));
        session.send(2_001, reset(2, 500));
        session.tree = reopen(session.dir.path(), 2_500);
        assert_eq!(
            session.view()["limit"],
            json!({"turn_id": turn(2), "since": 2, "resets_at": 500, "alternatives": []})
        );
        let none = account_refused("no_failed_turn");
        assert_eq!(session.continue_at_reset(2, 1), none);
        assert_eq!(session.ask(3, choose(NEXT, Some(1))), none);
        let again = Sent::Command(format!("continue:{}", turn(2)));
        if moves {
            assert_eq!(session.ask(4, choose(NEXT, Some(2))), "accepted");
            assert_eq!(session.moved_on(), [(1, again)]);
        } else {
            assert_eq!(session.continue_at_reset(4, 2), "accepted");
            assert_eq!(session.messages(499_999), []);
            assert_eq!(session.messages(500_000), [(0, again)]);
        }
    }
}

/// A host from before the limited turn was stored kept only the limit's time.
/// The user's own turn is known while it is the newest, and kept from then on;
/// after a turn of the host nobody can tell which it was.
#[test]
fn a_limit_of_an_older_host_sends_only_a_turn_it_is_sure_of() {
    let job = "jobs:000000000000000000000002";
    for upgraded_first in [true, false] {
        for outcome in [quota(), failed(Some(ModelErrorKind::Transport), None)] {
            let case = format!("upgraded first: {upgraded_first}, {outcome:?}");
            let mut session = Session::new();
            session.fact(1_000, accepted("first", turn(1)));
            session.fact(2_000, ended("first", turn(1), quota()));
            if upgraded_first {
                session.forget_limited_turn();
                assert_eq!(session.view()["limit"]["turn_id"], json!(turn(1)), "{case}");
            }
            session.fact(10_000, woke(job, turn(2)));
            session.fact(11_000, ended(job, turn(2), outcome));
            if !upgraded_first {
                session.forget_limited_turn();
            }
            session.tree = reopen(session.dir.path(), 11_001);
            assert_eq!(
                session.listed()["attention"][0]["reason"],
                "usage_limit",
                "{case}"
            );
            let wrong = session.ask(2, choose(NEXT, Some(2)));
            if upgraded_first {
                assert_eq!(wrong, account_refused("no_failed_turn"), "{case}");
                assert_eq!(session.ask(3, choose(NEXT, Some(1))), "accepted", "{case}");
                let again = Sent::Command(format!("continue:{}", turn(1)));
                assert_eq!(session.moved_on(), [(1, again)], "{case}");
                continue;
            }
            // No turn is offered, and none is sent whichever is asked for.
            assert_eq!(session.view()["limit"], json!(null), "{case}");
            for refused in [
                wrong,
                session.ask(3, choose(NEXT, Some(1))),
                session.continue_at_reset(4, 1),
                session.continue_at_reset(5, 2),
                session.cancel(6),
            ] {
                let why = refused["account_refused"]["reason"].as_str().unwrap();
                assert!(why.contains("does not know which request"), "{case}: {why}");
            }
            assert!(!session.warned("does not know which request"), "{case}");
            // The account can still change, and the transcript says the rest.
            assert_eq!(session.ask(7, choose(NEXT, None)), "accepted", "{case}");
            assert_eq!(session.moved_on(), [], "{case}");
            assert_eq!(session.view()["account"], NEXT, "{case}");
            assert!(session.warned("does not know which request"), "{case}");
        }
    }
}

/// A prompt that is sent again brings the mail it first came with, and what
/// came since. None of it reads as the user's words, however often that is,
/// where the root goes on, or whether the first command is still stored.
#[test]
fn a_prompt_sent_again_after_a_limit_still_shows_its_mail_as_mail() {
    sends_again(None);
}

/// Nor when a build that keeps no such record ran the turns before, or those
/// after the first.
#[test]
fn a_prompt_of_an_older_build_sent_again_shows_its_mail_as_mail() {
    sends_again(Some(1));
    sends_again(Some(2));
}

/// The turns from `older` on run on a build that leaves the record of the
/// prompt's mail as it was, and the tree holds every command. Without it, the
/// tree drops each command as soon as its turn ends.
fn sends_again(older: Option<u8>) {
    const RECORD: &str = "hosted:framed-mail";

    let pruned = older.is_none();
    let mut session = Session::new();
    tool(&session.tree, 1, "spawn", spawn());
    session.sent = 1;
    let fill = |tree: &mut ProductAgentTree| {
        for n in tree.commands().len()..3_072 {
            let old = format!("old-{n}");
            let kind = AgentCommandKind::RootBatch;
            let command = AgentCommand::intent(&old, ID, None, kind, "old", Vec::new());
            tree.record_command(command).unwrap();
            tree.hosted_command_refused(&old);
        }
        Ok(())
    };
    let store = &session.tree.store;
    if pruned {
        store.update_with(|_, tree| fill(tree)).unwrap();
    }
    session.finds(1, "the cache is stale");
    let prompt = root_submission("a-prompt", "check it");
    send(&session.tree, "home", 2, prompt, 3_000);

    let stored = |session: &Session, command: &str| {
        let tree = session.tree.store.load(ID).unwrap().unwrap();
        tree.rows().command(command).cloned()
    };
    let shows = |session: &Session, told: &[TranscriptRow]| {
        let rows = session.tree.attach(ID, None).unwrap().unwrap().transcript;
        let (before, mail) = rows.split_at(rows.len() - told.len());
        assert_eq!(mail, told);
        let Some(TranscriptRow::User { text, .. }) = before.last() else {
            panic!("{rows:?}")
        };
        assert_eq!(text, "check it");
    };
    let mut told = Vec::new();
    let mut command = "a-prompt".to_owned();
    for (n, found) in [
        (1, "the cache is stale"),
        (2, "the docs too"),
        (3, "the tests"),
    ] {
        let due = i64::from(n) * 100_000 - 100_000;
        let tree = session.tree.store.load(ID).unwrap().unwrap();
        let record = tree.rows().operations().get(RECORD).cloned();
        let mut sent = session.started(due.max(3_000));
        sent.extend(session.started(due.max(3_000) + 1));
        sent.retain(|effect| effect.root.is_some());
        let [start] = &sent[..] else {
            panic!("not one start: {sent:?}")
        };
        assert_eq!(start.command.command_id, command);
        let text = &start.command.text;
        let ms = due.unsigned_abs() + 5_000;
        session.fact(ms, accepted(&command, turn(n)));
        session.records += 1;
        let page = user_mail::heard(ID, session.records, turn(n), false, text);
        session.send(ms + 1, page);
        let line = format!("finding · #c1 · {found}");
        told.push(TranscriptRow::info(NoticeScope::Tree, line));
        shows(&session, &told);

        session.fact(ms + 2, ended(&command, turn(n), quota()));
        assert_eq!(stored(&session, &command).is_none(), pruned);
        if older.is_some_and(|first| n >= first) {
            let put_back = |tree: &mut ProductAgentTree| {
                assert_ne!(tree.operations().get(RECORD), record.as_ref());
                match record {
                    Some(record) => tree.put_hosted_operation(record),
                    None => tree.remove_hosted_operation(RECORD),
                }
                Ok(())
            };
            let store = &session.tree.store;
            store.update_with(|_, tree| put_back(tree)).unwrap();
            session.tree = reopen(session.dir.path(), due + 5_002);
        }
        session.send(ms + 3, reset(n, u64::from(n) * 100));
        if n < 3 {
            assert_eq!(session.continue_at_reset(i64::from(n) + 2, n), "accepted");
            let next = ["the docs too", "the tests"][usize::from(n) - 1];
            session.finds(i64::from(n) + 1, next);
        }
        command = format!("continue:{}", turn(n));
    }

    assert_eq!(session.ask(5, choose(NEXT, Some(3))), "accepted");
    assert_eq!(session.moved_on(), [(1, Sent::Command(command.clone()))]);
    session.on(1, 2, vec![accepted(&command, turn(4))]);
    let notice = crate::orchestration::tree::account_notice(ACCOUNT, NEXT);
    let text = stored(&session, &command).unwrap().text + &notice;
    session.records += 1;
    let page = user_mail::heard(&moved(1), session.records, turn(4), false, &text);
    send(
        &session.tree,
        &line_object(&Session::line_of(1)),
        3,
        page,
        6_000,
    );
    shows(&session, &told);
}

/// An in-place build-upgrade move keeps `moving_to` hidden in `account::view`
/// (same account), omits `RecoverSession` when `HoldOutcome::Refused` is
/// unrecoverable or `Hold` is rejected, and keeps `RecoverSession` on
/// recoverable failures.
#[test]
fn build_upgrade_move_hides_moving_to_and_respects_unrecoverable_remedy() {
    let settled = || {
        let mut session = Session::new();
        session.fact(1_000, accepted("first", turn(1)));
        session.fact(
            1_500,
            ended(
                "first",
                turn(1),
                FeedTurnOutcome::Completed {
                    finish: FinishReason::Stop,
                },
            ),
        );
        session
    };
    for unrecoverable in [false, true] {
        let mut session = settled();
        session.send(
            2_000,
            TreeRequest::LineRefused {
                line: Session::line_of(0),
                reason: "incompatible build".to_owned(),
                reseed: true,
                unrecoverable: false,
            },
        );
        // Same-account build continuation is not shown as an account move.
        assert_eq!(session.view()["moving_to"], json!(null));
        assert_eq!(
            session.messages(3_000),
            [(0, Sent::Control("hold".to_owned()))]
        );

        session.send(
            4_000,
            TreeRequest::LineHeld {
                move_no: 1,
                outcome: HoldOutcome::Refused {
                    reason: "cannot export".to_owned(),
                    unrecoverable,
                },
            },
        );
        let rows = session.tree.attach(ID, None).unwrap().unwrap().transcript;
        let notice = rows
            .iter()
            .rev()
            .find_map(|row| match row {
                TranscriptRow::Notice(notice)
                    if notice.scope == NoticeScope::Turn && notice.tone == NoticeTone::Error =>
                {
                    Some(notice)
                }
                _ => None,
            })
            .expect("turn error notice");
        let expected = (!unrecoverable)
            .then_some(plakd_wire_types::notice_remedy::NoticeRemedy::RecoverSession {});
        assert_eq!(notice.remedy, expected, "unrecoverable={unrecoverable}");
    }

    // A rejected `Hold` during build continuation may come from an older line
    // build during a rolling deploy (without `allow_refused` support), so it
    // preserves `RecoverSession` instead of permanently trapping the session.
    let mut session = settled();
    session.send(
        2_000,
        TreeRequest::LineRefused {
            line: Session::line_of(0),
            reason: "incompatible build".to_owned(),
            reseed: true,
            unrecoverable: false,
        },
    );
    let deliveries = session.tree.alarm(3_000).unwrap();
    assert_eq!(deliveries.len(), 1);
    let rejected = fake_line(session.dir.path(), &deliveries[0], false, false);
    session.tree.acknowledge(&rejected, 3_000).unwrap();
    let rows = session.tree.attach(ID, None).unwrap().unwrap().transcript;
    let notice = rows
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Notice(notice)
                if notice.scope == NoticeScope::Turn && notice.tone == NoticeTone::Error =>
            {
                Some(notice)
            }
            _ => None,
        })
        .expect("turn error notice");
    assert_eq!(
        notice.remedy,
        Some(plakd_wire_types::notice_remedy::NoticeRemedy::RecoverSession {})
    );
}

/// Finding #4: `fail_move()` timeout during `BuildUpgrade` must NOT synthesize
/// an effect receipt for commands still pending in the ordered `tree -> L0`
/// outbox, so `L0`'s eventual receipt reconciles cleanly without
/// `contradictory command receipt` or jamming the outbox.
#[test]
fn build_upgrade_fail_move_timeout_does_not_poison_pending_outbox_commands() {
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    session.fact(
        1_500,
        ended(
            "first",
            turn(1),
            FeedTurnOutcome::Completed {
                finish: FinishReason::Stop,
            },
        ),
    );
    // Enqueue a prompt onto `tree -> L0` outbox, do NOT deliver it yet!
    assert_eq!(
        send(
            &session.tree,
            "home",
            2,
            root_submission("in-flight", "prompt in outbox"),
            2_000
        )
        .settlement,
        Settlement::Applied(json!("in-flight"))
    );
    // L0 refuses for reseed -> Tree starts BuildUpgrade and queues `Hold` behind
    // `in-flight` on `tree -> L0`.
    session.send(
        2_100,
        TreeRequest::LineRefused {
            line: Session::line_of(0),
            reason: "incompatible build".to_owned(),
            reseed: true,
            unrecoverable: false,
        },
    );
    // Move times out at 2_100 + 180_000 BEFORE `in-flight` was acknowledged!
    let _ = session.tree.alarm(200_000).unwrap();
    // Now deliver every remaining frame on `tree -> L0` (`in-flight`, `hold`,
    // `release`) and acknowledge each receipt: must succeed with zero
    // `contradictory command receipt` errors!
    let delivered = session.messages(250_000);
    assert!(
        delivered
            .iter()
            .any(|(line, sent)| *line == 0 && *sent == Sent::Command("in-flight".to_owned())),
        "in-flight outbox command must reconcile cleanly after timeout: {delivered:?}"
    );
}

/// Finding #7 & #8:
/// - If a `LimitReset` wait timer fires while a same-account `BuildUpgrade` is
///   in flight, `finish_move()` re-arms it so `continue:<turn>` still runs on L1.
/// - If `continue_root()` submits `continue:<turn>` against a session held in
///   `RecoveryRequired` from a prior incompatible-build refusal, `resubmit()`
///   starts `BuildUpgrade` and `continue_root()` must NOT overwrite
///   `account.moving` with a stale `RootAccount` copy.
#[test]
fn build_upgrade_preserves_continue_at_reset_wait_across_move_and_resubmit() {
    // Part 1 (Finding #7): timer fires while BuildUpgrade is already in flight.
    let mut session = limited();
    session.messages(3_000);
    assert_eq!(session.continue_at_reset(2, 1), "accepted");
    session.send(
        4_000,
        TreeRequest::LineRefused {
            line: Session::line_of(0),
            reason: "incompatible build".to_owned(),
            reseed: true,
            unrecoverable: false,
        },
    );
    assert_eq!(
        session.messages(5_000),
        [(0, Sent::Control("hold".to_owned()))]
    );
    // Reset timer is at 100s (100_000ms): fires while BuildUpgrade is in flight!
    assert_eq!(session.messages(100_000), []);
    // Now complete BuildUpgrade onto L1 -> finish_move() re-arms the due wait!
    session.held(1, &[]);
    let _ = session.messages(105_000);
    session.on(1, 1, Vec::new());
    let sent_after = session.messages(110_000);
    let again = Sent::Command(format!("continue:{}", turn(1)));
    assert!(
        sent_after
            .iter()
            .any(|(line, sent)| *line == 1 && *sent == again),
        "continue-at-reset must fire on L1 after BuildUpgrade completes: {sent_after:?}"
    );

    // Part 2 (Finding #8): session is in RecoveryRequired from a prior
    // incompatible-build refusal with an unsent continue-at-reset wait. When
    // the reset timer fires, `continue_root -> resubmit -> start_upgrade_move`
    // starts BuildUpgrade without clobbering `account.moving`.
    let mut session = limited();
    session.messages(3_000);
    assert_eq!(session.continue_at_reset(2, 1), "accepted");
    session.send(
        4_000,
        TreeRequest::LineRefused {
            line: Session::line_of(0),
            reason: "the session cannot be reopened: session old was created by an incompatible build; start a new session (reconstruction: harness plan)".to_owned(),
            reseed: false,
            unrecoverable: false,
        },
    );
    // Fire the reset timer at 100_000ms -> starts BuildUpgrade and holds
    // `continue:<turn>` in `moving.waiting`!
    let at_reset = session.messages(100_000);
    assert_eq!(at_reset, [(0, Sent::Control("hold".to_owned()))]);
    session.held(1, &[]);
    let _ = session.messages(105_000);
    session.on(1, 1, Vec::new());
    let after = session.messages(110_000);
    assert!(
        after
            .iter()
            .any(|(line, sent)| *line == 1 && *sent == again),
        "continue_root must preserve BuildUpgrade move started by resubmit: {after:?}"
    );
}

/// Fix #2 (Tree side): When an account move is already active and `L0` sends
/// `LineRefused { reseed: true }`, `start_upgrade_move()` returns `false` and
/// the tree sends `LineControl::Release` to `L0` so `L0` clears its
/// `HOLDING_UPGRADE` marker instead of staying wedged against future `Recover`.
#[test]
fn account_move_beats_reseed_refusal_and_releases_source_line() {
    let mut session = limited();
    session.messages(3_000);
    assert_eq!(session.ask(2, choose(NEXT, Some(1))), "accepted");
    assert_eq!(
        session.messages(4_000),
        [(0, Sent::Control("hold".to_owned()))]
    );
    // While the account move is in flight, L0 sends a `LineRefused { reseed: true }`.
    session.send(
        4_500,
        TreeRequest::LineRefused {
            line: Session::line_of(0),
            reason: "incompatible build".to_owned(),
            reseed: true,
            unrecoverable: false,
        },
    );
    let sent = session.messages(5_000);
    assert!(
        sent.iter()
            .any(|(line, msg)| *line == 0 && *msg == Sent::Control("release".to_owned())),
        "tree must send Release when declining reseed so L0 clears HOLDING_UPGRADE: {sent:?}"
    );
}

#[test]
fn hand_over_drops_already_withdrawn_prompt_so_successor_never_executes_it() {
    let mut session = Session::new();
    session.fact(1_000, accepted("first", turn(1)));
    session.fact(
        1_001,
        ended(
            "first",
            turn(1),
            FeedTurnOutcome::Completed {
                finish: FinishReason::Stop,
            },
        ),
    );

    // Submit a prompt whose rejection/withdrawal already happened on the tree
    // before a delayed line hands it back in `HeldInput`.
    send(
        &session.tree,
        "home",
        2,
        root_submission("stale-cmd", "do not run"),
        2_000,
    );
    let deliveries = session.tree.alarm(3_000).unwrap();
    assert_eq!(deliveries.len(), 1);
    let rejected = fake_line(session.dir.path(), &deliveries[0], false, false);
    session.tree.acknowledge(&rejected, 3_001).unwrap();

    // Now start a BuildUpgrade on L0 and have L0 hand over both `stale-cmd`
    // (already withdrawn/rejected!) and a legitimate host wake (`jobs:1`).
    session.send(
        4_000,
        TreeRequest::LineRefused {
            line: Session::line_of(0),
            reason: "incompatible build".to_owned(),
            reseed: true,
            unrecoverable: false,
        },
    );
    assert_eq!(
        session.messages(5_000),
        [(0, Sent::Control("hold".to_owned()))]
    );
    session.send(
        5_100,
        TreeRequest::HeldInput {
            move_no: 1,
            input: HeldInput::Turn {
                command: "stale-cmd".to_owned(),
                revision: 1,
                text: "do not run".to_owned(),
                instruction: false,
                held: false,
            },
        },
    );
    session.send(
        5_150,
        TreeRequest::HeldInput {
            move_no: 1,
            input: HeldInput::Turn {
                command: "pruned-withdrawn-cmd".to_owned(),
                revision: 1,
                text: "already pruned".to_owned(),
                instruction: false,
                held: false,
            },
        },
    );
    session.send(
        5_200,
        TreeRequest::HeldInput {
            move_no: 1,
            input: HeldInput::Turn {
                command: "jobs:1".to_owned(),
                revision: 1,
                text: "a job ended".to_owned(),
                instruction: true,
                held: true,
            },
        },
    );
    let forwarded = session.messages(6_000);
    assert!(
        !forwarded
            .iter()
            .any(|(line, msg)| *line == 1 && *msg == Sent::Control("adopt stale-cmd".to_owned())),
        "withdrawn/rejected prompt must never be adopted onto L1: {forwarded:?}"
    );
    assert!(
        !forwarded.iter().any(|(line, msg)| *line == 1
            && *msg == Sent::Control("adopt pruned-withdrawn-cmd".to_owned())),
        "pruned/unknown non-instruction prompt must never be adopted onto L1: {forwarded:?}"
    );
    assert!(
        forwarded
            .iter()
            .any(|(line, msg)| *line == 1 && *msg == Sent::Control("adopt jobs:1".to_owned())),
        "legitimate host wake must still be adopted onto L1: {forwarded:?}"
    );
}
