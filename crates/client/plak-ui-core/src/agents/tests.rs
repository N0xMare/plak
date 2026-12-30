//! The sub-agents of one session over a scripted host.

use std::time::Duration;

use plak_client::{Call, Skipped};
use plakd_wire_types::observation::ObservationClass;
use plakd_wire_types::v14::{
    AgentActivity, AgentTranscriptStream, Baseline, HistoryCursor, PageItem, RetainedRevision,
};
use plakd_wire_types::views::TreeView;
use plakd_wire_types::views::transcript::{Lane, TranscriptRow, TranscriptScope};
use plakd_wire_types::wire::{self, FramedTranscriptRow};
use serde_json::{Value, json};

use super::*;
use crate::tests::{NOW, directory, row};
use crate::{Action, Client, Entry, LinkEvent, Load, Older, SendState};

fn key(anchor: u64) -> RowKey {
    RowKey::new(anchor, Lane::Runtime, 0)
}

const LIVE: RowKey = RowKey::new(1 << 63, Lane::Runtime, 0);

fn draft(frame: HostFrameV14) -> Action {
    Action::Frame(HostFrame::Draft(Box::new(frame)))
}

fn event(observation: v14::Observation) -> Action {
    draft(HostFrameV14::Event {
        attachment: 1,
        seq: 1,
        class: ObservationClass::State,
        observation: Box::new(observation),
        client_id: None,
        blobs: Vec::new(),
    })
}

fn scope(agent: Option<&str>) -> TranscriptScope {
    agent.map_or(TranscriptScope::Root, |agent| {
        TranscriptScope::Agent(agent.into())
    })
}

/// The newest rows of a transcript, with older ones before them on the host.
fn page(agent: Option<&str>, revision: u64, rows: &[(u64, TranscriptRow)]) -> Action {
    draft(HostFrameV14::Snapshot(Baseline {
        attachment: 1,
        scope: scope(agent),
        revision: RetainedRevision {
            host_generation: 1,
            revision,
            token: "t".into(),
        },
        part: 0,
        last: true,
        items: items(rows),
        has_older: true,
        older_rows: 5,
        older_bytes: 0,
        older_cursor: Some(HistoryCursor("before".into())),
        live_rows: Vec::new(),
    }))
}

fn items(rows: &[(u64, TranscriptRow)]) -> Vec<PageItem> {
    let item = |(at, row): &(u64, TranscriptRow)| PageItem {
        key: key(*at),
        row: FramedTranscriptRow(row.clone()),
        truncated_bytes: None,
        origin: None,
        turn: None,
    };
    rows.iter().map(item).collect()
}

/// The older page that request `id` asked for.
fn history(id: u64, text: &str) -> Action {
    draft(HostFrameV14::HistoryPage {
        attachment: 1,
        id,
        part: 0,
        last: true,
        items: items(&[(1, TranscriptRow::user(text))]),
        has_older: false,
        older_rows: 0,
        older_bytes: 0,
        older_cursor: None,
    })
}

fn node(id: &str, parent: Option<&str>, changes: Value) -> Value {
    let mut node = json!({"runner": {"name": "mac", "runner_id": "m"}, "agent_id": id,
        "parent_agent_id": parent, "depth": 0, "status": "running", "attempt_status": "running",
        "attempt_seq": 1, "attempt_id": format!("{id}/a1"), "attempts": [1], "tier": null,
        "description": "", "prompt": "", "workspace_path": "", "workspace_mode": "inherit",
        "workspace_status": null, "candidate_id": null, "blocked": null, "usage": null,
        "active_turn": true, "live_progress": null, "unread_mail": 0, "has_session": true,
        "template": "builder", "model_account": "claude/one", "model_tuple": "opus",
        "model_effort": "high", "turns": 1, "started_at_unix": NOW - 60, "ended_at_unix": null,
        "fault": null, "recovery_abandoned": false, "waiting_on": null,
        "dormancy": {"parked": false, "conversation_retired": false,
            "workspace_reclaimed": false, "closed": false},
        "interrupt_cause": null, "continuation": null});
    let Value::Object(changes) = changes else {
        panic!("changes are an object");
    };
    node.as_object_mut().unwrap().extend(changes);
    node
}

