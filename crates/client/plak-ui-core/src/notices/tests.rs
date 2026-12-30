use serde_json::{Value, json};

use super::*;
use crate::tests::{NOW, directory, row};
use crate::{Action, Client, LinkEvent};

/// A client and its clock. It runs the waits that the client asks for.
struct Ui {
    client: Client,
    now: u64,
    wait: Option<Ticket>,
}

type Told = (News, Vec<String>);

impl Ui {
    /// Connected, with these sessions listed.
    fn new(rows: &[(&str, Value)]) -> Self {
        let mut ui = Self {
            client: Client::default(),
            now: NOW,
            wait: None,
        };
        ui.connect();
        ui.list(true, rows);
        ui
    }

    /// Applies `action`, which must tell nothing by itself.
    fn act(&mut self, action: Action) {
        for change in self.client.apply(action, self.now) {
            match change {
                Change::Wait { ticket, time } => {
                    assert_eq!((time, self.wait.replace(ticket)), (SETTLE, None));
                }
                Change::AskToTell(notice) | Change::Tell(notice) => {
                    panic!("told at once: {notice:?}")
                }
                _ => {}
            }
        }
    }

    fn connect(&mut self) {
        self.act(Action::Link(LinkEvent::Connected(Vec::new())));
    }

    fn list(&mut self, snapshot: bool, rows: &[(&str, Value)]) {
        let rows = rows.iter().map(|(id, changes)| row(id, changes.clone()));
        self.act(directory(snapshot, rows.collect()));
    }

    /// The host sends what changed in one session.
    fn say(&mut self, session: &str, changes: Value) {
        self.list(false, &[(session, changes)]);
    }

    /// What there is to tell once the wait is over, if there is one.
    fn asks(&mut self) -> Vec<Notice> {
        let Some(ticket) = self.wait.take() else {
            return Vec::new();
        };
        let changes = self.client.apply(Action::Waited(ticket), self.now);
        let asks = changes.into_iter().map(|change| match change {
            Change::AskToTell(notice) => notice,
            change => panic!("{change:?}"),
        });
        asks.collect()
    }

    /// What is told once the user may be told of these.
    fn tell(&mut self, asks: Vec<Notice>) -> Vec<Told> {
        let actions = asks.into_iter().map(Action::Tell);
        let told = actions.flat_map(|action| self.client.apply(action, self.now));
        let told = told.map(|change| {
            let Change::Tell(Notice { news, sessions }) = change else {
                panic!("{change:?}");
            };
            let ids = sessions.iter().map(|session| session.row.session.clone());
            (news, ids.collect())
        });
        told.collect()
    }

    /// What is told once the wait is over, to a user who allows it at once.
    fn told(&mut self) -> Vec<Told> {
        let asks = self.asks();
        self.tell(asks)
    }
}

fn idle() -> Value {
    json!({})
}

fn busy() -> Value {
    json!({"activity": "busy"})
}

fn needs(reason: &str) -> Value {
    json!({"attention": [{"reason": reason, "since": 1}]})
}

fn limit(account: &str) -> Value {
    json!({"attention": [{"reason": "usage_limit", "account": account, "since": 1}]})
}

fn one(news: News, session: &str) -> Vec<Told> {
    vec![(news, vec![session.into()])]
}

#[test]
fn a_session_that_finishes_or_comes_to_need_the_user_is_told_once() {
    let mut ui = Ui::new(&[("a", busy()), ("b", busy()), ("old", limit("claude/one"))]);
    let mut later = limit("claude/one");
    later["updated_at"] = json!(NOW);
    ui.say("old", later.clone());
    assert_eq!(ui.told(), [], "what was so before the app started");
    ui.say("old", idle());
    ui.say("empty", idle());
    assert_eq!(ui.told(), [], "neither of them worked");
    ui.say("a", idle());
    assert_eq!(ui.told(), one(News::Finished, "a"));
    ui.say("b", limit("claude/one"));
    assert_eq!(ui.told(), one(News::NeedsYou, "b"));
    // More of the same is no news.
    ui.say("a", json!({"updated_at": NOW}));
    ui.say("b", later);
    assert_eq!(ui.told(), []);
    // One that starts with a need, as when its account has no allowance left.
    ui.say("new", limit("claude/one"));
    assert_eq!(ui.told(), one(News::NeedsYou, "new"));
}

