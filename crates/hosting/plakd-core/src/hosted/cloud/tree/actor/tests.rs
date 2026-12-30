use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use serde_json::json;
use tokio::sync::Notify;

use crate::hosted::cloud::home::DirectoryProjection;
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};
use crate::hosted::cloud::sql::NativeDatabase;
use crate::hosted::cloud::tree::{CreateTree, CreatedLine, LineControl, TreeProfile, TreeRequest};
use crate::hosted::cloud::{Delivery, Envelope, Expectations, Receipt, Settlement, Stream};
use crate::hosted::sessions::RunnerDisplay;
use crate::hosted::sessions::projector::{Submission, SubmissionKind};
use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};
use crate::orchestration::tree::hosted::{line_create_id, line_for_node};

use super::*;

const TREE_ID: &str = "00000000-0000-4000-8000-000000000042";

fn memory_db() -> NativeDatabase {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    NativeDatabase::hosted(connection)
}

fn host_err(msg: &str) -> HostError {
    Box::new(std::io::Error::other(msg))
}

struct MockState {
    now_ms: i64,
    jitter_ms: u64,
    paired_runners: Option<BTreeMap<String, String>>,
    paired_reads: usize,
    paired_gate: Option<Rc<Notify>>,
    alarm: Option<i64>,
    alarm_writes: Vec<Option<i64>>,
    erased: bool,
    erase_failures: VecDeque<String>,
    drop_spawns: bool,
    reports: Vec<String>,
    /// Scripted responses for `deliver_to_line`. Empty => auto-accept creates/controls.
    line_deliveries: VecDeque<Result<Option<Delivery>, String>>,
    delivered_to_lines: Vec<(String, i64, serde_json::Value)>,
    /// Scripted responses for `project_directory`. Empty => Ok(true).
    project_replies: VecDeque<Result<bool, String>>,
    projected_revisions: Vec<(u64, Vec<String>)>,
    closable: Result<Option<Vec<String>>, String>,
    closable_calls: Vec<String>,
    /// Scripted responses for `forget_line`. Empty => Ok(true).
    forget_replies: VecDeque<Result<bool, String>>,
    forget_calls: Vec<String>,
    vcs_runs: usize,
    vcs_gate: Option<Rc<Notify>>,
    vcs_started: Option<Rc<Notify>>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            now_ms: 0,
            jitter_ms: 0,
            paired_runners: None,
            paired_reads: 0,
            paired_gate: None,
            alarm: None,
            alarm_writes: Vec::new(),
            erased: false,
            erase_failures: VecDeque::new(),
            drop_spawns: false,
            reports: Vec::new(),
            line_deliveries: VecDeque::new(),
            delivered_to_lines: Vec::new(),
            project_replies: VecDeque::new(),
            projected_revisions: Vec::new(),
            closable: Ok(Some(Vec::new())),
            closable_calls: Vec::new(),
            forget_replies: VecDeque::new(),
            forget_calls: Vec::new(),
            vcs_runs: 0,
            vcs_gate: None,
            vcs_started: None,
        }
    }
}

struct MockPlatform {
    state: Rc<RefCell<MockState>>,
}

impl MockPlatform {
    fn new(now_ms: i64) -> (Self, Rc<RefCell<MockState>>) {
        let mut paired = BTreeMap::new();
        paired.insert("fixture".to_owned(), "fixture-runner".to_owned());
        let state = Rc::new(RefCell::new(MockState {
            now_ms,
            paired_runners: Some(paired),
            closable: Ok(Some(Vec::new())),
            ..MockState::default()
        }));
        (
            Self {
                state: Rc::clone(&state),
            },
            state,
        )
    }
}

fn auto_accept_delivery(stream: &Stream, envelope: &Envelope) -> Delivery {
    let settlement = if let Ok(LineControl::Create { line, seed, .. }) =
        serde_json::from_value::<LineControl>(envelope.body.clone())
    {
        let head = plakous::sessions::AgentSessions::genesis_locator_for(
            &plakous::sessions::SessionOperationId::new(line_create_id(TREE_ID, TREE_ID)).unwrap(),
        )
        .unwrap();
        Settlement::Applied(
            serde_json::to_value(CreatedLine {
                line,
                head: head.to_string(),
                seed,
            })
            .unwrap(),
        )
    } else {
        Settlement::Applied(json!("accepted"))
    };
    Delivery::Receipt(Receipt {
        proto: 1,
        admitted_revision: 1,
        stream: stream.clone(),
        seq: envelope.seq,
        msg_id: envelope.msg_id.clone(),
        settlement,
    })
}