fn ended(seconds_ago: u64) -> Value {
    json!({"status": "completed", "attempt_status": "completed",
        "ended_at_unix": NOW - seconds_ago})
}

fn tree(mut nodes: Vec<Value>) -> Action {
    nodes.insert(0, node("a", None, json!({"attempt_status": null})));
    let tree = json!({"tree_id": "a", "revision": 1, "state": "live", "solicited": true,
        "nodes": nodes});
    let tree: TreeView = serde_json::from_value(tree).unwrap();
    let tree = SessionObservation::TopologyNavigatorSnapshot(tree);
    event(v14::Observation::unchanged(tree).unwrap())
}

fn progress(agent: &str, progress: Value) -> Action {
    let progress = serde_json::from_value(progress).unwrap();
    let all = vec![AgentActivity {
        agent: agent.into(),
        progress,
    }];
    event(v14::Observation::Draft(ObservationV14::AgentActivity(all)))
}

fn doing(activity: &str) -> Value {
    json!({"turn_id": "t1", "activity": activity, "credential_wait": null, "tool_calls": 0,
        "last_activity_unix_ms": null, "input_tokens": 0, "output_tokens": 0,
        "reasoning_tokens": 0, "cached_input_tokens": 0, "cache_write_tokens": 0})
}

fn live_text(agent: &str, offset: u64, text: &str) -> Action {
    let stream = AgentTranscriptStream {
        agent: agent.into(),
        row: LIVE,
        offset,
        end: offset + text.len() as u64,
        text: text.into(),
    };
    event(v14::Observation::Draft(
        ObservationV14::AgentTranscriptStream(stream),
    ))
}

/// A client with its host's side of the conversation.
#[derive(Default)]
pub(crate) struct App {
    pub(crate) client: Client,
    asked: Vec<(Ticket, Value)>,
    pub(crate) calls: Vec<(Ticket, Call)>,
    pub(crate) waits: Vec<(Ticket, Duration)>,
    /// How many entries the drawn list of the open sub-agent has.
    drawn: usize,
}

impl App {
    /// It has session `a` live, on a connection that numbers it 1.
    pub(crate) fn live() -> Self {
        let mut app = Self::default();
        app.act(directory(true, vec![row("a", json!({}))]));
        app.act(Action::Open("a".into()));
        app.connect();
        app
    }

    /// The host says where rows came from, but not a sub-agent's messages.
    pub(crate) fn connect(&mut self) {
        let caps = vec![v14::ROW_ORIGINS.to_owned()];
        self.act(Action::Link(LinkEvent::Connected(caps)));
        self.accept("enable_extensions");
        let attach = self.take("attach");
        let attached = v14::AnswerV14::Attached {
            attachment: 1,
            transcript: v14::AttachTranscript::FirstPage,
        };
        self.answer(attach, 1, Ok(Answer::V14(attached)));
        self.act(page(None, 1, &[(2, TranscriptRow::user("root"))]));
    }

    pub(crate) fn act(&mut self, action: Action) -> Vec<Change> {
        let mut rest = Vec::new();
        for change in self.client.apply(action, NOW) {
            match change {
                Change::Request { ticket, op, .. } => {
                    self.asked.push((ticket, serde_json::to_value(op).unwrap()));
                }
                Change::Call { ticket, call } => self.calls.push((ticket, call)),
                Change::Wait { ticket, time } => self.waits.push((ticket, time)),
                Change::Agent => {
                    self.drawn = 0;
                    rest.push(Change::Agent);
                }
                Change::AgentTranscript(splice) => {
                    self.drawn = self.drawn - splice.removed + splice.inserted;
                }
                change => rest.push(change),
            }
        }
        let open = self.client.agents().open();
        let entries = open.and_then(Open::entries).unwrap_or_default();
        assert_eq!(self.drawn, entries.len(), "a change was left out");
        rest
    }

