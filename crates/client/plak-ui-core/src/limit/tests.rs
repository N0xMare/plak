//! One session whose account reached its limit, over a scripted host.

use plak_client::Body;
use plakd_wire_types::v14::{AnswerV14, AttachTranscript, HostFrame};
use serde_json::{Value, json};

use super::*;
use crate::open::tests::attached;
use crate::tests::{NOW, directory, row};
use crate::{Action, Change, Client, GroupBy, GroupKey, LinkEvent, Need, Session, Status};

const RESET: u64 = NOW + 7200;

/// The attention of a session that `claude/one` stopped.
fn stopped() -> Value {
    json!({"attention": [{"reason": "usage_limit", "account": "claude/one", "since": NOW - 60}]})
}

/// The limit that stopped turn `t`, with `changes`.
fn limit(changes: Value) -> Value {
    let mut limit = json!({"turn_id": "t", "since": NOW - 60, "resets_at": RESET,
        "alternatives": ["claude/two"]});
    let Value::Object(changes) = changes else {
        panic!("changes are an object");
    };
    limit.as_object_mut().unwrap().extend(changes);
    json!({"limit": limit})
}

#[derive(Default)]
struct App {
    client: Client,
    /// The requests asked for and not taken yet.
    asked: Vec<(Ticket, Value)>,
    calls: Vec<(Ticket, String)>,
    attachment: u64,
}

impl App {
    /// Session `a` is open and idle, and its host tells of accounts.
    fn open() -> Self {
        let mut app = Self::default();
        app.connect(&[v14::ROOT_ACCOUNT_CAP]);
        app.act(directory(true, vec![row("a", stopped())]));
        app.act(Action::Open("a".into()));
        app.attach();
        app
    }

    /// [`App::open`], stopped by a limit with `changes`.
    fn limited(changes: Value) -> Self {
        let mut app = Self::open();
        app.tell(limit(changes));
        app
    }

    fn connect(&mut self, caps: &[&str]) {
        let caps = caps.iter().map(|cap| (*cap).to_owned()).collect();
        self.act(Action::Link(LinkEvent::Connected(caps)));
        let (ticket, _) = self.asked.remove(0);
        self.answer(ticket, Ok(accepted()));
    }

    fn attach(&mut self) {
        self.attachment += 1;
        let (ticket, op) = self.asked.remove(0);
        assert_eq!(op["op"], "attach");
        let attached = AnswerV14::Attached {
            attachment: self.attachment,
            transcript: AttachTranscript::FirstPage,
        };
        self.answer(ticket, Ok(Answer::V14(attached)));
        self.frame(json!({"frame": "snapshot", "attachment": self.attachment,
            "scope": "root",
            "revision": {"host_generation": 1, "revision": 1, "token": "t"}, "part": 0,
            "last": true, "items": [], "has_older": false, "older_rows": 0, "older_bytes": 0,
            "live_rows": []}));
        self.observe(&json!({"kind": "set_busy", "body": false}));
    }

    fn act(&mut self, action: Action) -> Vec<Change> {
        let mut rest = Vec::new();
        for change in self.client.apply(action, NOW) {
            match change {
                Change::Request { ticket, op, .. } => {
                    self.asked.push((ticket, serde_json::to_value(op).unwrap()));
                }
                Change::Call { ticket, call } => self.calls.push((ticket, call.path)),
                change => rest.push(change),
            }
        }
        rest
    }

    fn frame(&mut self, frame: Value) -> Vec<Change> {
        let frame: HostFrame = serde_json::from_value(frame).unwrap();
        self.act(Action::Frame(frame))
    }

    fn observe(&mut self, observation: &Value) -> Vec<Change> {
        self.frame(
            json!({"frame": "event", "attachment": self.attachment, "seq": 1,
            "class": "state", "observation": observation, "blobs": []}),
        )
    }

    /// The host says how `claude/one` stands, with `changes`.
    fn tell(&mut self, changes: Value) -> Vec<Change> {
        let mut told = json!({"kind": "claude", "account": "claude/one"});
        let Value::Object(changes) = changes else {
            panic!("changes are an object");
        };
        told.as_object_mut().unwrap().extend(changes);
        self.observe(&json!({"kind": "root_account", "body": told}))
    }

    fn answer(&mut self, ticket: Ticket, answer: Result<Answer, NoAnswer>) -> Vec<Change> {
        let id = Some(7);
        self.act(Action::Answered { ticket, id, answer })
    }

    /// The user decides for `step` as things stand.
    fn choose(&mut self, step: AccountStep) -> Vec<Change> {
        let account = self.client.open().unwrap().account();
        let seen = account.map_or_default(RootAccount::seen);
        self.act(Action::Account(step, seen))
    }