#[test]
fn the_root_agent_finished_when_no_sub_agent_goes_on() {
    let work = |children, processes| json!({"live_work": {"children": children, "processes": processes, "held_children": 0}});
    let mut ui = Ui::new(&[("a", busy()), ("b", busy()), ("c", busy())]);
    ui.say("a", work(1, 0));
    assert_eq!(ui.told(), [], "it goes on with what the sub-agent brings");
    ui.say("a", idle());
    assert_eq!(ui.told(), one(News::Finished, "a"));
    ui.say("b", work(0, 1));
    assert_eq!(ui.told(), one(News::Finished, "b"), "a server runs on");
    ui.say("b", idle());
    ui.say("c", json!({"activity": "stopped"}));
    assert_eq!(ui.told(), [], "whoever stopped it knows");
    // It goes on by itself when its limit resets.
    let mut limited = limit("claude/one");
    limited["attention"][0]["continue_at"] = json!(NOW + 60);
    ui.say("d", busy());
    ui.say("d", limited);
    assert!(ui.told().iter().all(|(news, _)| *news != News::Finished));
}

#[test]
fn what_happens_together_is_told_together() {
    let rows = ["a", "b", "c", "d", "e"].map(|id| (id, busy()));
    let mut ui = Ui::new(&rows);
    ui.say("d", needs("approval_needed"));
    for id in ["a", "b", "c"] {
        ui.say(id, idle());
    }
    ui.say("e", limit("claude/one"));
    let ids = |ids: &[&str]| ids.iter().map(ToString::to_string).collect();
    assert_eq!(
        ui.told(),
        [
            (News::NeedsYou, ids(&["d", "e"])),
            (News::Finished, ids(&["a", "b", "c"])),
        ]
    );
    assert_eq!(ui.client.sessions().needing(), 2);
}

#[test]
fn what_is_over_before_it_is_told_is_not_told() {
    let mut ui = Ui::new(&[("a", busy()), ("b", busy()), ("c", busy()), ("d", busy())]);
    // The next message of its queue.
    ui.say("a", idle());
    ui.say("a", busy());
    ui.say("b", needs("runner_unavailable"));
    ui.say("b", busy());
    ui.say("c", idle());
    ui.say("c", json!({"archived": true}));
    // It needs the user after all.
    ui.say("d", idle());
    ui.say("d", limit("claude/one"));
    assert_eq!(ui.told(), one(News::NeedsYou, "d"));
    ui.say("a", idle());
    assert_eq!(ui.told(), one(News::Finished, "a"));
}

#[test]
fn a_session_that_goes_back_and_forth_tells_each_thing_once() {
    let mut ui = Ui::new(&[("a", busy())]);
    let offline = || needs("runner_unavailable");
    let round = |ui: &mut Ui| {
        let mut told = Vec::new();
        for changes in [offline(), busy(), idle(), limit("claude/one"), busy()] {
            ui.say("a", changes);
            told.extend(ui.told().into_iter().map(|(news, _)| news));
        }
        told
    };
    let all = [News::NeedsYou, News::Finished, News::NeedsYou];
    assert_eq!(round(&mut ui), all);
    for _ in 0..5 {
        ui.now += 60;
        assert_eq!(round(&mut ui), []);
    }
    ui.say("a", limit("claude/two"));
    assert_eq!(ui.told(), one(News::NeedsYou, "a"), "another account");
    ui.say("a", busy());
    // The user looked at it, and away again.
    ui.act(Action::Open("a".into()));
    ui.act(Action::Look(true));
    ui.act(Action::Look(false));
    assert_eq!(round(&mut ui), all);
    ui.now += AGAIN - 1;
    assert_eq!(round(&mut ui), []);
    ui.now += 1;
    assert_eq!(round(&mut ui), all);
}

#[test]
fn one_change_in_a_long_list_looks_at_one_session() {
    let ids: Vec<_> = (0..1000).map(|n| n.to_string()).collect();
    let rows: Vec<_> = ids.iter().map(|id| (id.as_str(), busy())).collect();
    let mut ui = Ui::new(&rows);
    let sessions = &mut ui.client.sessions;
    sessions.receive(false, vec![row("7", idle())], NOW);
    let changed = sessions.changed().into_iter();
    assert_eq!(changed.map(|(id, _)| id).collect::<Vec<_>>(), ["7"]);
}

#[test]
fn what_was_never_shown_is_told_the_next_time() {
    // The user does not want to hear of it, or the system does not allow it.
    let mut ui = Ui::new(&[("a", busy())]);
    for changes in [idle(), busy(), limit("claude/one"), busy()] {
        ui.say("a", changes);
        ui.asks();
    }
    ui.now += 70;
    ui.say("a", idle());
    assert_eq!(ui.told(), one(News::Finished, "a"));
    ui.say("a", limit("claude/one"));
    assert_eq!(ui.told(), one(News::NeedsYou, "a"));
}