impl TreePlatform<NativeDatabase> for MockPlatform {
    fn now_ms(&self) -> i64 {
        self.state.borrow().now_ms
    }

    fn jitter_ms(&self, base_ms: u64) -> u64 {
        let jitter = self.state.borrow().jitter_ms;
        if base_ms == 0 { 0 } else { jitter % base_ms }
    }

    fn paired_runners(&self) -> LocalFuture<'_, Option<BTreeMap<String, String>>> {
        Box::pin(async move {
            let gate = {
                let mut state = self.state.borrow_mut();
                state.paired_reads += 1;
                state.paired_gate.clone()
            };
            if let Some(gate) = gate {
                gate.notified().await;
            }
            self.state.borrow().paired_runners.clone()
        })
    }

    fn deliver_to_line<'a>(
        &'a self,
        line: &'a str,
        stream: &'a Stream,
        batch: &'a [Envelope],
        _ack: i64,
    ) -> LocalFuture<'a, Result<Option<Delivery>, HostError>> {
        Box::pin(async move {
            let first = batch.first().expect("non-empty batch");
            let mut state = self.state.borrow_mut();
            state
                .delivered_to_lines
                .push((line.to_owned(), first.seq, first.body.clone()));
            match state.line_deliveries.pop_front() {
                Some(Ok(reply)) => Ok(reply),
                Some(Err(msg)) => Err(host_err(&msg)),
                None => Ok(Some(auto_accept_delivery(stream, first))),
            }
        })
    }

    fn project_directory<'a>(
        &'a self,
        projection: &'a DirectoryProjection,
        closed_lines: &'a [String],
    ) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            let mut state = self.state.borrow_mut();
            state
                .projected_revisions
                .push((projection.revision, closed_lines.to_vec()));
            match state.project_replies.pop_front() {
                Some(Ok(ack)) => Ok(ack),
                Some(Err(msg)) => Err(host_err(&msg)),
                None => Ok(true),
            }
        })
    }

    fn closable_for_delete<'a>(
        &'a self,
        line: &'a str,
    ) -> LocalFuture<'a, Result<Option<Vec<String>>, HostError>> {
        Box::pin(async move {
            let mut state = self.state.borrow_mut();
            state.closable_calls.push(line.to_owned());
            match &state.closable {
                Ok(list) => Ok(list.clone()),
                Err(msg) => Err(host_err(msg)),
            }
        })
    }

    fn forget_line<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            let mut state = self.state.borrow_mut();
            state.forget_calls.push(line.to_owned());
            match state.forget_replies.pop_front() {
                Some(Ok(done)) => Ok(done),
                Some(Err(msg)) => Err(host_err(&msg)),
                None => Ok(true),
            }
        })
    }

    fn get_alarm(&self) -> LocalFuture<'_, Result<Option<i64>, HostError>> {
        Box::pin(async move { Ok(self.state.borrow().alarm) })
    }

    fn set_alarm(&self, at_ms: Option<i64>) -> LocalFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let mut state = self.state.borrow_mut();
            state.alarm = at_ms;
            state.alarm_writes.push(at_ms);
            Ok(())
        })
    }

    fn erase_storage(&self) -> LocalFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let mut state = self.state.borrow_mut();
            if let Some(err) = state.erase_failures.pop_front() {
                return Err(host_err(&err));
            }
            state.alarm = None;
            state.erased = true;
            Ok(())
        })
    }

    fn run_vcs<'a>(
        &'a self,
        _coordinator: &'a TreeCoordinator<NativeDatabase>,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let (gate, started) = {
                let mut state = self.state.borrow_mut();
                state.vcs_runs += 1;
                (state.vcs_gate.clone(), state.vcs_started.clone())
            };
            if let Some(started) = started {
                started.notify_waiters();
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(())
        })
    }

    fn spawn(&self, work: LocalFuture<'static, ()>) {
        if self.state.borrow().drop_spawns {
            drop(work);
            return;
        }
        tokio::task::spawn_local(work);
    }

    fn report(&self, message: &str) {
        self.state.borrow_mut().reports.push(message.to_owned());
    }
}