    /// Asks for `step` and gives the request for it.
    fn step(&mut self, step: AccountStep) -> (Ticket, Value) {
        assert_eq!(self.choose(step), [Change::Account]);
        assert_eq!(self.asked.len(), 1, "{:?}", self.asked);
        self.asked.remove(0)
    }

    fn account(&self) -> &RootAccount {
        self.client.open().unwrap().account().unwrap()
    }

    fn problem(&self) -> Option<(AccountStep, Cause)> {
        let problem = self.account().problem()?;
        Some((problem.step.clone(), problem.cause.clone()))
    }

    fn session(&self) -> &Session {
        self.client.sessions().get("a").unwrap()
    }

    /// What the gateway tells of `accounts` and their limits, which it cannot
    /// read where they are null. `claude/out` needs a login.
    fn accounts(&mut self, accounts: &[(&str, Value)]) {
        self.act(Action::LoadAccounts);
        let row = |name: &str| {
            let provider = name.split('/').next();
            let (status, ready) = match name {
                "claude/out" => ("login_required", false),
                _ => ("ready", true),
            };
            json!({"account": name, "provider": provider, "status": status, "ready": ready})
        };
        let rows: Vec<_> = accounts.iter().map(|(name, _)| row(name)).collect();
        self.called(
            "accounts",
            Ok(json!({"gateway": "reachable", "accounts": rows})),
        );
        for (name, meters) in accounts {
            let mut row = row(name);
            row["allowance"] = json!({"kind": "meters", "meters": meters});
            let answer = match meters {
                Value::Null => Err(NoAnswer::Refused("no answer".into())),
                _ => Ok(json!({"account": row})),
            };
            self.called(name, answer);
        }
    }

    /// Answers the call whose path ends with `route`.
    fn called(&mut self, route: &str, answer: Result<Value, NoAnswer>) {
        let mut calls = self.calls.iter();
        let at = calls.position(|(_, path)| path.ends_with(route)).unwrap();
        let (ticket, _) = self.calls.remove(at);
        let answer = answer.map(|value| Body {
            value,
            revision: None,
        });
        self.act(Action::Called { ticket, answer });
    }

    /// Each account it can move to and what is said to be left.
    fn choices(&self) -> Vec<(String, String)> {
        let left = |left| match left {
            Left::Percent(left) => format!("{left}%"),
            Left::Nothing(limit) => format!("no {}", limit.label),
            Left::Unread => "unread".into(),
            Left::Unknown => "unknown".into(),
        };
        let choices = self.client.choices(NOW).into_iter();
        choices
            .map(|choice| {
                let without = choice.without.iter().map(|group| format!(" -{group}"));
                let left = left(choice.left) + &without.collect::<String>();
                (choice.name.into(), left)
            })
            .collect()
    }
}

fn accepted() -> Answer {
    Answer::Wire(wire::Answer::Accepted { duplicate: false })
}

fn move_to(account: &str) -> AccountStep {
    AccountStep::Move(account.into())
}

fn meter(label: &str, left: u8, resets_at: u64) -> Value {
    let at = time::OffsetDateTime::from_unix_timestamp(i64::try_from(resets_at).unwrap()).unwrap();
    let at = format!("{}T{}Z", at.date(), {
        let (h, m, s) = at.to_hms();
        format!("{h:02}:{m:02}:{s:02}")
    });
    json!({"label": label, "percent_left": left, "resets_at": at})
}

fn group(name: &str, left: u8) -> Value {
    json!({"label": "Weekly limit", "group": name, "percent_left": left})
}

fn listed(choices: &[(&str, &str)]) -> Vec<(String, String)> {
    let own = |(name, left): &(&str, &str)| ((*name).to_owned(), (*left).to_owned());
    choices.iter().map(own).collect()
}

#[test]
fn a_host_that_does_not_tell_of_accounts_has_none_to_decide_about() {
    let mut app = App::open();
    assert!(app.client.open().unwrap().account().is_none());
    assert_eq!(app.choose(AccountStep::Wait), []);
    assert_eq!(app.asked.len(), 0);
    app.tell(limit(json!({})));
    assert_eq!(app.account().name(), "claude/one");

    // The same session on a host that was replaced by an older one.
    app.connect(&[]);
    assert!(app.client.open().unwrap().account().is_none());
    assert_eq!(app.choices(), listed(&[]));
}