    fn agent(&mut self, action: AgentAction) -> Vec<Change> {
        self.act(Action::Agent(action))
    }

    /// The name of what was asked for: the kind of an intent, or the request.
    fn name(op: &Value) -> &str {
        op["intent"]["kind"].as_str().or(op["op"].as_str()).unwrap()
    }

    fn take(&mut self, name: &str) -> Ticket {
        let at = self.asked.iter().position(|(_, op)| Self::name(op) == name);
        let at = at.unwrap_or_else(|| panic!("no {name} in {:?}", self.asked));
        self.asked.remove(at).0
    }

    pub(crate) fn body(&self, name: &str) -> &Value {
        let mut asked = self.asked.iter().map(|(_, op)| op);
        let op = asked.find(|op| Self::name(op) == name).unwrap();
        op["intent"].get("body").unwrap_or(op)
    }

    fn quiet(&self) {
        assert!(self.asked.is_empty(), "{:?}", self.asked);
    }

    fn answer(&mut self, ticket: Ticket, id: u64, answer: Result<Answer, NoAnswer>) -> Vec<Change> {
        let id = Some(id);
        self.act(Action::Answered { ticket, id, answer })
    }

    pub(crate) fn accept(&mut self, name: &str) {
        let ticket = self.take(name);
        let accepted = wire::Answer::Accepted { duplicate: false };
        self.answer(ticket, 1, Ok(Answer::Wire(accepted)));
    }

    fn started(&mut self, ticket: Ticket, id: u64) {
        let started = Answer::V14(v14::AnswerV14::HistoryStarted);
        self.answer(ticket, id, Ok(started));
    }

    /// Opens the transcript of `agent`, which has one row.
    fn show(&mut self, agent: &str) {
        self.agent(AgentAction::Open(agent.into()));
        self.accept("open_agent_transcript");
        self.act(page(Some(agent), 1, &[(2, TranscriptRow::user(agent))]));
        assert_eq!(*self.open().load(), Load::Live);
    }

    fn open(&self) -> &Open {
        self.client.agents().open().unwrap()
    }

    fn texts(open: &Open) -> Vec<&str> {
        let entries = open.entries().unwrap_or_default().iter();
        let text = |entry| match entry {
            &Entry::Row { key, .. } => open.show(key).unwrap().row.text().unwrap(),
            Entry::Group(_) => "group",
        };
        entries.map(text).collect()
    }

    /// The two lists, each agent indented as it is drawn.
    fn lists(&self) -> [Vec<String>; 2] {
        let agents = self.client.agents();
        [agents.working().unwrap(), agents.finished()].map(|list| {
            let line =
                |agent: &Agent| format!("{}{}", " ".repeat(agent.indent), agent.node.agent_id);
            list.iter().map(line).collect()
        })
    }
}

#[test]
fn agents_are_asked_for_once_per_attachment_and_only_when_looked_at() {
    let mut app = App::live();
    app.quiet();
    app.agent(AgentAction::Watch);
    assert!(app.client.agents().working().is_none());
    app.accept("refresh_topology_tree");
    app.agent(AgentAction::Watch);
    app.quiet();
    assert_eq!(
        app.act(tree(vec![node("c1", Some("a"), json!({}))])),
        [Change::Agents]
    );
    assert_eq!(app.lists(), [vec!["c1".to_owned()], vec![]]);

    // They stay in sight, and a new connection asks again although the host
    // gives the attachment the same number.
    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    assert_eq!(app.lists()[0], ["c1"]);
    app.connect();
    let asked = app.take("refresh_topology_tree");
    let refused = Err(NoAnswer::Refused("too busy".into()));
    assert_eq!(app.answer(asked, 2, refused), [Change::Agents]);
    assert_eq!(app.client.agents().error(), Some("too busy"));
    app.agent(AgentAction::Watch);
    app.accept("refresh_topology_tree");
    assert_eq!(app.client.agents().error(), None);

    // Another session has its own.
    app.act(directory(
        true,
        vec![row("a", json!({})), row("b", json!({}))],
    ));
    app.act(Action::Open("b".into()));
    assert!(app.client.agents().working().is_none());
}