fn create_envelope(seq: i64) -> (Stream, Envelope) {
    let stream = Stream {
        src: "home".to_owned(),
        dst: format!("tree:{TREE_ID}"),
    };
    let request = CreateTree {
        home_id: "fixture-home".to_owned(),
        tree_id: TREE_ID.to_owned(),
        session_id: TREE_ID.to_owned(),
        settings_revision: 1,
        profile: TreeProfile {
            name: Some("default".to_owned()),
            epoch: OrchestrationSnapshot::freeze(RosterInput::test_working_set("fixture-tuple")),
            composition: plakd_wire_types::CompositionSelection::default(),
        },
        runner: RunnerDisplay {
            name: "fixture".to_owned(),
            runner_id: "fixture-runner".to_owned(),
            workspace_root: "/checkout".into(),
            workspace_cwd: "/checkout".into(),
        },
        seed: None,
        imported_rows: Vec::new(),
        clone: None,
    };
    let envelope = Envelope {
        proto: 1,
        stream: stream.clone(),
        seq,
        msg_id: format!("home:{seq}"),
        expect: Expectations::default(),
        body: serde_json::to_value(TreeRequest::CreateTree(Box::new(request))).unwrap(),
    };
    (stream, envelope)
}

fn submit_envelope(seq: i64, command_id: &str) -> (Stream, Envelope) {
    let stream = Stream {
        src: "home".to_owned(),
        dst: format!("tree:{TREE_ID}"),
    };
    let submission = Submission {
        command_id: command_id.to_owned(),
        kind: SubmissionKind::RootStart,
        queue_item_id: command_id.to_owned(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "hello".to_owned(),
        submitted_at_ms: 1_000,
    };
    let envelope = Envelope {
        proto: 1,
        stream: stream.clone(),
        seq,
        msg_id: format!("home:{seq}"),
        expect: Expectations::default(),
        body: serde_json::to_value(TreeRequest::Submit { submission }).unwrap(),
    };
    (stream, envelope)
}

fn open_actor(
    now_ms: i64,
) -> (
    Rc<TreeActor<NativeDatabase, MockPlatform>>,
    Rc<RefCell<MockState>>,
) {
    let (platform, state) = MockPlatform::new(now_ms);
    let coordinator = TreeCoordinator::open(TREE_ID.to_owned(), memory_db(), now_ms).unwrap();
    (Rc::new(TreeActor::new(coordinator, platform)), state)
}

async fn yield_tasks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn deliver_publishes_directory_and_alarm_delivers_with_retry_backoff() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            actor.init().await;
            assert!(matches!(
                actor.admission(),
                TreeAdmission::Admitted { generation: 1, .. }
            ));

            let (stream, create) = create_envelope(1);
            let outcome = actor.deliver(&stream, &[create], 0).await.unwrap();
            assert!(matches!(outcome, DeliverOutcome::Replies(ref r) if r.len() == 1));
            yield_tasks().await;

            // Directory publication succeeded in background and cleared owed debt.
            assert_eq!(state.borrow().projected_revisions.len(), 1);
            assert!(
                actor
                    .coordinator()
                    .unwrap()
                    .owed_publication()
                    .unwrap()
                    .is_none()
            );

            // Fail first two line deliveries and verify exponential backoff:
            // failure 1 => +1000ms (2000), failure 2 => +2000ms (4000).
            {
                let mut s = state.borrow_mut();
                s.line_deliveries.push_back(Err("line unreachable".into()));
                s.line_deliveries.push_back(Ok(None));
            }

            actor.alarm().await.unwrap();
            yield_tasks().await;
            let root_line = actor.root_line().unwrap().unwrap();
            assert_eq!(
                actor
                    .coordinator()
                    .unwrap()
                    .redelivery_failure_counts()
                    .unwrap()
                    .get(&root_line),
                Some(&1)
            );
            assert_eq!(state.borrow().alarm, Some(2_000));

            state.borrow_mut().now_ms = 2_000;
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert_eq!(
                actor
                    .coordinator()
                    .unwrap()
                    .redelivery_failure_counts()
                    .unwrap()
                    .get(&root_line),
                Some(&2)
            );
            assert_eq!(state.borrow().alarm, Some(4_000));

            // Third attempt succeeds -> settles Create (advancing tree revision to 2),
            // clears line failure count, and owes revision 2 immediately (at 4_000).
            state.borrow_mut().now_ms = 4_000;
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(
                actor
                    .coordinator()
                    .unwrap()
                    .redelivery_failure_counts()
                    .unwrap()
                    .is_empty()
            );
            assert!(actor.has_line(&root_line).unwrap());
            assert_eq!(state.borrow().alarm, Some(4_000));

            // Follow-up alarm publishes revision 2 to Home and clears the alarm.
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(
                actor
                    .coordinator()
                    .unwrap()
                    .owed_publication()
                    .unwrap()
                    .is_none()
            );
            assert_eq!(state.borrow().alarm, None);
        })
        .await;
}