#[test]
fn a_wait_names_the_stopped_turn_and_can_be_taken_back() {
    let mut app = App::limited(json!({}));
    let limited = Standing::Limited {
        resets_at: Some(RESET),
    };
    assert_eq!(app.account().standing(), limited);
    let (ticket, op) = app.step(AccountStep::Wait);
    assert_eq!(
        op,
        json!({"op": "continue_at_reset", "attachment": 1, "turn_id": "t"})
    );
    // Until the host answered and told, nothing is asked for twice.
    for step in [AccountStep::Wait, move_to("claude/two")] {
        assert!(app.account().busy());
        assert_eq!(app.choose(step), []);
    }
    app.answer(ticket, Ok(accepted()));
    assert!(app.account().busy(), "it did not say that it waits");
    app.tell(limit(json!({"continue_at": RESET + 5})));
    let waits = Standing::Waits { until: RESET + 5 };
    assert_eq!(
        (app.account().standing(), app.account().busy()),
        (waits, false)
    );
    assert_eq!(app.choose(AccountStep::Wait), []);

    let (ticket, op) = app.step(AccountStep::Cancel);
    assert_eq!(
        op,
        json!({"op": "cancel_continue", "attachment": 1, "turn_id": "t"})
    );
    // The host can tell before it answers.
    app.tell(limit(json!({})));
    assert!(app.account().busy());
    app.answer(ticket, Ok(accepted()));
    assert_eq!(
        (app.account().standing(), app.account().busy()),
        (limited, false)
    );
    assert_eq!(app.choose(AccountStep::Cancel), []);
    assert_eq!(app.problem(), None);
    assert_eq!(app.asked.len(), 0);
}

#[test]
fn a_move_goes_on_with_a_stopped_turn_and_says_where_it_goes_until_it_is_there() {
    for (told, turn) in [(limit(json!({})), Some("t")), (json!({}), None)] {
        let mut app = App::open();
        app.tell(told);
        assert_eq!(app.choose(move_to("claude/one")), []);
        let (ticket, op) = app.step(move_to("claude/two"));
        let mut asked = json!({"op": "move_root_account", "attachment": 1,
            "from": "claude/one", "to": "claude/two"});
        if let Some(turn) = turn {
            asked["turn_id"] = json!(turn);
        }
        assert_eq!(op, asked);
        let moves = Standing::Moves { to: "claude/two" };
        assert_eq!(
            (app.account().standing(), app.account().busy()),
            (moves, true)
        );
        app.answer(ticket, Ok(accepted()));
        app.tell(json!({"moving_to": "claude/two"}));
        assert_eq!(
            (app.account().standing(), app.account().busy()),
            (moves, true)
        );
        assert_eq!(app.choose(move_to("claude/three")), []);
        app.tell(json!({"account": "claude/two"}));
        assert_eq!(app.account().standing(), Standing::Free);
        assert_eq!((app.account().name(), app.problem()), ("claude/two", None));
    }
}

#[test]
fn a_decision_about_what_no_longer_stands_is_not_asked_for() {
    for (step, waits) in [
        (AccountStep::Wait, Value::Null),
        (AccountStep::Cancel, json!(RESET)),
        (move_to("claude/two"), Value::Null),
    ] {
        let later = limit(json!({"turn_id": "later", "continue_at": waits}));
        let moved = json!({"account": "claude/three"});
        for now in [later, moved, json!({})] {
            let mut app = App::limited(json!({"continue_at": waits}));
            let seen = app.account().seen();
            app.tell(now.clone());
            assert_eq!(app.act(Action::Account(step.clone(), seen)), [], "{now}");
            assert_eq!(app.asked.len(), 0);
        }
    }
    // What is told again without a change of either is still the same.
    let mut app = App::limited(json!({}));
    let seen = app.account().seen();
    app.tell(limit(json!({"alternatives": []})));
    app.act(Action::Account(move_to("claude/two"), seen));
    assert_eq!(app.asked.len(), 1);
}

#[test]
fn a_move_that_the_host_gives_up_is_told_and_can_be_tried_again() {
    let failed = Some((move_to("claude/two"), Cause::GivenUp));
    let mut app = App::limited(json!({}));
    let (ticket, _) = app.step(move_to("claude/two"));
    app.answer(ticket, Ok(accepted()));
    app.tell(json!({"moving_to": "claude/two"}));
    app.tell(limit(json!({})));
    assert_eq!(app.problem(), failed);
    assert!(!app.account().busy());

    // One given up before the host told that it moves, in either order.
    for told_first in [true, false] {
        let (ticket, _) = app.step(move_to("claude/two"));
        assert_eq!(app.problem(), None);
        if told_first {
            app.tell(limit(json!({})));
            app.answer(ticket, Ok(accepted()));
        } else {
            app.answer(ticket, Ok(accepted()));
            app.tell(limit(json!({})));
        }
        assert_eq!(app.problem(), failed, "{told_first}");
    }
    // Another device's, which this one only followed.
    let mut app = App::limited(json!({}));
    app.tell(json!({"moving_to": "claude/two"}));
    app.tell(limit(json!({})));
    assert_eq!(app.problem(), failed);
}