#[test]
fn working_agents_come_first_with_those_above_them_and_the_last_to_end_leads_the_rest() {
    let mut app = App::live();
    app.agent(AgentAction::Watch);
    app.act(tree(vec![
        // Its own work is done, but not that of the one it started.
        node("c1", Some("a"), ended(50)),
        node("c2", Some("c1"), json!({})),
        node("c3", Some("c2"), ended(40)),
        node("c4", Some("c3"), ended(45)),
        node("c5", Some("a"), ended(90)),
        node("c6", Some("c5"), ended(5)),
        node("c7", Some("a"), json!({"status": "recovery_required"})),
        node("c8", Some("a"), ended(20)),
        // The host left out the one that started it.
        node("c9", Some("gone"), json!({"status": "pending"})),
    ]));
    assert_eq!(
        app.lists(),
        [
            vec!["c1".to_owned(), " c2".into(), "c7".into(), "c9".into()],
            vec![
                "c8".into(),
                "c3".into(),
                " c4".into(),
                "c5".into(),
                " c6".into()
            ],
        ]
    );
}

#[test]
fn an_agent_says_what_becomes_of_it() {
    let closed = |attempt| json!({"status": "closed", "attempt_status": attempt});
    let held = |status, continuation| json!({"status": status, "continuation": continuation});
    let mut waits = doing("Thinking");
    waits["credential_wait"] = json!("claude/one");
    for (changes, state) in [
        (json!({"status": "pending"}), AgentState::Working),
        (json!({"status": "paused"}), AgentState::Working),
        (json!({"status": "sealing"}), AgentState::Working),
        (json!({"live_progress": waits}), AgentState::NeedsYou),
        (ended(1), AgentState::Done),
        (json!({"status": "failed"}), AgentState::Failed),
        (json!({"status": "interrupted"}), AgentState::Stopped),
        (held("interrupted", "held"), AgentState::NeedsYou),
        (held("interrupted", "pending"), AgentState::Working),
        (json!({"status": "recovery_required"}), AgentState::NeedsYou),
        (
            json!({"status": "recovery_required", "recovery_abandoned": true}),
            AgentState::Failed,
        ),
        (closed("adopted"), AgentState::Done),
        (closed("blocked"), AgentState::Failed),
        (closed("closed"), AgentState::Stopped),
    ] {
        let node = serde_json::from_value(node("c1", Some("a"), changes.clone())).unwrap();
        assert_eq!(AgentState::of(&node), state, "{changes}");
    }
}

#[test]
fn an_agent_says_where_it_works_and_what_became_of_its_result() {
    let own = |status: &str, result: Value| {
        json!({"workspace_mode": "fork", "workspace_status": status,
            "candidate_id": "cand-c1-a1", "result": result})
    };
    let again = |mut node: Value| {
        node["attempts"] = json!([1, 2]);
        node
    };
    let copy = |status: &str| json!({"workspace_mode": "fork", "workspace_status": status});
    for (changes, work) in [
        (json!({}), AgentWork::NoCopy),
        // Its copy is still being made.
        (json!({"has_session": false}), AgentWork::Unknown),
        (copy("active"), AgentWork::OwnCopy),
        // Its first result was applied, and it works on the second.
        (again(copy("adopted")), AgentWork::OwnCopy),
        (copy("discarded"), AgentWork::Discarded),
        (own("active", json!("waiting")), AgentWork::Waiting),
        (own("active", json!("conflicts")), AgentWork::Conflicts),
        (own("adopting", json!("waiting")), AgentWork::Applying),
        (again(own("adopted", json!("waiting"))), AgentWork::Waiting),
        (again(own("adopted", json!("applied"))), AgentWork::Applied),
        (own("clean_removed", json!("waiting")), AgentWork::Waiting),
        (own("clean_removed", json!("applied")), AgentWork::Applied),
        // Applied before its copy was given up.
        (own("discarded", json!("applied")), AgentWork::Applied),
        (own("discarded", json!("discarded")), AgentWork::Discarded),
        // The copy is still there, also after a removal that failed.
        (own("discarding", json!("waiting")), AgentWork::Discarding),
        (own("discarding", json!("discarded")), AgentWork::Discarding),
        (own("discarding", json!("applied")), AgentWork::Applied),
        (copy("discarding"), AgentWork::Discarding),
        // An older host tells only the state of the copy.
        (own("active", Value::Null), AgentWork::NotApplied),
        (own("adopted", Value::Null), AgentWork::Applied),
        (again(own("adopted", Value::Null)), AgentWork::ResultUnknown),
        (own("clean_removed", Value::Null), AgentWork::ResultUnknown),
        (own("discarding", Value::Null), AgentWork::Discarding),
    ] {
        let node = serde_json::from_value(node("c1", Some("a"), changes.clone())).unwrap();
        assert_eq!(AgentWork::of(&node), work, "{changes}");
    }
}