#[tokio::test]
async fn directory_publication_debt_backs_off_and_clears_on_ack() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(10_000);
            // Create tree and settle its root Line creation first so the tree
            // revision stays stable while we test Home publication backoff.
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;

            {
                let mut s = state.borrow_mut();
                // Deliver background publication fails, first alarm publication refuses, second alarm succeeds.
                s.project_replies.push_back(Err("depth limit".into()));
                s.project_replies.push_back(Ok(false));
                s.project_replies.push_back(Ok(true));
                // Keep line delivery failing silently so revision stays at the submit revision.
                s.line_deliveries.push_back(Err("offline".into()));
            }

            let (stream, submit) = submit_envelope(2, "cmd-pub");
            actor.deliver(&stream, &[submit], 0).await.unwrap();
            yield_tasks().await;

            // Failure 1 -> owed at 10_000 + 1_000 = 11_000.
            let owed = actor
                .coordinator()
                .unwrap()
                .owed_publication()
                .unwrap()
                .unwrap();
            assert_eq!(owed.due_at, 11_000);
            assert_eq!(
                actor
                    .coordinator()
                    .unwrap()
                    .redelivery_failure_counts()
                    .unwrap()
                    .get("home"),
                Some(&1)
            );

            // Fire alarm at 11_000 -> publication refuses -> failure 2 -> due at 11_000 + 2_000 = 13_000.
            state.borrow_mut().now_ms = 11_000;
            // Line delivery at 11_000 fails once more -> retry at 12_000 (doesn't advance tree revision).
            state
                .borrow_mut()
                .line_deliveries
                .push_back(Err("offline".into()));
            actor.alarm().await.unwrap();
            yield_tasks().await;
            let owed = actor
                .coordinator()
                .unwrap()
                .owed_publication()
                .unwrap()
                .unwrap();
            assert_eq!(owed.due_at, 13_000);
            assert_eq!(
                actor
                    .coordinator()
                    .unwrap()
                    .redelivery_failure_counts()
                    .unwrap()
                    .get("home"),
                Some(&2)
            );

            // Fire alarm at 13_000 -> Home acks -> debt and home failure counter cleared.
            state.borrow_mut().now_ms = 13_000;
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(
                actor
                    .coordinator()
                    .unwrap()
                    .owed_publication()
                    .unwrap()
                    .is_none()
            );
            assert!(
                !actor
                    .coordinator()
                    .unwrap()
                    .redelivery_failure_counts()
                    .unwrap()
                    .contains_key("home")
            );
        })
        .await;
}

#[tokio::test]
async fn vcs_busy_delays_alarm_but_respects_earlier_owed_publication() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(5_000);
            let vcs_gate = Rc::new(Notify::new());
            let vcs_started = Rc::new(Notify::new());
            {
                let mut s = state.borrow_mut();
                s.vcs_gate = Some(Rc::clone(&vcs_gate));
                s.vcs_started = Some(Rc::clone(&vcs_started));
                // Fail background publication + alarm publication so debt is owed.
                s.project_replies.push_back(Err("home busy".into()));
                s.project_replies.push_back(Err("home busy".into()));
            }

            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            yield_tasks().await;

            // Advance time and trigger alarm; VCS starts in background and blocks on vcs_gate.
            state.borrow_mut().now_ms = 6_000;
            // Owe publication earlier than VCS_BUSY_MS (6_000 + 200 = 6_200 < 7_000).
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert_eq!(state.borrow().vcs_runs, 1);

            // Force an earlier owed publication while VCS is still running.
            actor
                .coordinator()
                .unwrap()
                .owe_publication(1, 6_200, true)
                .unwrap();
            actor.schedule(None).await;
            assert_eq!(state.borrow().alarm, Some(6_200));

            // Release VCS -> run_vcs_task completes and reschedules with busy=false.
            vcs_gate.notify_waiters();
            yield_tasks().await;
            assert!(!actor.vcs_running.get());
        })
        .await;
}