#[test]
fn a_refused_step_says_why_in_words_and_another_can_follow() {
    let mut app = App::limited(json!({}));
    let refusal = |reason: Value| {
        let refusal = json!({"refusal": "account_choice_refused", "reason": reason});
        let refusal = Refusal(serde_json::from_value(refusal).unwrap());
        NoAnswer::from(plak_client::Error::Refused(refusal))
    };
    for (reason, said) in [
        (
            json!({"refusal": "failed", "reason": "`npm run dev` still runs"}),
            "`npm run dev` still runs",
        ),
        (
            json!({"refusal": "root_busy"}),
            "the agent is working; stop its turn or wait for its end",
        ),
        (
            json!({"refusal": "account_choice_invalid", "kind": "claude",
                "account": "claude/two", "reason": "login required"}),
            "claude/two cannot be used: login required",
        ),
        (
            json!({"refusal": "no_failed_turn"}),
            "another turn came after the stopped one",
        ),
    ] {
        let (ticket, _) = app.step(move_to("claude/two"));
        let answer = refusal(reason);
        assert_eq!(answer, NoAnswer::Refused(said.into()));
        assert_eq!(app.answer(ticket, Err(answer)), [Change::Account]);
        assert_eq!(
            app.problem(),
            Some((move_to("claude/two"), Cause::Refused(said.into())))
        );
        assert!(!app.account().busy());
    }
    let mut dismiss = || app.choose(AccountStep::Dismiss);
    assert_eq!([dismiss(), dismiss()], [vec![Change::Account], vec![]]);
    assert_eq!(app.problem(), None);
    let (ticket, _) = app.step(AccountStep::Wait);
    let answer = refusal(json!({"refusal": "root_busy"}));
    app.answer(ticket, Err(answer));
    assert!(app.problem().is_some());
    app.tell(limit(json!({"alternatives": []})));
    assert_eq!(app.problem(), None, "it stands differently now");
}

#[test]
fn a_cancel_without_an_answer_may_be_done_and_a_refused_one_is_not() {
    let late = NoAnswer::Unknown("timed out waiting for the answer".into());
    let refused = NoAnswer::Refused("no".into());
    for (answer, cause) in [
        (Some(Err(late)), Cause::Unanswered),
        (Some(Ok(attached(1))), Cause::Unanswered),
        (None, Cause::Unanswered),
        (Some(Err(refused)), Cause::Refused("no".into())),
    ] {
        let mut app = App::limited(json!({"continue_at": RESET}));
        let (ticket, _) = app.step(AccountStep::Cancel);
        match answer {
            Some(answer) => app.answer(ticket, answer),
            None => app.act(Action::Link(LinkEvent::Lost("cut".into()))),
        };
        assert_eq!(app.problem(), Some((AccountStep::Cancel, cause)));
        // The host's word that the wait is over settles it.
        if app.client.open().unwrap().live().is_some() {
            app.tell(limit(json!({})));
            assert_eq!(app.problem(), None);
        }
    }
}

#[test]
fn a_step_that_was_asked_when_the_connection_ended_is_settled_by_the_next_one() {
    let lost = || Action::Link(LinkEvent::Lost("cut".into()));
    let unanswered = Some((AccountStep::Wait, Cause::Unanswered));
    for (told, problem) in [
        (limit(json!({})), unanswered.clone()),
        (limit(json!({"continue_at": RESET})), None),
    ] {
        let mut app = App::limited(json!({}));
        let (ticket, _) = app.step(AccountStep::Wait);
        let changes = app.act(lost());
        assert!(changes.contains(&Change::Account));
        assert_eq!(app.problem(), unanswered);
        // How it stood stays in sight, and nothing can be asked.
        assert_eq!(app.account().name(), "claude/one");
        app.choose(move_to("claude/two"));
        let unloaded = Cause::Refused("the session is not loaded".into());
        assert_eq!(app.problem(), Some((move_to("claude/two"), unloaded)));
        assert_eq!(app.asked.len(), 0);
        // The late answer is for nobody.
        assert_eq!(app.answer(ticket, Ok(accepted())), []);

        let mut app = App::limited(json!({}));
        app.step(AccountStep::Wait);
        app.act(lost());
        app.connect(&[v14::ROOT_ACCOUNT_CAP]);
        app.attach();
        app.tell(told);
        assert_eq!(app.problem(), problem);
    }
}