#[test]
fn what_an_agent_does_now_changes_without_a_new_tree() {
    let mut app = App::live();
    app.agent(AgentAction::Watch);
    app.act(tree(vec![node("c1", Some("a"), json!({}))]));
    let action = |app: &App| {
        let progress = app
            .client
            .agents()
            .get("c1")
            .unwrap()
            .node
            .live_progress
            .clone();
        progress.and_then(|progress| progress.activity)
    };
    assert_eq!(action(&app), None);
    assert_eq!(app.act(progress("c1", doing("Writing"))), [Change::Agents]);
    assert_eq!(action(&app).as_deref(), Some("Writing"));
    // One the tree does not have yet.
    assert_eq!(app.act(progress("c2", doing("Thinking"))), []);
    app.act(progress("c1", Value::Null));
    assert_eq!(action(&app), None);
}

#[test]
fn a_sub_agents_transcript_opens_beside_the_live_root_and_again_after_a_reconnect() {
    let mut app = App::live();
    assert_eq!(
        app.agent(AgentAction::Open("c1".into())),
        [Change::Agent, Change::Load]
    );
    assert_eq!(app.body("open_agent_transcript")["agent_id"], "c1");
    assert_eq!(*app.open().load(), Load::Loading);
    // The page can come before the answer.
    app.act(page(Some("c1"), 1, &[(2, TranscriptRow::user("task"))]));
    app.accept("open_agent_transcript");
    assert_eq!(App::texts(app.open()), ["task"]);
    assert_eq!(App::texts(app.client.open().unwrap()), ["root"]);

    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    assert_eq!(App::texts(app.open()), ["task"]);
    app.connect();
    app.accept("open_agent_transcript");
    app.act(page(
        Some("c1"),
        2,
        &[
            (2, TranscriptRow::user("task")),
            (3, TranscriptRow::assistant("done")),
        ],
    ));
    assert_eq!(App::texts(app.open()), ["task", "done"]);
}

#[test]
fn one_transcript_is_open_at_a_time_and_the_next_waits_for_the_answer_to_the_last() {
    let mut app = App::live();
    app.agent(AgentAction::Open("c1".into()));
    app.agent(AgentAction::Open("c2".into()));
    app.agent(AgentAction::Open("c3".into()));
    // Sent together, two could reach the host the other way round.
    let asked = app
        .asked
        .iter()
        .filter(|(_, op)| App::name(op) == "open_agent_transcript");
    assert_eq!(asked.count(), 1);
    app.accept("open_agent_transcript");
    assert_eq!(app.body("open_agent_transcript")["agent_id"], "c3");
    app.act(page(Some("c1"), 1, &[(2, TranscriptRow::user("late"))]));
    app.accept("open_agent_transcript");
    app.act(page(Some("c3"), 1, &[(2, TranscriptRow::user("three"))]));
    assert_eq!(App::texts(app.open()), ["three"]);

    assert_eq!(app.agent(AgentAction::Close), [Change::Agent, Change::Load]);
    app.accept("close_agent_transcript");
    assert!(app.client.agents().open().is_none());
    assert_eq!(app.agent(AgentAction::Close), []);
    app.accept("refresh_topology_tree");
    app.quiet();
}