#[tokio::test]
async fn close_for_delete_uses_root_line_closable_and_refused_returns_true() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;

            // Submit a root command so the tree is not directly quiescent.
            let (stream, submit) = submit_envelope(2, "cmd-1");
            actor.deliver(&stream, &[submit], 0).await.unwrap();
            yield_tasks().await;

            // Root line reports no closable commands -> close_for_delete refuses.
            assert!(!actor.close_for_delete().await.unwrap());
            assert_eq!(state.borrow().closable_calls.len(), 1);

            // Root line reports "cmd-1" as closable -> close_for_delete succeeds and arms fallback.
            state.borrow_mut().closable = Ok(Some(vec!["cmd-1".to_owned()]));
            assert!(actor.close_for_delete().await.unwrap());
            assert!(state.borrow().alarm.is_some());

            // A refused older-revision tree closes for delete immediately without touching lines.
            let (platform, ref_state) = MockPlatform::new(1_000);
            let refused = Rc::new(TreeActor::refused(
                2,
                "older revision".to_owned(),
                false,
                platform,
            ));
            assert!(refused.close_for_delete().await.unwrap());
            assert_eq!(ref_state.borrow().closable_calls, Vec::<String>::new());
        })
        .await;
}

#[tokio::test]
async fn forget_waits_for_vcs_retries_busy_line_and_erases_storage() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;

            assert!(actor.close_for_delete().await.unwrap());
            assert_eq!(actor.forget().await.unwrap(), ForgetReply::Forgetting);

            // Hold the background VCS task open so erase() must wait for it
            // before calling forget_line; then fail forget_line twice before succeeding.
            let vcs_gate = Rc::new(Notify::new());
            {
                let mut s = state.borrow_mut();
                s.vcs_gate = Some(Rc::clone(&vcs_gate));
                s.forget_replies.push_back(Ok(false));
                s.forget_replies.push_back(Err("line transient".into()));
                s.forget_replies.push_back(Ok(true));
            }

            state.borrow_mut().now_ms = 2_000;
            let alarm_actor = Rc::clone(&actor);
            let first_alarm = tokio::task::spawn_local(async move { alarm_actor.alarm().await });
            yield_tasks().await;
            // While VCS is still in flight, erase() has not started forgetting lines.
            assert!(actor.vcs_running.get());
            assert_eq!(state.borrow().forget_calls, Vec::<String>::new());
            assert!(!state.borrow().erased);

            // Release VCS -> erase() resumes, hits busy line -> schedules 2s backoff.
            state.borrow_mut().vcs_gate = None;
            vcs_gate.notify_waiters();
            first_alarm.await.unwrap().unwrap();
            yield_tasks().await;
            assert!(!state.borrow().erased);
            assert_eq!(state.borrow().forget_calls.len(), 1);
            // Failure 1 on forget => FORGET_RETRY_MS (2_000) => 4_000.
            assert_eq!(state.borrow().alarm, Some(4_000));

            state.borrow_mut().now_ms = 4_000;
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(!state.borrow().erased);
            // Failure 2 on forget => 4_000ms => 8_000.
            assert_eq!(state.borrow().alarm, Some(8_000));

            // Third alarm succeeds -> forgets line and erases tree storage.
            state.borrow_mut().now_ms = 8_000;
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(state.borrow().erased);
            assert_eq!(state.borrow().alarm, None);
            assert_eq!(actor.admission(), TreeAdmission::Forgotten);
            assert_eq!(actor.forget().await.unwrap(), ForgetReply::Forgotten);
        })
        .await;
}