/// How a step ends without an answer: none in time, another one than its own,
/// or the end of the connection.
fn lose(app: &mut App, ticket: Ticket, how: usize) {
    let late = NoAnswer::Unknown("timed out waiting for the answer".into());
    match how {
        0 => app.answer(ticket, Err(late)),
        1 => app.answer(ticket, Ok(attached(1))),
        _ => app.act(Action::Link(LinkEvent::Lost("cut".into()))),
    };
}

/// `step` as asked for when things stood as in `stood`, its answer lost and the
/// next states told, in either order, and in the end on a new connection.
fn lost(stood: &Value, step: &AccountStep, told: &[Value], how: usize, told_first: bool) -> App {
    let mut app = App::open();
    app.tell(stood.clone());
    let (ticket, _) = app.step(step.clone());
    let (before, after) = if told_first {
        (told, &told[told.len() - 1..])
    } else {
        (&[][..], told)
    };
    for told in before {
        app.tell(told.clone());
    }
    lose(&mut app, ticket, how);
    if how == 2 {
        app.connect(&[v14::ROOT_ACCOUNT_CAP]);
        app.attach();
    }
    for told in after {
        app.tell(told.clone());
    }
    app
}

/// Every way to lose an answer, before and after the next state.
fn losses() -> impl Iterator<Item = (usize, bool)> {
    (0..3).flat_map(|how| [(how, true), (how, false)])
}

#[test]
fn a_step_that_happened_or_was_replaced_is_not_in_doubt_when_its_answer_is_lost() {
    let limited = || limit(json!({}));
    let waits = || limit(json!({"continue_at": RESET}));
    let later = || limit(json!({"turn_id": "later"}));
    let on = |account| json!({"account": account});
    let moving = || json!({"moving_to": "claude/two"});
    let two = || move_to("claude/two");
    for (stood, step, told) in [
        (limited(), AccountStep::Wait, waits()),
        // The reset was over, so it went on at once, and met the next limit.
        (limited(), AccountStep::Wait, json!({})),
        (limited(), AccountStep::Wait, later()),
        (limited(), AccountStep::Wait, on("claude/three")),
        (waits(), AccountStep::Cancel, limited()),
        (waits(), AccountStep::Cancel, json!({})),
        (limited(), two(), on("claude/two")),
        (limited(), two(), moving()),
        (json!({}), two(), on("claude/two")),
        (json!({}), two(), moving()),
        // Another device went on with something else.
        (limited(), two(), json!({})),
        (limited(), two(), later()),
        (limited(), two(), on("claude/three")),
        (json!({}), two(), later()),
    ] {
        for (how, first) in losses() {
            let app = lost(&stood, &step, std::slice::from_ref(&told), how, first);
            assert_eq!(app.problem(), None, "{step:?} {told} {how} {first}");
        }
    }
}

#[test]
fn a_step_that_the_host_did_not_show_stays_in_doubt_whatever_else_changes() {
    let waits = limit(json!({"continue_at": RESET}));
    // The same again, and with a change that says nothing about the step.
    let others = json!({"alternatives": []});
    let waits_on = json!({"alternatives": [], "continue_at": RESET});
    let waits_later = json!({"continue_at": RESET + 5});
    let elsewhere = json!({"moving_to": "claude/three"});
    for (stood, step, told) in [
        (limit(json!({})), AccountStep::Wait, limit(others.clone())),
        (waits.clone(), AccountStep::Cancel, limit(waits_on)),
        (waits, AccountStep::Cancel, limit(waits_later)),
        (limit(json!({})), move_to("claude/two"), limit(others)),
        (json!({}), move_to("claude/two"), elsewhere),
    ] {
        for told in [&stood, &told] {
            for (how, first) in losses() {
                let app = lost(&stood, &step, std::slice::from_ref(told), how, first);
                let doubt = Some((step.clone(), Cause::Unanswered));
                assert_eq!(app.problem(), doubt, "{told} {how} {first}");
            }
        }
    }
}

#[test]
fn a_move_that_the_host_gave_up_is_told_so_when_its_answer_is_lost() {
    let given_up = Some((move_to("claude/two"), Cause::GivenUp));
    let stood = limit(json!({}));
    let told = [json!({"moving_to": "claude/two"}), stood.clone()];
    for (how, first) in losses() {
        let app = lost(&stood, &move_to("claude/two"), &told, how, first);
        assert_eq!(app.problem(), given_up, "{how} {first}");
    }
}