#[test]
fn a_refused_transcript_says_why_and_opens_when_asked_again() {
    let mut app = App::live();
    app.agent(AgentAction::Open("c1".into()));
    let asked = app.take("open_agent_transcript");
    let refused = Err(NoAnswer::Refused("no such agent".into()));
    assert_eq!(app.answer(asked, 2, refused), [Change::Load]);
    assert!(matches!(app.open().load(), Load::Failed { reason } if reason == "no such agent"));
    assert_eq!(app.agent(AgentAction::Open("c1".into())), [Change::Load]);
    app.accept("open_agent_transcript");
}

#[test]
fn older_pages_of_the_root_and_of_a_sub_agent_never_mix() {
    // Neither page says whose it is, and each can come before its answer.
    for early in [false, true] {
        let mut app = App::live();
        app.show("c1");
        app.act(Action::LoadOlder);
        let root = app.take("older_history");
        app.agent(AgentAction::LoadOlder);
        assert_eq!(app.body("agent_history")["agent"], "c1");
        let child = app.take("agent_history");
        let pages = [history(8, "of the agent"), history(7, "of the root")];
        if early {
            pages
                .clone()
                .into_iter()
                .for_each(|page| drop(app.act(page)));
        }
        app.started(root, 7);
        app.started(child, 8);
        if !early {
            for page in pages {
                app.act(page);
            }
        }
        let root = app.client.open().unwrap();
        assert_eq!(App::texts(root), ["of the root", "root"]);
        assert_eq!(App::texts(app.open()), ["of the agent", "c1"]);
        assert_eq!(app.open().older(), Older::None);
    }
}

#[test]
fn an_unreadable_page_fails_only_the_transcript_that_asked_for_it() {
    let mut app = App::live();
    app.show("c1");
    app.act(Action::LoadOlder);
    let root = app.take("older_history");
    app.started(root, 7);
    app.agent(AgentAction::LoadOlder);
    let child = app.take("agent_history");
    app.started(child, 8);
    app.act(Action::Skipped(Skipped {
        kind: Some("history_page".into()),
        attachment: Some(1),
        id: Some(8),
        ..Skipped::default()
    }));
    assert!(matches!(app.open().older(), Older::Failed { .. }));
    assert_eq!(app.client.open().unwrap().older(), Older::Loading);
}

#[test]
fn a_reply_that_streams_keeps_its_place_once_it_is_stored() {
    let mut app = App::live();
    app.show("c1");
    app.act(tree(vec![node("c1", Some("a"), json!({}))]));
    assert!(app.open().running());
    app.act(live_text("c1", 0, "I am "));
    app.act(live_text("c1", 5, "done"));
    assert_eq!(App::texts(app.open()), ["c1", "I am done"]);
    let id = |app: &App| match &app.open().entries().unwrap()[1] {
        Entry::Row { id, .. } => *id,
        Entry::Group(_) => panic!("a reply is no group"),
    };
    let live = id(&app);
    // A snapshot drops the row until its text comes again: the reply stays.
    app.act(page(Some("c1"), 2, &[(2, TranscriptRow::user("c1"))]));
    assert_eq!(App::texts(app.open()), ["c1", "I am done"]);
    app.act(page(
        Some("c1"),
        3,
        &[
            (2, TranscriptRow::user("c1")),
            (3, TranscriptRow::assistant("I am done")),
        ],
    ));
    assert_eq!(App::texts(app.open()), ["c1", "I am done"]);
    assert_eq!(id(&app), live);
    let changes = app.act(tree(vec![node("c1", Some("a"), ended(0))]));
    assert_eq!(changes, [Change::Agents, Change::Load]);
    assert!(!app.open().running());
}