#[tokio::test]
async fn an_early_alarm_asks_a_closing_line_again_without_lengthening_the_wait() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(actor.close_for_delete().await.unwrap());
            assert_eq!(actor.forget().await.unwrap(), ForgetReply::Forgetting);

            state.borrow_mut().forget_replies = (0..8).map(|_| Ok(false)).collect();
            let alarm_at = async |now| {
                state.borrow_mut().now_ms = now;
                actor.alarm().await.unwrap();
                yield_tasks().await;
                (state.borrow().forget_calls.len(), state.borrow().alarm)
            };
            assert_eq!(alarm_at(2_000).await, (1, Some(4_000)));
            for asked in 2..=6 {
                assert_eq!(alarm_at(2_001).await, (asked, Some(4_000)));
            }
            // The wait ran out, so the next one is longer.
            assert_eq!(alarm_at(4_000).await, (7, Some(8_000)));
            assert_eq!(alarm_at(7_999).await, (8, Some(8_000)));
            assert!(!state.borrow().erased);

            // The line has ended: an early alarm erases at once.
            assert_eq!(alarm_at(7_999).await, (9, None));
            assert!(state.borrow().erased);
        })
        .await;
}

#[tokio::test]
async fn forgetting_tree_clamps_distant_timer_to_forget_retry_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("tree.sqlite3");
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "foreign_keys", true).unwrap();
            let db = NativeDatabase::hosted(conn);
            let (platform, state) = MockPlatform::new(1_000);
            let coordinator = TreeCoordinator::open(TREE_ID.to_owned(), db, 1_000).unwrap();
            let actor = Rc::new(TreeActor::new(coordinator, platform));
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;

            assert!(actor.close_for_delete().await.unwrap());
            actor.alarm().await.unwrap();
            yield_tasks().await;
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert_eq!(actor.coordinator().unwrap().next_alarm().unwrap(), None);
            actor.coordinator().unwrap().mark_forgetting().unwrap();

            // Plant a distant future `vcs_step` timer (as an idle workspace
            // reclamation timer at +600s leaves in `object_protocol_timer`).
            let distant_deadline = 601_000_i64;
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            let generation: Vec<u8> = raw
                .query_row(
                    "SELECT generation FROM cloud_admission LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            raw.execute(
                "INSERT INTO object_protocol_timer(kind, key, generation, deadline, seq) \
                 VALUES('vcs_step', 'reclaim:ws-c1', ?1, ?2, NULL)",
                rusqlite::params![generation, distant_deadline],
            )
            .unwrap();
            drop(raw);
            assert_eq!(
                actor.coordinator().unwrap().next_alarm().unwrap(),
                Some(distant_deadline)
            );

            // Even with a distant timer in storage, `schedule()` on a forgetting
            // tree must clamp the alarm to `now + FORGET_RETRY_MS` rather than
            // stranding the deleted tree for 10 minutes.
            actor.schedule(Some(false)).await;
            assert_eq!(
                state.borrow().alarm,
                Some(1_000 + i64::try_from(FORGET_RETRY_MS).unwrap())
            );
        })
        .await;
}

#[tokio::test]
async fn refused_and_retry_later_states_behave_exact() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            // Refused tree without forget marker: fences deliveries, alarm is no-op, forget erases.
            let (platform, state) = MockPlatform::new(1_000);
            let refused = Rc::new(TreeActor::refused(2, "too old".to_owned(), false, platform));
            let (stream, env) = create_envelope(1);
            let outcome = refused.deliver(&stream, &[env], 0).await.unwrap();
            assert!(matches!(
                outcome,
                DeliverOutcome::Replies(ref r)
                    if matches!(&r[0], Delivery::Receipt(rc) if rc.settlement == Settlement::Fenced)
            ));
            refused.alarm().await.unwrap();
            assert!(!state.borrow().erased);
            assert_eq!(refused.forget().await.unwrap(), ForgetReply::Forgotten);
            assert!(state.borrow().erased);

            // Refused tree with forget marker: alarm erases immediately.
            let (platform, state) = MockPlatform::new(1_000);
            let refused_forgetting =
                Rc::new(TreeActor::refused(2, "too old".to_owned(), true, platform));
            refused_forgetting.alarm().await.unwrap();
            assert!(state.borrow().erased);
            assert_eq!(refused_forgetting.admission(), TreeAdmission::Forgotten);

            // RetryLater tree returns RetryLater on deliver/attach/forget, None on directory, false on has_line.
            let (platform, state) = MockPlatform::new(1_000);
            let newer = Rc::new(TreeActor::retry_later(99, 10, platform));
            let (stream, env) = create_envelope(1);
            assert_eq!(
                newer.deliver(&stream, &[env], 0).await.unwrap(),
                DeliverOutcome::RetryLater
            );
            assert_eq!(
                newer.attach(TREE_ID, None).unwrap(),
                AttachOutcome::RetryLater
            );
            assert_eq!(newer.directory().unwrap(), None);
            assert!(!newer.has_line("line:abc").unwrap());
            assert_eq!(
                newer.forget().await.unwrap(),
                ForgetReply::RetryLater {
                    revision: 99,
                    supported_revision: 10
                }
            );
            newer.alarm().await.unwrap();
            assert_eq!(state.borrow().alarm_writes, Vec::<Option<i64>>::new());
        })
        .await;
}