#[test]
fn a_step_in_doubt_that_is_asked_for_again_stays_so_until_its_answer() {
    let waits = limit(json!({"continue_at": RESET}));
    let doubt = Some((AccountStep::Cancel, Cause::Unanswered));
    let again = || {
        let mut app = App::limited(json!({"continue_at": RESET}));
        let (ticket, _) = app.step(AccountStep::Cancel);
        lose(&mut app, ticket, 0);
        let (ticket, _) = app.step(AccountStep::Cancel);
        app.tell(waits.clone());
        assert_eq!(app.problem(), doubt);
        (app, ticket)
    };
    let (mut app, ticket) = again();
    app.answer(ticket, Ok(accepted()));
    assert_eq!(app.problem(), None);
    let (mut app, ticket) = again();
    app.answer(ticket, Err(NoAnswer::Refused("no".into())));
    let refused = Some((AccountStep::Cancel, Cause::Refused("no".into())));
    assert_eq!(app.problem(), refused);
    let (mut app, ticket) = again();
    lose(&mut app, ticket, 2);
    assert_eq!(app.problem(), doubt);
}

#[test]
fn a_problem_tells_what_its_step_was_about() {
    let refused = || Err(NoAnswer::Refused("no".into()));
    let mut app = App::limited(json!({}));
    let seen = app.account().seen();
    let (ticket, _) = app.step(move_to("claude/two"));
    app.tell(json!({}));
    app.answer(ticket, refused());
    assert_eq!(app.account().problem().unwrap().seen, seen);
    assert_ne!(app.account().seen(), seen);
    // Given up, and another turn ended since then.
    let mut app = App::limited(json!({}));
    let mut moving = limit(json!({}));
    moving["moving_to"] = json!("claude/two");
    app.tell(moving);
    app.tell(json!({}));
    assert_eq!(app.account().problem().unwrap().seen, seen);
    assert_ne!(app.account().seen(), seen);
}

#[test]
fn a_message_waits_in_the_queue_while_the_session_waits_or_moves() {
    let send = || Action::Send {
        text: "go on".into(),
        images: Vec::new(),
        steer: false,
    };
    let mode = |app: &mut App| {
        app.act(send());
        let (_, op) = app.asked.pop().unwrap();
        op["intent"]["kind"].as_str().unwrap().to_owned()
    };
    // With a limit and nothing decided the user can still try it.
    assert_eq!(mode(&mut App::limited(json!({}))), "prompt");
    let waits = json!({"continue_at": RESET});
    assert_eq!(mode(&mut App::limited(waits)), "follow_up");
    let mut app = App::open();
    app.tell(json!({"moving_to": "claude/two"}));
    assert_eq!(mode(&mut app), "follow_up");
    // Also before the host tells of the step it took: a prompt would end the
    // wait.
    for step in [AccountStep::Wait, move_to("claude/two")] {
        let mut app = App::limited(json!({}));
        let (ticket, _) = app.step(step);
        app.answer(ticket, Ok(accepted()));
        assert_eq!(mode(&mut app), "follow_up");
    }
}

/// The host could take the message first and run it on the account that the user
/// leaves.
#[test]
fn a_message_goes_only_after_the_answer_to_a_step() {
    let answers = [
        (Ok(accepted()), "follow_up"),
        (Err(NoAnswer::Refused("no".into())), "prompt"),
        (Err(NoAnswer::Unknown("timed out".into())), "prompt"),
    ];
    for told in [limit(json!({})), json!({})] {
        for (answer, mode) in answers.clone() {
            let mut app = App::open();
            app.tell(told.clone());
            let (ticket, _) = app.step(move_to("claude/two"));
            app.act(Action::Send {
                text: "go on".into(),
                images: Vec::new(),
                steer: false,
            });
            // Nor when a turn of another device comes and goes meanwhile.
            for busy in [true, false] {
                app.observe(&json!({"kind": "set_busy", "body": busy}));
            }
            assert_eq!(app.asked, []);
            app.answer(ticket, answer);
            let (_, op) = app.asked.pop().unwrap();
            assert_eq!(op["intent"]["kind"], mode, "{told}");
            assert_eq!(app.asked, []);
        }
    }
}