#[test]
fn a_message_to_a_sub_agent_shows_until_its_transcript_has_it() {
    let mut app = App::live();
    app.show("c1");
    let message = |text: &str| AgentAction::Send {
        agent: "c1".into(),
        text: text.into(),
    };
    let shown = |app: &App| {
        let sent = app.client.agent_messages("a", "c1");
        sent.map(|held| (held.text.clone(), held.state.clone()))
            .collect::<Vec<_>>()
    };
    let changed = Change::Messages {
        session: app.open().session().to_owned(),
        agent: Some("c1".into()),
    };
    assert_eq!(app.agent(message("try again")), [changed]);
    let body = json!({"agent_id": "c1", "message": "try again", "urgent": true});
    assert_eq!(*app.body("mail_topology_node"), body);
    app.accept("mail_topology_node");
    assert_eq!(shown(&app), [("try again".into(), SendState::Sending)]);
    assert_eq!(app.client.messages("a").count(), 0);
    // A prompt of the root that is withdrawn takes no other message with it.
    let reset = SessionObservation::PromptCorrelationReset;
    app.act(event(v14::Observation::unchanged(reset).unwrap()));
    assert_eq!(shown(&app), [("try again".into(), SendState::Sending)]);
    // It steers one that works, and starts one that finished.
    for (at, row) in [
        (3, TranscriptRow::steer("try again")),
        (4, TranscriptRow::user("and then this")),
    ] {
        if at == 4 {
            app.agent(message("and then this"));
            app.accept("mail_topology_node");
        }
        let task = TranscriptRow::user("c1");
        app.act(page(Some("c1"), at, &[(2, task), (at, row)]));
        assert_eq!(shown(&app), []);
    }

    app.agent(message("no"));
    let asked = app.take("mail_topology_node");
    app.answer(asked, 9, Err(NoAnswer::Refused("it is closed".into())));
    let reason = "it is closed".into();
    assert_eq!(shown(&app), [("no".into(), SendState::Refused { reason })]);
    let id = app.client.agent_messages("a", "c1").next().unwrap().id;
    let agent = "c1".into();
    app.agent(AgentAction::Discard { agent, id });
    assert_eq!(shown(&app), []);
}

#[test]
fn a_message_that_an_agent_at_rest_never_shows_does_not_stay_sending() {
    let mut app = App::live();
    app.show("c1");
    app.act(tree(vec![node("c1", Some("a"), json!({}))]));
    app.agent(AgentAction::Send {
        agent: "c1".into(),
        text: "go on".into(),
    });
    app.accept("mail_topology_node");
    let state = |app: &App| {
        app.client
            .agent_messages("a", "c1")
            .next()
            .unwrap()
            .state
            .clone()
    };
    // One that works takes it when its step is over, however long that is.
    assert_eq!(app.waits, []);
    app.act(tree(vec![node("c1", Some("a"), ended(0))]));
    let (wait, _) = app.waits.pop().unwrap();
    assert_eq!(state(&app), SendState::Sending);
    app.act(Action::Waited(wait));
    assert!(matches!(state(&app), SendState::Unsure { .. }));
}

#[test]
fn a_message_that_may_have_been_sent_is_sent_again_under_the_same_id() {
    let mut app = App::live();
    app.show("c1");
    let agent = || "c1".to_owned();
    let text = "go on".into();
    app.agent(AgentAction::Send {
        agent: agent(),
        text,
    });
    let sent = app
        .asked
        .iter()
        .find(|(_, op)| App::name(op) == "mail_topology_node");
    let first = sent.unwrap().1["client_id"].clone();
    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    app.asked.clear();
    let message = app.client.agent_messages("a", "c1").next().unwrap();
    assert!(matches!(message.state, SendState::Unsure { .. }));
    let id = message.id;
    app.connect();
    app.accept("open_agent_transcript");
    app.act(page(Some("c1"), 2, &[(2, TranscriptRow::user("c1"))]));
    assert!(
        app.asked
            .iter()
            .all(|(_, op)| App::name(op) != "mail_topology_node")
    );
    app.agent(AgentAction::SendAgain { agent: agent(), id });
    let sent = app
        .asked
        .iter()
        .find(|(_, op)| App::name(op) == "mail_topology_node");
    assert_eq!(sent.unwrap().1["client_id"], first);
}