#[tokio::test]
async fn pair_machines_caches_for_ttl_and_coalesces_concurrent_reads() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(10_000);
            let gate = Rc::new(Notify::new());
            state.borrow_mut().paired_gate = Some(Rc::clone(&gate));

            // Launch two concurrent pair_machines calls while the read is blocked.
            let a1 = Rc::clone(&actor);
            let a2 = Rc::clone(&actor);
            let t1 = tokio::task::spawn_local(async move { a1.pair_machines().await });
            let t2 = tokio::task::spawn_local(async move { a2.pair_machines().await });
            yield_tasks().await;
            assert_eq!(state.borrow().paired_reads, 1);

            gate.notify_waiters();
            t1.await.unwrap();
            t2.await.unwrap();
            assert_eq!(state.borrow().paired_reads, 1);

            // Within 10s TTL -> cached, no new read.
            state.borrow_mut().paired_gate = None;
            state.borrow_mut().now_ms = 19_999;
            actor.pair_machines().await;
            assert_eq!(state.borrow().paired_reads, 1);

            // At 10s TTL -> refreshes.
            state.borrow_mut().now_ms = 20_000;
            actor.pair_machines().await;
            assert_eq!(state.borrow().paired_reads, 2);
        })
        .await;
}

#[tokio::test]
async fn read_pass_throughs_and_process_targets_work() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _state) = open_actor(1_000);
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;

            let expected_line = line_for_node(TREE_ID, TREE_ID).unwrap();
            assert_eq!(
                actor.root_line().unwrap().as_deref(),
                Some(format!("line:{}", expected_line.as_str()).as_str())
            );
            assert!(actor.root_turn().unwrap().is_none());
            assert!(actor.fork_source().unwrap().is_some());
            assert!(actor.directory().unwrap().is_some());
            assert!(matches!(
                actor.attach(TREE_ID, None).unwrap(),
                AttachOutcome::Frame(Some(_))
            ));
            assert!(actor.topology().await.unwrap().is_some());
            assert!(actor.call_target(None, "call-1").unwrap().is_some());

            let targets = actor.process_targets(None).unwrap();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].agent_id, TREE_ID);
            assert_eq!(targets[0].parent_agent_id, None);
            assert_eq!(targets[0].runner_id.as_deref(), Some("fixture-runner"));
            assert_eq!(targets[0].line_id.as_deref(), Some(expected_line.as_str()));
            assert_eq!(actor.process_targets(Some(TREE_ID)).unwrap().len(), 1);
            assert_eq!(actor.process_targets(Some("missing")).unwrap(), Vec::new());
        })
        .await;
}