#[test]
fn the_list_shows_a_session_that_waits_as_one_that_needs_nobody() {
    let mut app = App::limited(json!({}));
    let limit_of = Need::UsageLimit {
        account: "claude/one",
    };
    assert_eq!(app.session().need(), Some(limit_of));
    let waits = limit(json!({"continue_at": RESET}));
    assert!(app.tell(waits.clone()).contains(&Change::Sessions));
    let shows = |app: &App| {
        let session = app.session();
        (
            session.status,
            session.need().is_some(),
            session.continues_at,
        )
    };
    assert_eq!(shows(&app), (Status::Idle, false, Some(RESET)));
    // Its row comes again, and what else it needs still counts.
    let mut other = stopped();
    let offline = json!({"reason": "runner_unavailable", "since": NOW});
    other["attention"].as_array_mut().unwrap().push(offline);
    app.act(directory(false, vec![row("a", stopped())]));
    assert_eq!(shows(&app), (Status::Idle, false, Some(RESET)));
    app.act(directory(false, vec![row("a", other)]));
    assert_eq!(app.session().need(), Some(Need::MachineOffline));

    // A week is a long time to wait, and it is still not forgotten.
    let mut old = stopped();
    old["updated_at"] = json!(1);
    app.act(directory(true, vec![row("a", old), row("b", json!({}))]));
    app.act(Action::GroupBy(GroupBy::Status));
    let groups = app.client.sessions().groups().unwrap().iter();
    let keys: Vec<_> = groups.map(|group| group.key.clone()).collect();
    assert_eq!(keys, [GroupKey::Status(Status::Idle)]);

    // The row did not say that it waits, so only the open session did.
    assert!(
        app.act(Action::Open("b".into()))
            .contains(&Change::Sessions)
    );
    assert_eq!(app.session().need(), Some(limit_of));
    assert_eq!(app.session().continues_at, None);
}

#[test]
fn a_session_that_no_longer_waits_is_told_as_one_that_needs_the_user() {
    let mut app = App::limited(json!({"continue_at": RESET}));
    // Its row is the same all along.
    let same = || directory(false, vec![row("a", stopped())]);
    app.act(same());
    app.tell(limit(json!({})));
    let changes = app.act(same());
    let [Change::Wait { ticket, .. }] = changes[..] else {
        panic!("{changes:?}");
    };
    let changes = app.act(Action::Waited(ticket));
    let [Change::AskToTell(notice)] = &changes[..] else {
        panic!("{changes:?}");
    };
    assert_eq!(notice.sessions[0].row.session, "a");
}

#[test]
fn a_row_says_itself_that_its_session_waits() {
    let mut app = App::open();
    let mut waits = stopped();
    waits["attention"][0]["continue_at"] = json!(RESET);
    app.act(directory(false, vec![row("b", waits.clone())]));
    let shown = |app: &App| {
        let session = app.client.sessions().get("b").unwrap();
        (session.status, session.continues_at)
    };
    assert_eq!(shown(&app), (Status::Idle, Some(RESET)));
    // It can move later, and end.
    waits["attention"][0]["continue_at"] = json!(RESET + 60);
    app.act(directory(false, vec![row("b", waits.clone())]));
    assert_eq!(shown(&app), (Status::Idle, Some(RESET + 60)));
    // What else it waits for still needs the user.
    let approval = json!({"reason": "approval_needed", "since": NOW});
    waits["attention"].as_array_mut().unwrap().push(approval);
    app.act(directory(false, vec![row("b", waits)]));
    assert_eq!(shown(&app), (Status::NeedsYou, Some(RESET + 60)));
    let session = app.client.sessions().get("b").unwrap();
    assert_eq!(session.need(), Some(Need::Approval));
    app.act(directory(false, vec![row("b", stopped())]));
    assert_eq!(shown(&app), (Status::NeedsYou, None));
}

#[test]
fn accounts_with_most_left_come_first_and_used_up_ones_last() {
    let names = ["claude/used", "claude/low", "claude/unread", "claude/high"];
    let mut app = App::limited(json!({"alternatives": names}));
    assert_eq!(app.choices()[0].1, "unknown", "nobody asked");
    app.act(Action::LoadAccounts);
    assert!(app.choices().iter().all(|(_, left)| left == "unread"));
    app.client = std::mem::take(&mut App::limited(json!({"alternatives": names})).client);
    app.calls.clear();
    let day = NOW + 86_400;
    app.accounts(&[
        (
            "claude/used",
            // Which one is free last says when it can be used.
            json!([meter("5h limit", 0, RESET), meter("Weekly limit", 0, day)]),
        ),
        (
            "claude/low",
            json!([meter("5h limit", 66, RESET), meter("Weekly limit", 8, day)]),
        ),
        (
            "claude/high",
            json!([
                meter("5h limit", 40, RESET),
                group("Opus", 0),
                group("Sonnet", 3)
            ]),
        ),
        ("claude/unread", Value::Null),
        // Of another provider, and the one that it runs on.
        ("codex", json!([meter("5h limit", 99, RESET)])),
        ("claude/one", json!([meter("5h limit", 0, RESET)])),
    ]);
    assert_eq!(
        app.choices(),
        listed(&[
            ("claude/high", "40% -Opus"),
            ("claude/low", "8%"),
            ("claude/unread", "unknown"),
            ("claude/used", "no Weekly limit"),
        ])
    );
}