#[test]
fn what_changed_while_the_system_asked_the_user_is_told_as_it_is_now() {
    let mut ui = Ui::new(&["a", "b", "c", "d"].map(|id| (id, busy())));
    for id in ["a", "b", "c", "d"] {
        ui.say(id, needs("approval_needed"));
    }
    let asks = ui.asks();
    assert_eq!(asks[0].sessions.len(), 4);
    // It went on, it is in sight, it is archived, and it needs something else.
    ui.say("a", busy());
    ui.act(Action::Open("b".into()));
    ui.act(Action::Look(true));
    ui.say("c", json!({"archived": true}));
    ui.say("d", limit("claude/one"));
    let later = ui.asks();
    let [Change::Tell(notice)] = &ui.client.apply(Action::Tell(asks[0].clone()), ui.now)[..] else {
        panic!("one notice");
    };
    let [session] = &notice.sessions[..] else {
        panic!("one session");
    };
    let account = "claude/one";
    assert_eq!(session.need(), Some(crate::Need::UsageLimit { account }));
    // That was asked for too, and is told once.
    assert_eq!(later[0].sessions.len(), 1);
    assert_eq!(ui.tell(later), []);
    // What was not told then is told when it comes again.
    ui.say("a", needs("approval_needed"));
    assert_eq!(ui.told(), one(News::NeedsYou, "a"));
}

#[test]
fn what_the_user_saw_before_they_allowed_it_is_not_told() {
    for (change, news) in [
        (idle(), News::Finished),
        (needs("approval_needed"), News::NeedsYou),
    ] {
        let mut ui = Ui::new(&[("a", busy()), ("b", busy())]);
        ui.say("a", change.clone());
        ui.say("b", change.clone());
        let asks = ui.asks();
        // They look at it, and away again.
        ui.act(Action::Open("a".into()));
        ui.act(Action::Look(true));
        ui.act(Action::Look(false));
        assert_eq!(ui.tell(asks.clone()), one(news, "b"));
        // The same happens once more, which they did not see.
        ui.say("a", busy());
        ui.say("a", change);
        assert_eq!(ui.tell(asks.clone()), [], "not before its own wait");
        let later = ui.asks();
        assert_eq!(ui.tell([asks, later].concat()), one(news, "a"));
    }
}

#[test]
fn nothing_is_told_of_the_session_the_user_looks_at() {
    let mut ui = Ui::new(&[("a", busy()), ("b", busy())]);
    ui.act(Action::Open("a".into()));
    ui.act(Action::Look(true));
    ui.say("a", idle());
    ui.say("b", idle());
    // Looking away does not make it news.
    ui.act(Action::Look(false));
    assert_eq!(ui.told(), one(News::Finished, "b"));
    // Open is not enough: the app is behind another one.
    ui.say("a", limit("claude/one"));
    assert_eq!(ui.told(), one(News::NeedsYou, "a"));
    // Nor is the app: another session is open.
    ui.act(Action::Look(true));
    ui.say("a", busy());
    ui.act(Action::Open("b".into()));
    ui.say("a", idle());
    assert_eq!(ui.told(), one(News::Finished, "a"));
    // What the user finds before it is told is seen.
    ui.say("a", limit("claude/one"));
    ui.act(Action::Open("a".into()));
    assert_eq!(ui.told(), []);
}

#[test]
fn after_a_lost_connection_only_new_needs_are_told_together() {
    let mut ui = Ui::new(&[
        ("done", busy()),
        ("held", limit("claude/one")),
        ("one", busy()),
        ("two", idle()),
    ]);
    ui.act(Action::Link(LinkEvent::Lost("cut".into())));
    ui.connect();
    let rows = [
        ("done", idle()),
        ("held", limit("claude/one")),
        ("new", limit("claude/one")),
        ("one", needs("context_capacity")),
        ("two", needs("runner_unavailable")),
    ];
    ui.list(true, &rows);
    let ids = ["new", "one", "two"].map(str::to_owned).to_vec();
    assert_eq!(ui.told(), [(News::NeedsYou, ids)]);
    // A whole list on the same connection is not a new start.
    ui.say("done", busy());
    let mut rows = rows;
    rows[2].1 = busy();
    ui.list(true, &rows);
    assert_eq!(ui.told(), one(News::Finished, "done"));
}