#[tokio::test]
async fn partial_batch_failure_still_owes_publication_and_schedules_alarm() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            let (stream, create) = create_envelope(1);
            // Invalid second envelope (mismatched stream) fails the batch check,
            // whereas a valid single envelope commits and triggers publication.
            let mut bad = create.clone();
            bad.stream.src = "other".to_owned();
            let err = actor.deliver(&stream, &[create, bad], 0).await.unwrap_err();
            assert!(err.to_string().contains("invalid tree delivery batch"));
            // Even on failure, fallback alarm was armed and schedule ran.
            assert_ne!(state.borrow().alarm_writes, Vec::new());

            // Negative ack is rejected without touching storage or alarms.
            let prev_writes = state.borrow().alarm_writes.len();
            let (stream, create) = create_envelope(1);
            let err = actor.deliver(&stream, &[create], -1).await.unwrap_err();
            assert!(err.to_string().contains("invalid tree delivery sequence"));
            assert_eq!(state.borrow().alarm_writes.len(), prev_writes);

            // Empty batch returns empty replies without touching alarms.
            let outcome = actor.deliver(&stream, &[], 0).await.unwrap();
            assert_eq!(outcome, DeliverOutcome::Replies(Vec::new()));
            assert_eq!(state.borrow().alarm_writes.len(), prev_writes);
        })
        .await;
}

#[tokio::test]
async fn alarm_write_is_skipped_when_deadline_unchanged() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            let writes_before = state.borrow().alarm_writes.len();
            actor.init().await;
            // Alarm starts as None and next_alarm is None -> zero writes.
            assert_eq!(state.borrow().alarm_writes.len(), writes_before);

            // Marking forgetting schedules FORGET_RETRY_MS once, and a second schedule is a no-op.
            actor.coordinator().unwrap().mark_forgetting().unwrap();
            actor.schedule(Some(false)).await;
            assert_eq!(state.borrow().alarm, Some(3_000));
            let writes_after_first = state.borrow().alarm_writes.len();
            actor.schedule(Some(false)).await;
            assert_eq!(state.borrow().alarm_writes.len(), writes_after_first);
        })
        .await;
}

#[tokio::test]
async fn erase_storage_failure_propagates_and_does_not_report_forgotten() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            // Refused tree: failed erase_storage propagates Err, keeps Refused
            // state so Home / alarm retry succeeds cleanly.
            let (platform, state) = MockPlatform::new(1_000);
            state
                .borrow_mut()
                .erase_failures
                .push_back("storage IO failure".to_owned());
            let refused = Rc::new(TreeActor::refused(2, "too old".to_owned(), true, platform));
            assert!(refused.forget().await.is_err());
            assert!(!state.borrow().erased);
            assert!(matches!(refused.admission(), TreeAdmission::Refused { .. }));

            // Alarm retry now succeeds and transitions to Forgotten.
            refused.alarm().await.unwrap();
            assert!(state.borrow().erased);
            assert_eq!(refused.admission(), TreeAdmission::Forgotten);

            // Admitted tree: failed erase_storage propagates Err out of alarm(),
            // leaves state as RetryLater (Erasing, never Forgotten), and a retried
            // alarm finishes erasing storage cleanly.
            let (actor, state) = open_actor(1_000);
            let (stream, create) = create_envelope(1);
            actor.deliver(&stream, &[create], 0).await.unwrap();
            actor.alarm().await.unwrap();
            yield_tasks().await;
            assert!(actor.close_for_delete().await.unwrap());
            assert_eq!(actor.forget().await.unwrap(), ForgetReply::Forgetting);
            state
                .borrow_mut()
                .erase_failures
                .push_back("deleteAll failed".to_owned());
            state.borrow_mut().now_ms = 2_000;
            let err = actor.alarm().await.unwrap_err();
            assert!(err.to_string().contains("deleteAll failed"));
            assert!(!state.borrow().erased);
            assert_ne!(actor.admission(), TreeAdmission::Forgotten);
            assert!(matches!(
                actor.admission(),
                TreeAdmission::RetryLater { .. }
            ));

            // Retried alarm finishes erase_storage and transitions to Forgotten.
            actor.alarm().await.unwrap();
            assert!(state.borrow().erased);
            assert_eq!(actor.admission(), TreeAdmission::Forgotten);
        })
        .await;
}

#[tokio::test]
async fn dropped_unpolled_vcs_spawn_releases_guard() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, state) = open_actor(1_000);
            state.borrow_mut().drop_spawns = true;
            actor.start_vcs();
            // Even though the spawned future was dropped unpolled, VcsGuard
            // cleared `vcs_running` so `wait_vcs()` returns immediately.
            assert!(!actor.vcs_running.get());
            actor.wait_vcs().await;
        })
        .await;
}