#[test]
fn what_the_gateway_lists_replaces_what_the_host_named_with_the_limit() {
    // The host had not heard of its gateway when it told of the limit.
    let mut app = App::limited(json!({"alternatives": []}));
    assert_eq!(app.choices(), listed(&[]));
    let two = json!([meter("5h limit", 73, RESET)]);
    app.accounts(&[("claude/two", two.clone()), ("claude/out", json!([]))]);
    assert_eq!(app.choices(), listed(&[("claude/two", "73%")]));
    // One that it named needs a login by now.
    let mut app = App::limited(json!({"alternatives": ["claude/two", "claude/out"]}));
    assert_eq!(app.choices().len(), 2);
    app.accounts(&[("claude/two", two), ("claude/out", json!([]))]);
    assert_eq!(app.choices(), listed(&[("claude/two", "73%")]));

    // A gateway that cannot list them says nothing about them, and one that
    // lists none says that there are none, also once it is gone again.
    let mut app = App::limited(json!({}));
    let named = listed(&[("claude/two", "unknown")]);
    let gone = json!({"gateway": "unreachable", "accounts": null});
    for (told, choices) in [
        (gone.clone(), &named[..]),
        (json!({"gateway": "reachable", "accounts": []}), &[]),
        (gone, &[]),
    ] {
        app.act(Action::RefreshAccounts(None));
        app.called("accounts", Ok(told.clone()));
        assert_eq!(app.choices(), choices, "{told}");
    }
}

#[test]
fn a_limit_that_reset_since_it_was_read_is_not_used_up() {
    let mut app = App::limited(json!({}));
    app.accounts(&[(
        "claude/two",
        json!([
            meter("5h limit", 0, NOW),
            meter("Weekly limit", 30, NOW + 9)
        ]),
    )]);
    assert_eq!(app.choices(), listed(&[("claude/two", "30%")]));
}

#[test]
fn without_a_limit_the_usable_accounts_of_the_provider_are_offered() {
    let mut app = App::open();
    app.tell(json!({}));
    app.accounts(&[
        ("claude", json!([meter("5h limit", 20, RESET)])),
        ("claude/one", json!([])),
        ("claude/out", json!([])),
        ("codex", json!([])),
    ]);
    assert_eq!(app.choices(), listed(&[("claude", "20%")]));
}

#[test]
fn an_account_with_less_than_one_percent_left_can_go_on() {
    let mut app = App::limited(json!({}));
    let mut nearly = meter("5h limit", 0, RESET);
    nearly["percent_used"] = json!(99);
    app.accounts(&[
        ("claude/two", json!([nearly])),
        ("claude/one", json!([nearly])),
    ]);
    assert_eq!(app.client.choices(NOW)[0].left, Left::Percent(0));
    assert_eq!(app.client.reached(), None, "nor did it stop a session");
}

#[test]
fn the_limit_that_stopped_it_is_named_only_without_a_doubt() {
    let week = NOW + 500_000;
    let five = |resets_at| meter("5h limit", 0, resets_at);
    let weekly = |left| meter("Weekly limit", left, week);
    let resets = json!({"resets_at": RESET});
    let unknown = json!({"resets_at": null});
    for (changes, meters, name) in [
        (
            &resets,
            json!([five(RESET + 40), weekly(41)]),
            Some("5h limit"),
        ),
        // Both are used up: the host's time tells which.
        (&resets, json!([five(RESET), weekly(0)]), Some("5h limit")),
        (&resets, json!([five(RESET + 4000), weekly(41)]), None),
        (&resets, json!([meter("5h limit", 1, RESET)]), None),
        (&unknown, json!([five(RESET), weekly(41)]), Some("5h limit")),
        (&unknown, json!([five(RESET), weekly(0)]), None),
    ] {
        let mut app = App::limited(changes.clone());
        assert_eq!(app.client.reached(), None, "nothing is read yet");
        app.accounts(&[("claude/one", meters.clone())]);
        let reached = app.client.reached().map(|limit| &*limit.label);
        assert_eq!(reached, name, "{changes} {meters}");
    }
}
