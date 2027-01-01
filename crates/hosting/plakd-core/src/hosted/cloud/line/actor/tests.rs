#![expect(
    clippy::redundant_closure,
    reason = "a function path cannot name the transaction's higher-ranked lifetime"
)]

use std::cell::{Cell, RefCell};

use futures_channel::oneshot;
use futures_util::FutureExt as _;
use plakd_wire_types::notice_remedy::AccountTarget;
use plakous::sessions::SessionBackend;

use super::*;
use crate::hosted::cloud::line::tests::{OPERATION, TREE, create, line_id};
use crate::hosted::cloud::sql::{NativeDatabase, Sql as _};
use crate::hosted::cloud::tree::TopologyTool;
use crate::hosted::cloud::{Expectations, Receipt, Settlement};
use crate::hosted::product::line_object;

mod unfinished;
mod upgrade_continuity;

/// A host whose first delivery waits on a gate the test controls.
struct FakeHost {
    db: NativeDatabase,
    gate: RefCell<Option<oneshot::Receiver<()>>>,
    delivered: RefCell<Vec<String>>,
    /// Every delivered frame's body, in delivery order.
    bodies: RefCell<Vec<serde_json::Value>>,
    /// The tree's answer to the next facts, when it is not the usual one.
    answer: RefCell<Option<serde_json::Value>>,
    /// Every live delta the line sent.
    live: RefCell<Vec<serde_json::Value>>,
    /// Builds the line's agent; without one, configuring fails transiently.
    builder: Option<Box<dyn Fn() -> AgentBuilder>>,
    /// Whether that is because nobody signed in to the account.
    signed_out: Cell<bool>,
    /// Holds the next configure until it resolves.
    slow: RefCell<Option<oneshot::Receiver<()>>>,
    flush_wakes: Cell<u32>,
    alarm_writes: Cell<u32>,
    deleted_images: RefCell<Vec<String>>,
    fail_release: Cell<bool>,
    now: Cell<i64>,
    configures: Cell<u32>,
    /// Deliveries left to fail.
    failing: Cell<u32>,
    delivery_failures: Cell<u32>,
    /// The line gets no further than its first live text until the turn ends.
    stuck: Cell<bool>,
}

impl LineHost for FakeHost {
    type Database = NativeDatabase;

    fn database(&self) -> &NativeDatabase {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        self.now.get()
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
        _: RunnerTools,
        _: bool,
        _: &'a SetupTimes,
    ) -> LocalFuture<'a, std::result::Result<AgentBuilder, ConfigureFailure>> {
        self.configures.set(self.configures.get() + 1);
        let built = self.builder.as_ref().map(|build| build());
        let slow = self.slow.take();
        Box::pin(async {
            if let Some(slow) = slow {
                let _ = slow.await;
            }
            built.ok_or_else(|| {
                if self.signed_out.get() {
                    ConfigureFailure::LoginRequired
                } else {
                    ConfigureFailure::Transient("gateway unreachable".into())
                }
            })
        })
    }

    fn runner(&self, _: &str) -> Option<RunnerRoute> {
        None
    }

    fn seed<'a>(
        &'a self,
        _: &'a HistorySeed,
        _: &'a str,
        _: AgentBuilder,
    ) -> LocalFuture<'a, std::result::Result<(AgentSessions, OpenedSession), SeedFailure>> {
        Box::pin(async { Err(SeedFailure::Refused("not under test".to_owned())) })
    }

    fn deliver<'a>(
        &'a self,
        _: &'a str,
        batch: &'a [Envelope],
        _: i64,
    ) -> LocalFuture<'a, std::result::Result<Vec<Delivery>, HostError>> {
        let gate = self.gate.borrow_mut().take();
        let failing = self.failing.get();
        self.failing.set(failing.saturating_sub(1));
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            if failing > 0 {
                return Err("tree unreachable".into());
            }
            self.delivered
                .borrow_mut()
                .extend(batch.iter().map(|frame| frame.msg_id.clone()));
            self.bodies
                .borrow_mut()
                .extend(batch.iter().map(|frame| frame.body.clone()));
            Ok(batch
                .iter()
                .map(|frame| {
                    Delivery::Receipt(Receipt {
                        proto: frame.proto,
                        admitted_revision: 1,
                        stream: frame.stream.clone(),
                        seq: frame.seq,
                        msg_id: frame.msg_id.clone(),
                        settlement: Settlement::Applied(
                            (frame.body["kind"] == "facts")
                                .then(|| self.answer.take())
                                .flatten()
                                .unwrap_or_default(),
                        ),
                    })
                })
                .collect())
        })
    }

    fn live(&self, deltas: &LineDeltas) {
        self.live.borrow_mut().extend(deltas.body.iter().cloned());
    }

    fn alarm(&self, _: Option<i64>) {
        self.alarm_writes.set(self.alarm_writes.get() + 1);
    }

    fn delete_command_images<'a>(
        &'a self,
        command: &'a str,
    ) -> LocalFuture<'a, std::result::Result<(), HostError>> {
        Box::pin(async move {
            if self.fail_release.replace(false) {
                return Err("home unavailable".into());
            }
            self.deleted_images.borrow_mut().push(command.to_owned());
            Ok(())
        })
    }

    fn report(&self, _: &str) {}

    fn cut(&self, cut: LineCut) -> LocalFuture<'_, ()> {
        let stuck = self.stuck.get() && cut == LineCut::Streaming;
        Box::pin(async move {
            if stuck {
                std::future::pending::<()>().await;
            }
        })
    }

    fn wake_flush(&self) {
        self.flush_wakes.set(self.flush_wakes.get() + 1);
    }

    fn delivery_failed(&self) -> u32 {
        self.delivery_failures.set(self.delivery_failures.get() + 1);
        self.delivery_failures.get()
    }

    fn delivery_settled(&self) {
        self.delivery_failures.set(0);
    }
}

fn actor(gate: oneshot::Receiver<()>) -> LineActor<FakeHost> {
    let sessions = SessionBackend::memory()
        .and_then(AgentSessions::new)
        .unwrap();
    actor_with(gate, sessions, None)
}

fn actor_with(
    gate: oneshot::Receiver<()>,
    sessions: AgentSessions,
    builder: Option<Box<dyn Fn() -> AgentBuilder>>,
) -> LineActor<FakeHost> {
    let db = NativeDatabase::hosted(rusqlite::Connection::open_in_memory().unwrap());
    let object = db
        .transaction(|tx| super::super::admit(tx, line_object(&line_id()), 0))
        .unwrap();
    let host = FakeHost {
        db,
        gate: RefCell::new(Some(gate)),
        delivered: RefCell::new(Vec::new()),
        bodies: RefCell::new(Vec::new()),
        answer: RefCell::default(),
        live: RefCell::new(Vec::new()),
        builder,
        signed_out: Cell::new(false),
        slow: RefCell::default(),
        flush_wakes: Cell::new(0),
        alarm_writes: Cell::new(0),
        deleted_images: RefCell::default(),
        fail_release: Cell::new(false),
        now: Cell::new(100),
        configures: Cell::new(0),
        failing: Cell::new(0),
        delivery_failures: Cell::new(0),
        stuck: Cell::new(false),
    };
    let actor = LineActor::new(host, object, sessions);
    let envelope = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq: 1,
        msg_id: "create".to_owned(),
        expect: Expectations::default(),
        body: serde_json::to_value(create(OPERATION)).unwrap(),
    };
    actor.receive(&envelope, 0).unwrap();
    actor
}

#[tokio::test]
async fn only_a_recorded_steer_rejection_consumes_the_prompt_and_images() {
    let actor = actor(oneshot::channel().1);
    actor
        .transaction(|tx| super::super::queue_line_steer(tx, "steer", "keep me", 100))
        .unwrap();
    let pending = || {
        actor
            .inspect(|tx| super::super::pending_steers(tx, "turn"))
            .unwrap()
    };
    actor.settle_steer("steer", CommandAckDisposition::Rejected, None);
    assert_eq!(pending()[0].text, "keep me");
    assert_eq!(
        actor.take_alarm().unwrap().release_images,
        Vec::<String>::new()
    );
    assert!(actor.host.deleted_images.borrow().is_empty());
    actor.settle_steer(
        "steer",
        CommandAckDisposition::Rejected,
        Some(FeedSeq::new(7)),
    );
    assert_eq!(pending(), Vec::new());
    actor.host.fail_release.set(true);
    actor
        .release_images(actor.take_alarm().unwrap().release_images)
        .await;
    assert!(actor.host.deleted_images.borrow().is_empty());
    actor.host.now.set(30_000);
    actor
        .release_images(actor.take_alarm().unwrap().release_images)
        .await;
    assert_eq!(*actor.host.deleted_images.borrow(), ["steer"]);
    actor.host.now.set(60_000);
    assert_eq!(
        actor.take_alarm().unwrap().release_images,
        Vec::<String>::new()
    );
}

#[test]
fn reads_and_equal_deadlines_do_not_republish_the_alarm() {
    let actor = actor(oneshot::channel().1);
    let writes = actor.host.alarm_writes.get();
    assert!(writes > 0);
    actor.state().unwrap();
    actor.queue().unwrap();
    actor.transaction(|_| Ok(())).unwrap();
    assert_eq!(actor.host.alarm_writes.get(), writes);
    actor.take_alarm().unwrap();
    assert_eq!(actor.host.alarm_writes.get(), writes + 1);
}

#[test]
fn a_dropped_flush_leaves_the_outbox_deliverable() {
    let (_open, gate) = oneshot::channel();
    let actor = actor(gate);
    actor
        .transaction(|protocol| {
            super::super::topology_call(
                protocol,
                "topology:x",
                &TopologyTool::ListAgents(
                    crate::orchestration::protocol::ListAgentsRequest::default(),
                ),
                false,
                100,
            )
        })
        .unwrap();
    // The first delivery never completes; the turn that awaited it ends.
    assert!(actor.flush().now_or_never().is_none());
    assert!(actor.host().delivered.borrow().is_empty());
    // Without the gate, delivery completes on the first poll.
    assert!(actor.flush().now_or_never().is_some());
    assert_eq!(*actor.host().delivered.borrow(), ["topology:x"]);
}

/// The head's armed redelivery delay from the host's clock.
fn redelivery_delay(actor: &LineActor<FakeHost>) -> i64 {
    let deadline = actor
        .transaction(|protocol| {
            Ok(protocol.sql().optional(
                concat!(
                    "SELECT ",
                    crate::sql_i64!("deadline"),
                    " FROM object_protocol_timer WHERE kind='redelivery'"
                ),
                &[],
                |row| row.i64(0),
            )?)
        })
        .unwrap()
        .unwrap();
    deadline - actor.host().now.get()
}

#[test]
fn failed_redeliveries_back_off_to_the_cap_and_a_settled_one_resets() {
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    actor
        .transaction(|protocol| {
            super::super::topology_call(
                protocol,
                "topology:x",
                &TopologyTool::ListAgents(
                    crate::orchestration::protocol::ListAgentsRequest::default(),
                ),
                false,
                100,
            )
        })
        .unwrap();
    actor.host().failing.set(13);
    // Deliveries that fail before the redelivery is due, as each commit of
    // a turn tries one, keep its schedule.
    for _ in 0..3 {
        assert!(actor.flush().now_or_never().is_some());
        assert_eq!(redelivery_delay(&actor), 2_000);
    }
    // Each failed due redelivery backs the next one off.
    let mut delays = Vec::new();
    for _ in 0..10 {
        let due = actor.host().now.get() + redelivery_delay(&actor);
        actor.host().now.set(due);
        actor.take_alarm().unwrap();
        assert!(
            redelivery_delay(&actor) > 0,
            "no overdue alarm during delivery"
        );
        assert!(actor.flush().now_or_never().is_some());
        delays.push(redelivery_delay(&actor));
    }
    assert_eq!(
        delays,
        [
            2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000, 300_000
        ]
    );
    // A settled delivery resets the backoff: the next failure is fast again.
    assert!(actor.flush().now_or_never().is_some());
    assert!(!actor.host().delivered.borrow().is_empty());
    actor
        .transaction(|protocol| {
            super::super::topology_call(
                protocol,
                "topology:y",
                &TopologyTool::ListAgents(
                    crate::orchestration::protocol::ListAgentsRequest::default(),
                ),
                false,
                100,
            )
        })
        .unwrap();
    actor.host().failing.set(1);
    let due = actor.host().now.get() + redelivery_delay(&actor);
    actor.host().now.set(due);
    assert!(actor.flush().now_or_never().is_some());
    assert_eq!(redelivery_delay(&actor), 2_000);
}

#[test]
fn a_served_topology_call_asks_for_a_detached_flush() {
    let (_open, gate) = oneshot::channel();
    let actor = actor(gate);
    let (port, requests) = super::super::topology::topology_port();
    actor.attach_topology(requests);
    let (reply, _answer) = oneshot::channel();
    port.send_for_test(TopologyRequest {
        call: "topology:y".to_owned(),
        tool: TopologyTool::ListAgents(crate::orchestration::protocol::ListAgentsRequest::default()),
        nested: false,
        reply,
    });
    // Serving never completes; one poll records the call and wakes a flush.
    assert!(actor.serve_topology().now_or_never().is_none());
    assert_eq!(actor.host().flush_wakes.get(), 1);
    assert!(actor.host().delivered.borrow().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn transient_configure_failures_back_off_and_never_refuse() {
    let (_open, gate) = oneshot::channel();
    let actor = actor(gate);
    let mut previous = None;
    for attempt in 1..=20 {
        let not_before = actor
            .transaction(|protocol| super::super::configure_not_before(protocol))
            .unwrap();
        // A wake before the durable retry time does not configure.
        if let Some(not_before) = not_before {
            actor.host().now.set(not_before - 1);
            actor.drive().await;
            assert_eq!(actor.host().configures.get(), attempt - 1);
            actor.host().now.set(not_before);
            let delay = not_before - previous.unwrap_or(0);
            assert!(delay <= super::super::LINE_RETRY_MS.1, "{delay}");
        }
        previous = Some(actor.host().now.get());
        actor.drive().await;
        assert_eq!(actor.host().configures.get(), attempt);
    }
    let state = actor.state().unwrap().unwrap();
    assert_eq!(state.phase, Phase::Open);
    assert!(!state.created);
    let last = actor
        .transaction(|protocol| super::super::configure_not_before(protocol))
        .unwrap()
        .unwrap();
    assert_eq!(last - previous.unwrap(), super::super::LINE_RETRY_MS.1);
}

/// Drives `actor` once its configure retry time, if any, has come.
async fn configure_now(actor: &LineActor<FakeHost>) {
    if let Some(not_before) = actor
        .transaction(|protocol| super::super::configure_not_before(protocol))
        .unwrap()
    {
        actor.host().now.set(not_before);
    }
    actor.drive().await;
}

/// A line yet to create its session records no composition before its
/// host resolves it.
#[tokio::test(flavor = "current_thread")]
async fn a_line_records_no_composition_before_its_host_resolves_it() {
    use crate::hosted::cloud::line::composition;
    let (_open, gate) = oneshot::channel();
    let fresh = actor(gate);
    configure_now(&fresh).await;
    assert_eq!(fresh.host().configures.get(), 1);
    assert_eq!(composition::pinned(fresh.host().database()).unwrap(), None);
}

/// A prompt that waits on a failing configure tells the tree the reason, once
/// while it stays the same; the operator's withdraw then drops it unstarted
/// and the tree hears it as a withdrawal.
#[tokio::test(flavor = "current_thread")]
async fn a_waiting_prompt_is_reported_and_withdraws_unstarted() {
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    prompt(&actor, 2, "cmd-1", None);
    for _ in 0..5 {
        actor
            .host()
            .now
            .set(actor.host().now.get() + super::super::LINE_RETRY_MS.1);
        actor.drive().await;
        actor.flush().await;
    }
    assert_eq!(actor.host().configures.get(), 5);
    let deferred = kinds(&actor, "line_deferred");
    assert_eq!(deferred.len(), 1, "{deferred:?}");
    assert_eq!(deferred[0]["command"], "cmd-1");
    assert_eq!(deferred[0]["reason"], "gateway unreachable");
    assert_eq!(deferred[0]["login"], json!(null));

    assert!(
        actor
            .edit_queue(&super::super::QueueEdit::Withdraw)
            .unwrap()
    );
    // The withdrawal is due at once, without waiting out the backoff.
    actor.drive().await;
    actor.flush().await;
    assert_eq!(
        actor.host().configures.get(),
        5,
        "a withdrawn prompt configured"
    );
    assert!(actor.state().unwrap().unwrap().turn.is_none());
    let withdrawn = kinds(&actor, "queue_withdrawn");
    assert_eq!(withdrawn.len(), 1, "{withdrawn:?}");
    assert_eq!(withdrawn[0]["command"], "cmd-1");
    // Nothing is left to withdraw.
    assert!(
        !actor
            .edit_queue(&super::super::QueueEdit::Withdraw)
            .unwrap()
    );
}

/// The line's next configure time.
fn next_configure(actor: &LineActor<FakeHost>) -> i64 {
    let next = actor.transaction(|protocol| super::super::configure_not_before(protocol));
    next.unwrap().unwrap()
}

/// How long `actor` waits after each of its next `times` configures.
async fn delays(actor: &LineActor<FakeHost>, times: usize) -> Vec<i64> {
    let mut delays = Vec::new();
    for _ in 0..times {
        let before = actor.host().configures.get();
        configure_now(actor).await;
        assert_eq!(actor.host().configures.get(), before + 1);
        delays.push(next_configure(actor) - actor.host().now.get());
    }
    delays
}

/// Runs what the alarm at the current time finds due.
async fn alarm(actor: &LineActor<FakeHost>) {
    let work = actor.take_alarm().unwrap();
    super::super::ops::run_alarm_work(actor, work).await;
}

const HOUR_MS: i64 = 3_600_000;

/// Only a prompt that waits for a sign-in is tried as rarely as once an hour.
#[tokio::test(flavor = "current_thread")]
async fn a_prompt_that_waits_for_a_sign_in_is_tried_ever_more_rarely() {
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    actor.host().signed_out.set(true);
    // Nobody waits for this line yet.
    assert_eq!(delays(&actor, 10).await[7..], [256_000, 300_000, 300_000]);

    prompt(&actor, 2, "cmd-1", None);
    let waits = delays(&actor, 13).await;
    assert_eq!(waits[..2], [2_000, 4_000]);
    assert_eq!(waits[9..], [1_024_000, 2_048_000, HOUR_MS, HOUR_MS]);
    actor.host().signed_out.set(false);
    assert_eq!(delays(&actor, 2).await, [300_000; 2]);
    actor.host().signed_out.set(true);
    assert_eq!(delays(&actor, 1).await, [HOUR_MS]);
}

/// A sign-in, and the user's own wish, end the wait at once. During a try they
/// start no second one beside it, but it may have read the account before the
/// sign-in ended, so the next follows soon.
#[tokio::test(flavor = "current_thread")]
async fn a_sign_in_ends_the_wait_of_a_line() {
    use super::super::QueueEdit::{Recover, SignedIn};
    for (edit, during) in [
        (SignedIn, false),
        (SignedIn, true),
        (Recover, false),
        (Recover, true),
    ] {
        let (open, gate) = oneshot::channel();
        drop(open);
        let actor = actor(gate);
        assert!(!actor.edit_queue(&SignedIn).unwrap(), "nothing waits");
        actor.host().signed_out.set(true);
        prompt(&actor, 2, "cmd-1", None);
        delays(&actor, 13).await;
        let before = actor.host().configures.get();
        let press = async || {
            for _ in 0..2 {
                actor.edit_queue(&edit).unwrap();
                alarm(&actor).await;
            }
        };
        if during {
            actor.host().now.set(next_configure(&actor));
            let (done, slow) = oneshot::channel();
            *actor.host().slow.borrow_mut() = Some(slow);
            let press = async {
                tokio::task::yield_now().await;
                press().await;
                done.send(()).unwrap();
            };
            futures_util::future::join(actor.drive(), press).await;
            alarm(&actor).await;
        } else {
            assert!(actor.edit_queue(&edit).unwrap());
            alarm(&actor).await;
        }
        let case = format!("{edit:?} {during}");
        assert_eq!(actor.host().configures.get(), before + 1, "{case}");
        assert_eq!(next_configure(&actor), actor.host().now.get() + 2_000);
    }
}

/// While the tree could not be reached the reason became another. The tree
/// first takes the report that waited, and hears the current one right after.
#[tokio::test(flavor = "current_thread")]
async fn an_outdated_report_is_corrected_as_soon_as_the_tree_took_it() {
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    prompt(&actor, 2, "cmd-1", None);
    actor.host().signed_out.set(true);
    actor.host().failing.set(1_000);
    delays(&actor, 13).await;
    actor.host().signed_out.set(false);
    assert_eq!(delays(&actor, 1).await, [300_000]);
    let told = || {
        let told = kinds(&actor, "line_deferred").into_iter();
        told.map(|told| told["reason"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(told(), [""; 0]);

    actor.host().failing.set(0);
    let before = actor.host().configures.get();
    actor.flush().await;
    let now = actor.host().now.get();
    for _ in 0..3 {
        alarm(&actor).await;
    }
    assert_eq!(actor.host().now.get(), now);
    assert_eq!(
        told(),
        ["openrouter needs a sign-in", "gateway unreachable"]
    );
    assert_eq!(actor.host().configures.get(), before + 1, "one try told it");

    // One of a prompt that was taken back since has no try to give.
    actor.host().failing.set(1_000);
    actor.host().signed_out.set(true);
    delays(&actor, 1).await;
    let withdraw = &super::super::QueueEdit::Withdraw;
    assert!(actor.edit_queue(withdraw).unwrap());
    actor.drive().await;
    prompt(&actor, 3, "cmd-2", None);
    delays(&actor, 3).await;
    let next = next_configure(&actor);
    actor
        .transaction(|protocol| {
            super::super::recheck_reported(protocol, "line-deferred:cmd-1:1:x", next - 1)
        })
        .unwrap();
    assert_eq!(next_configure(&actor), next);
}

/// The tree hears each reason again after another one, a busy runner's as any
/// other, and in order. While it cannot be reached one report waits, whether
/// the reason stays or alternates, and what holds by then follows it.
#[tokio::test(flavor = "current_thread")]
async fn reports_of_a_waiting_prompt_follow_its_reason_and_do_not_pile_up() {
    use super::super::{defer_busy, defer_configure};
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    prompt(&actor, 2, "cmd-1", None);
    let waits = |reason: &str| {
        let now = actor.host().now.get() + 1_000;
        actor.host().now.set(now);
        let login = (reason == "login").then(|| AccountTarget::from_account("claude"));
        actor
            .transaction(|protocol| match reason {
                "busy" => defer_busy(protocol, reason, now),
                _ => defer_configure(protocol, reason, login, now),
            })
            .unwrap();
    };
    let pending = || {
        let frames = actor.transaction(|protocol| protocol.pending(TREE, 64));
        frames.unwrap().len()
    };
    let told = || {
        let told = kinds(&actor, "line_deferred").into_iter();
        told.map(|told| told["reason"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    actor.flush().await;
    let sent = ["busy", "busy", "login", "login", "busy", "gateway", "busy"];
    for reason in sent {
        waits(reason);
        actor.flush().await;
    }
    let mut heard = vec!["busy", "login", "busy", "gateway", "busy"];
    assert_eq!(told(), heard);

    for reasons in [["login", "login"], ["gateway", "busy"]] {
        for _ in 0..10 {
            reasons.into_iter().for_each(waits);
        }
        assert_eq!(pending(), 1, "{reasons:?}");
        actor.flush().await;
        assert_eq!(pending(), 0);
        reasons.into_iter().for_each(waits);
        actor.flush().await;
        heard.push(reasons[0]);
        if reasons[1] != reasons[0] {
            // The first of the last two is the one that was told already.
            heard.push(reasons[1]);
        }
        assert_eq!(told(), heard);
    }
}

/// Hands `actor` the prompt `command`, which waits for the end of `behind`.
fn prompt(actor: &LineActor<FakeHost>, seq: i64, command: &str, behind: Option<&str>) {
    let envelope = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq,
        msg_id: command.to_owned(),
        expect: Expectations::default(),
        body: crate::hosted::cloud::line::tests::root_effect(command, "hello", behind),
    };
    actor.receive(&envelope, 0).unwrap();
}

/// What `actor` sent of `kind`.
fn kinds(actor: &LineActor<FakeHost>, kind: &str) -> Vec<serde_json::Value> {
    let bodies = actor.host().bodies.borrow();
    let of = bodies.iter().filter(|body| body["kind"] == kind);
    of.cloned().collect()
}

/// A prompt is tried and answered for at once, whatever failed before it: the
/// line that opened early, a prompt that was withdrawn since, or one that it
/// was queued behind.
#[tokio::test(flavor = "current_thread")]
async fn a_prompt_does_not_wait_out_the_backoff_of_an_earlier_failure() {
    let (open, gate) = oneshot::channel();
    drop(open);
    let actor = actor(gate);
    actor.host().signed_out.set(true);
    // A long outage before anybody sends something.
    delays(&actor, 10).await;
    actor.flush().await;
    assert!(kinds(&actor, "line_deferred").is_empty(), "nobody waits");

    prompt(&actor, 2, "cmd-1", None);
    let tried = async |command: &str, configures: u32| {
        // Another wake waits for the retry.
        for _ in 0..2 {
            actor.drive().await;
            actor.flush().await;
        }
        assert_eq!(actor.host().configures.get(), configures, "{command}");
        let told = kinds(&actor, "line_deferred").pop().unwrap();
        assert_eq!(told["command"], command);
        assert_eq!(told["reason"], "openrouter needs a sign-in");
        assert_eq!(told["login"], "open_router");
        let withdraw = &super::super::QueueEdit::Withdraw;
        assert!(actor.edit_queue(withdraw).unwrap());
    };
    tried("cmd-1", 11).await;
    actor.drive().await;
    prompt(&actor, 3, "cmd-2", None);
    prompt(&actor, 4, "cmd-3", Some("cmd-2"));
    tried("cmd-2", 12).await;
    tried("cmd-3", 13).await;
}

/// What the line told Home its turn does: each send's agent and progress.
fn activity(actor: &LineActor<FakeHost>) -> Vec<(String, serde_json::Value)> {
    let live = actor.host().live.borrow();
    let sent = live.iter().filter(|delta| delta["kind"] == "activity");
    sent.map(|delta| {
        let agent = delta["agent"].as_str().unwrap().to_owned();
        (agent, delta["progress"].clone())
    })
    .collect()
}

/// The transcript the tree projects from every facts frame the line
/// delivered so far, in delivery order.
fn projected(
    actor: &LineActor<FakeHost>,
) -> std::collections::BTreeMap<
    plakd_wire_types::views::transcript::RowKey,
    plakd_wire_types::views::transcript::TranscriptRow,
> {
    views(actor).rows
}

fn views(actor: &LineActor<FakeHost>) -> crate::hosted::sessions::projector::SessionViews {
    use crate::hosted::cloud::tree::TreeRequest;
    use crate::hosted::sessions::projector::{self, ProductIntents, SessionViews};
    let mut views = SessionViews::empty();
    for body in actor.host().bodies.borrow().iter() {
        let Ok(TreeRequest::Facts(facts)) = serde_json::from_value(body.clone()) else {
            continue;
        };
        views = projector::project(views, &ProductIntents::default(), &facts.records, &facts)
            .unwrap()
            .views;
    }
    views
}

/// A two-round turn reaches the tree while it runs: round one's tool call
/// and result are delivered while round two is held, before the turn ends.
/// Each response's live text is its own segment, settled before it commits,
/// so round two never extends round one's text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_turn_publishes_each_round_before_it_ends() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use plakd_wire_types::views::transcript::TranscriptRow;
    use plakous_offline_crash_harness::gate::GateHandle;
    use plakous_offline_crash_harness::protocol::CrashBoundary;
    use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
    use plakous_offline_crash_harness::{BoundaryController, scripted_agent_builder};

    use crate::hosted::cloud::line::tests::{expect, submit};

    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().to_path_buf();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("evidence.jsonl"),
    )
    .unwrap();
    let gate = GateHandle::new();
    let plan: Arc<ScriptPlan> = Arc::new(
        serde_json::from_value(serde_json::json!({
            "version": SCRIPT_VERSION,
            "steps": [
                {"prefix": "Checking first.",
                 "output": {"tool": {"name": "loopback_effect", "arguments": {}}},
                 "finish": "tool_calls"},
                {"gate": gate.script(), "prefix": "All done.", "output": {"text": "All done."}}
            ]
        }))
        .unwrap(),
    );
    let cursor = Arc::new(AtomicU64::new(1));
    let build = move || {
        scripted_agent_builder(
            &workspace,
            controller.clone(),
            Arc::clone(&plan),
            Arc::clone(&cursor),
        )
        .unwrap()
    };
    let (open, delivery_gate) = oneshot::channel();
    drop(open);
    let sessions = SessionBackend::sqlite(directory.path().join("runtime.sqlite"))
        .and_then(AgentSessions::new)
        .unwrap();
    let actor = actor_with(delivery_gate, sessions, Some(Box::new(build)));
    let start = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq: 2,
        msg_id: "s1".to_owned(),
        expect: expect("c1-a1", None),
        body: submit("cmd-1", "look twice"),
    };
    actor.receive(&start, 0).unwrap();

    let tool_settled = |rows: &[TranscriptRow]| {
        rows.iter().any(|row| {
            row.as_tool()
                .is_some_and(|tool| tool.name == "loopback_effect" && tool.state == "succeeded")
        })
    };
    let answer = TranscriptRow::assistant("All done.");
    let mid_turn = async {
        tokio::time::timeout(std::time::Duration::from_secs(20), gate.entered())
            .await
            .unwrap_or_else(|_| panic!("round two never dispatched: {:?}", actor.state()));
        // Nothing but the line's own publication delivers these: the test
        // only flushes what the line already queued.
        let mut rows = Vec::new();
        for _ in 0..500 {
            actor.flush().await;
            rows = projected(&actor).into_values().collect();
            if tool_settled(&rows) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            tool_settled(&rows),
            "round one reached the tree mid-turn: {rows:?}"
        );
        assert!(!rows.contains(&answer), "{rows:?}");
        let turn = actor.state().unwrap().unwrap().turn.unwrap();
        assert!(turn.fact.is_none(), "the turn is still running");
        // After the tool call, the model holds the turn.
        for _ in 0..500 {
            let now = activity(&actor).pop();
            if now.is_some_and(|(_, now)| now["tool_calls"] == 1 && now["activity"] == "Thinking") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (agent, now) = activity(&actor).pop().unwrap();
        assert_eq!(
            (agent.as_str(), &now["activity"]),
            ("c1", &json!("Thinking"))
        );
        assert_eq!(now["tool_calls"], 1);
        assert_eq!(now["turn_id"], turn.turn.unwrap());
        gate.release();
    };
    futures_util::future::join(actor.drive(), mid_turn).await;

    let saved = projected(&actor);
    let rows: Vec<_> = saved.values().cloned().collect();
    let tool = rows.iter().position(|row| row.as_tool().is_some()).unwrap();
    let answers: Vec<_> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| **row == answer)
        .collect();
    assert_eq!(answers.len(), 1, "{rows:?}");
    assert!(tool < answers[0].0, "{rows:?}");
    assert!(
        actor.state().unwrap().unwrap().turn.is_none(),
        "the turn settled"
    );

    // The turn's end clears what it did.
    let (agent, now) = activity(&actor).pop().unwrap();
    assert_eq!((agent.as_str(), now), ("c1", serde_json::Value::Null));

    // Live text, by segment: each round's text once, each settled.
    let mut live = actor.host().live.borrow().clone();
    live.retain(|delta| delta["kind"] == "text");
    let mut segments: Vec<(u64, String, bool)> = Vec::new();
    for delta in &live {
        let segment = delta["segment"].as_u64().unwrap();
        let text = delta["text"].as_str().unwrap();
        let settled = delta["settled"] == serde_json::json!(true);
        let first = segments.last().is_none_or(|last| last.0 != segment);
        assert_eq!(delta["first"], first, "a segment names its start: {live:?}");
        match segments.last_mut() {
            Some(last) if last.0 == segment => {
                assert!(!last.2, "no text follows a settled segment: {live:?}");
                last.1.push_str(text);
                last.2 = settled;
            }
            _ => segments.push((segment, text.to_owned(), settled)),
        }
    }
    assert_eq!(
        segments,
        [
            (0, "Checking first.".to_owned(), true),
            (1, "All done.".to_owned(), true)
        ],
        "{live:?}"
    );
    // Each response names itself as the rows it was saved as do.
    let origins = views(&actor).origins;
    let origin = |wanted: &dyn Fn(&TranscriptRow) -> bool| {
        let (key, _) = saved.iter().find(|(_, row)| wanted(row)).unwrap();
        serde_json::to_value(origins.get(key)).unwrap()
    };
    let named = [
        origin(&|row| row.as_tool().is_some()),
        origin(&|row| *row == answer),
    ];
    assert_ne!(named[0], named[1]);
    for delta in &live {
        let segment = usize::try_from(delta["segment"].as_u64().unwrap()).unwrap();
        assert_eq!(named[segment], json!({"reply": delta["reply"]}), "{delta}");
    }
    // The feed position each response names divides the rows saved before it
    // started from its own.
    let anchor = |wanted: &dyn Fn(&TranscriptRow) -> bool| {
        let (key, _) = saved.iter().find(|(_, row)| wanted(row)).unwrap();
        key.anchor
    };
    let (tool, answer) = (
        anchor(&|row| row.as_tool().is_some()),
        anchor(&|row| *row == answer),
    );
    for delta in &live {
        let after = delta["after"].as_u64().unwrap();
        if delta["segment"] == 0 {
            assert!(after < tool, "{delta} {saved:?}");
        } else {
            assert!((tool..answer).contains(&after), "{delta} {saved:?}");
        }
    }
}

/// A tool whose outcome is unknown.
struct Unknown;

impl plakous::tools::ToolExecutor for Unknown {
    fn execute(
        self: std::sync::Arc<Self>,
        _: plakous::tools::ToolInvocation,
        _: plakous::tools::ToolContext,
    ) -> plakous::tools::ToolFuture {
        Box::pin(async {
            plakous::tools::ToolOutcome::outcome_unknown_text("the runner cannot tell")
        })
    }
}

/// A line whose first turn runs a tool with an unknown outcome and whose
/// second one answers.
fn unknown_then_answer(directory: &std::path::Path) -> LineActor<FakeHost> {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use plakous_offline_crash_harness::protocol::CrashBoundary;
    use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
    use plakous_offline_crash_harness::{
        BoundaryController, scripted_agent_builder_with_extensions,
    };

    let workspace = directory.to_path_buf();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("evidence.jsonl"),
    )
    .unwrap();
    let plan: Arc<ScriptPlan> = Arc::new(
        serde_json::from_value(json!({
            "version": SCRIPT_VERSION,
            "steps": [
                {"output": {"tool": {"name": "unknown", "arguments": {}}}, "finish": "tool_calls"},
                {"output": {"text": "Going on."}}
            ]
        }))
        .unwrap(),
    );
    let cursor = Arc::new(AtomicU64::new(1));
    let build = move || {
        let unknown = super::super::construct::actor_registration(
            "test",
            "unknown",
            "Ends without a known outcome.".to_owned(),
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
            plakous::model::ToolEffect::Mutating,
            Arc::new(Unknown),
        );
        scripted_agent_builder_with_extensions(
            &workspace,
            controller.clone(),
            Arc::clone(&plan),
            Arc::clone(&cursor),
            vec![unknown.unwrap()],
        )
        .unwrap()
    };
    let (open, gate) = oneshot::channel();
    drop(open);
    let sessions = SessionBackend::sqlite(directory.join("runtime.sqlite"))
        .and_then(AgentSessions::new)
        .unwrap();
    actor_with(gate, sessions, Some(Box::new(build)))
}

/// Runs `command` as the line's frame `seq` until no turn is left.
async fn run(actor: &LineActor<FakeHost>, seq: i64, command: &str) {
    use crate::hosted::cloud::line::tests::{expect, submit};

    let start = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq,
        msg_id: command.to_owned(),
        expect: expect("c1-a1", None),
        body: submit(command, "go"),
    };
    actor.receive(&start, 0).unwrap();
    // The driver of a turn that needs recovery refuses the next start, so
    // its session is reopened.
    for _ in 0..3 {
        actor.drive().await;
        actor.host.now.set(actor.host.now.get() + 60_000);
    }
    assert!(actor.state().unwrap().unwrap().turn.is_none(), "{command}");
}

/// How many notices of the projected transcript offer a recovery, and how
/// many say that a turn was recovered.
fn recovery_notices(actor: &LineActor<FakeHost>) -> [usize; 2] {
    use plakd_wire_types::notice_remedy::NoticeRemedy;
    use plakd_wire_types::views::transcript::TranscriptRow;

    let rows = projected(actor);
    let count = |wanted: &dyn Fn(&plakd_wire_types::views::transcript::NoticeRow) -> bool| {
        let notices = rows.values().filter_map(|row| match row {
            TranscriptRow::Notice(notice) => Some(notice),
            _ => None,
        });
        notices.filter(|notice| wanted(notice)).count()
    };
    [
        count(&|notice| notice.remedy == Some(NoticeRemedy::RecoverSession {})),
        count(&|notice| {
            notice
                .text
                .starts_with("plakd: recovered an interrupted turn")
        }),
    ]
}

/// The tree gets every read it needs for a turn that ends
/// `recovery_required` and for the commit that closes it when the next
/// prompt reopens the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_needs_recovery_and_its_closure_reach_the_tree() {
    use plakd_wire_types::views::transcript::TranscriptRow;

    let directory = tempfile::tempdir().unwrap();
    let actor = unknown_then_answer(directory.path());
    run(&actor, 2, "cmd-1").await;
    assert_eq!(recovery_notices(&actor), [1, 0]);
    run(&actor, 3, "cmd-2").await;
    assert_eq!(recovery_notices(&actor), [1, 1]);
    assert_eq!(
        projected(&actor).into_values().next_back(),
        Some(TranscriptRow::assistant("Going on."))
    );
}

/// A recovery reopens an idle line's session, which closes the turn that
/// needed it, and tells the tree that the node can run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_closes_the_turn_that_needed_it() {
    let directory = tempfile::tempdir().unwrap();
    let actor = unknown_then_answer(directory.path());
    run(&actor, 2, "cmd-1").await;
    assert!(actor.edit_queue(&super::super::QueueEdit::Recover).unwrap());
    let work = actor.take_alarm().unwrap();
    super::super::ops::run_alarm_work(&actor, work).await;
    assert_eq!(recovery_notices(&actor), [1, 1]);
    assert_eq!(told(&actor), 1);
}

/// A recovery outlives the activation that took it and a gateway that does not
/// answer: the line closes the turn once it can, and only then tells the tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovery_is_done_after_a_restart_or_a_failed_start() {
    for restarted in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let mut actor = unknown_then_answer(directory.path());
        run(&actor, 2, "cmd-1").await;
        let mut builder = (!restarted).then(|| actor.host.builder.take()).flatten();
        assert!(actor.edit_queue(&super::super::QueueEdit::Recover).unwrap());
        // A build from before the recovery was stored can still read the line.
        let phase = "SELECT phase FROM line_state";
        let phase = actor.transaction(|protocol| {
            let read = |row: &crate::hosted::cloud::sql::Row| Ok(row.text(0)?.to_owned());
            Ok(protocol.sql().optional(phase, &[], read)?)
        });
        assert_eq!(phase.unwrap().as_deref(), Some("open"));
        if restarted {
            actor.drop_session().await;
            let sessions = Rc::try_unwrap(actor.sessions.into_inner()).ok().unwrap();
            actor = LineActor::new(actor.host, actor.object, sessions);
        } else {
            let work = actor.take_alarm().unwrap();
            super::super::ops::run_alarm_work(&actor, work).await;
            assert_eq!(told(&actor), 0, "nothing was recovered yet");
            actor.host.builder = builder.take();
            actor.host.now.set(actor.host.now.get() + 60_000);
        }
        let work = actor.take_alarm().unwrap();
        super::super::ops::run_alarm_work(&actor, work).await;
        assert_eq!(recovery_notices(&actor), [1, 1], "restarted: {restarted}");
        assert_eq!(told(&actor), 1);
        assert!(!actor.state().unwrap().unwrap().unsettled());
    }
}

/// A recovery that failed until the line gave up can be asked for again, and
/// then closes the turn before the tree hears of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_that_gave_up_on_a_recovery_takes_the_next_one() {
    let directory = tempfile::tempdir().unwrap();
    let actor = unknown_then_answer(directory.path());
    run(&actor, 2, "cmd-1").await;
    assert!(actor.edit_queue(&super::super::QueueEdit::Recover).unwrap());
    for _ in 0..super::super::MAX_LINE_FAILURES {
        actor.back_off("the session did not open").unwrap();
    }
    assert_eq!(actor.state().unwrap().unwrap().phase, Phase::Refused);

    assert!(actor.edit_queue(&super::super::QueueEdit::Recover).unwrap());
    let work = actor.take_alarm().unwrap();
    super::super::ops::run_alarm_work(&actor, work).await;
    assert_eq!(recovery_notices(&actor), [1, 1]);
    assert_eq!(told(&actor), 1);
}

/// How often the line told the tree that it recovered.
fn told(actor: &LineActor<FakeHost>) -> usize {
    let bodies = actor.host.bodies.borrow();
    let recovered = |body: &&serde_json::Value| body["kind"] == "line_recovered";
    bodies.iter().filter(recovered).count()
}

/// The tree's recovery of a line sends every record the tree lacks before it
/// says that the line recovered, and names the attempt the line serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovering_line_sends_what_is_missing_before_it_says_so() {
    let directory = tempfile::tempdir().unwrap();
    let actor = unknown_then_answer(directory.path());
    run(&actor, 2, "cmd-1").await;
    let before = actor.host.bodies.borrow().len();
    let recover = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq: 3,
        msg_id: "recover".to_owned(),
        expect: Expectations::default(),
        body: json!({"op": "recover", "after": 1}),
    };
    actor.receive(&recover, 0).unwrap();
    actor.drive().await;
    let bodies = actor.host.bodies.borrow();
    let (last, pages) = bodies[before..].split_last().unwrap();
    assert_eq!(last["kind"], "line_recovered");
    assert_eq!(last["attempt"], "c1-a1");
    let records = pages
        .iter()
        .flat_map(|body| body["records"].as_array().unwrap());
    let sent: Vec<_> = records
        .map(|record| record["header"]["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(sent, (2..2 + sent.len() as u64).collect::<Vec<_>>());
    drop(bodies);
    assert_eq!(recovery_notices(&actor), [1, 1]);
}

/// Records the tree says it does not have are sent again, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_sends_again_what_the_tree_does_not_have() {
    let directory = tempfile::tempdir().unwrap();
    let actor = unknown_then_answer(directory.path());
    run(&actor, 2, "cmd-1").await;
    let sent = || -> Vec<u64> {
        let bodies = actor.host.bodies.borrow();
        let facts = bodies.iter().filter(|body| body["kind"] == "facts");
        let records = facts.flat_map(|body| body["records"].as_array().unwrap().clone());
        records
            .map(|record| record["header"]["seq"].as_u64().unwrap())
            .collect()
    };
    let tail = *sent().last().unwrap();
    let missing = tail - 2;
    actor.host.bodies.borrow_mut().clear();
    *actor.host.answer.borrow_mut() = Some(json!({"resend_after": missing}));
    run(&actor, 3, "cmd-2").await;
    let sent = sent();
    let again = sent.iter().rposition(|seq| *seq == missing + 1).unwrap();
    assert!(sent[..again].iter().all(|seq| *seq > tail), "{sent:?}");
    let last = *sent.last().unwrap();
    assert_eq!(sent[again..], (missing + 1..=last).collect::<Vec<_>>());
}

/// A line asked for records its feed trimmed sends the rest once and does not
/// offer to send them again, so the tree refuses them and stops the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_offers_no_resend_of_records_its_feed_trimmed() {
    let directory = tempfile::tempdir().unwrap();
    let actor = unknown_then_answer(directory.path());
    run(&actor, 2, "cmd-1").await;
    let runtime = rusqlite::Connection::open(directory.path().join("runtime.sqlite")).unwrap();
    runtime
        .execute_batch("DELETE FROM feed WHERE seq < 3; UPDATE sessions SET feed_floor = 3;")
        .unwrap();
    actor.host.bodies.borrow_mut().clear();
    *actor.host.answer.borrow_mut() = Some(json!({"resend_after": 0}));
    run(&actor, 3, "cmd-2").await;
    let bodies = actor.host.bodies.borrow();
    let pages: Vec<_> = bodies
        .iter()
        .filter(|body| body["kind"] == "facts" && body["records"][0]["header"]["seq"] == 3)
        .collect();
    assert_eq!(pages.len(), 1);
    assert!(pages[0].get("resends").is_none(), "{}", pages[0]);
}

/// The `configured` mark says how the turn got its session: the first turn
/// names the spans it waited on to create it, and a turn on the session the
/// activation still holds says `warm`.
#[tokio::test(flavor = "current_thread")]
async fn configured_names_cold_setup_spans_and_warm_reuse() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use plakous_offline_crash_harness::protocol::CrashBoundary;
    use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
    use plakous_offline_crash_harness::{BoundaryController, scripted_agent_builder};

    use crate::hosted::cloud::line::tests::{expect, submit};

    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().to_path_buf();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("evidence.jsonl"),
    )
    .unwrap();
    let plan: Arc<ScriptPlan> = Arc::new(
        serde_json::from_value(serde_json::json!({
            "version": SCRIPT_VERSION,
            "steps": [{"output": {"text": "one"}}, {"output": {"text": "two"}}]
        }))
        .unwrap(),
    );
    let cursor = Arc::new(AtomicU64::new(1));
    let build = move || {
        scripted_agent_builder(
            &workspace,
            controller.clone(),
            Arc::clone(&plan),
            Arc::clone(&cursor),
        )
        .unwrap()
    };
    let (open, gate) = oneshot::channel();
    drop(open);
    let sessions = SessionBackend::sqlite(directory.path().join("runtime.sqlite"))
        .and_then(AgentSessions::new)
        .unwrap();
    let actor = actor_with(gate, sessions, Some(Box::new(build)));
    let mut configured = Vec::new();
    for (seq, command) in [(2, "cmd-1"), (3, "cmd-2")] {
        let start = Envelope {
            proto: LINE_REVISION,
            stream: Stream {
                src: TREE.to_owned(),
                dst: line_object(&line_id()),
            },
            seq,
            msg_id: command.to_owned(),
            expect: expect("c1-a1", None),
            body: submit(command, "hello"),
        };
        actor.receive(&start, 0).unwrap();
        actor.drive().await;
        assert!(actor.state().unwrap().unwrap().turn.is_none(), "{command}");
        let timing = actor.timing.borrow();
        assert_eq!(timing.0, command);
        configured.extend(
            timing
                .1
                .marks
                .iter()
                .filter(|mark| mark.phase == TimingPhase::Configured)
                .map(|mark| mark.detail.clone()),
        );
    }
    // The fake host's clock stands still, and its configure waits on nothing.
    assert_eq!(
        configured,
        [
            Some("tools=0ms create=0ms".to_owned()),
            Some("warm".to_owned())
        ]
    );
}

/// A turn whose model request waits for a slot in a shared request budget
/// is sent to Home as waiting, with the budget's label, and as going on
/// once the slot frees, before any of its text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_waiting_for_a_slot_is_sent_as_queued_until_it_goes_on() {
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use plakous::agent::RequestSlots;
    use plakous_offline_crash_harness::gate::GateHandle;
    use plakous_offline_crash_harness::protocol::CrashBoundary;
    use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
    use plakous_offline_crash_harness::{BoundaryController, scripted_agent_builder};

    use crate::hosted::cloud::line::tests::{expect, submit};

    let slots = RequestSlots::new("fixture", NonZeroUsize::MIN);
    let line = |directory: &std::path::Path, step: serde_json::Value| {
        let workspace = directory.to_path_buf();
        let controller = BoundaryController::quiet_from_evidence_path(
            CrashBoundary::None,
            workspace.join("evidence.jsonl"),
        )
        .unwrap();
        let plan: Arc<ScriptPlan> = Arc::new(
            serde_json::from_value(serde_json::json!({
                "version": SCRIPT_VERSION, "steps": [step],
            }))
            .unwrap(),
        );
        let cursor = Arc::new(AtomicU64::new(1));
        let slots = slots.clone();
        let build = move || {
            scripted_agent_builder(
                &workspace,
                controller.clone(),
                Arc::clone(&plan),
                Arc::clone(&cursor),
            )
            .unwrap()
            .request_slots(slots.clone())
        };
        let (open, delivery_gate) = oneshot::channel();
        drop(open);
        let sessions = SessionBackend::sqlite(directory.join("runtime.sqlite"))
            .and_then(AgentSessions::new)
            .unwrap();
        let actor = actor_with(delivery_gate, sessions, Some(Box::new(build)));
        let start = Envelope {
            proto: LINE_REVISION,
            stream: Stream {
                src: TREE.to_owned(),
                dst: line_object(&line_id()),
            },
            seq: 2,
            msg_id: "s1".to_owned(),
            expect: expect("c1-a1", None),
            body: submit("cmd-1", "go"),
        };
        actor.receive(&start, 0).unwrap();
        actor
    };
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let gate = GateHandle::new();
    let holder = line(
        first.path(),
        serde_json::json!({"gate": gate.script(), "output": {"text": "First."}}),
    );
    let waiter = line(
        second.path(),
        serde_json::json!({"output": {"text": "Second."}}),
    );
    let kinds = |actor: &LineActor<FakeHost>| -> Vec<String> {
        actor
            .host()
            .live
            .borrow()
            .iter()
            .map(|delta| delta["kind"].as_str().unwrap().to_owned())
            .filter(|kind| kind != "activity")
            .collect()
    };
    let waiting = async {
        tokio::time::timeout(std::time::Duration::from_secs(20), gate.entered())
            .await
            .expect("the first line holds the only slot");
        let watch = async {
            for _ in 0..500 {
                if kinds(&waiter).iter().any(|kind| kind == "queued") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(kinds(&waiter), ["queued"]);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let (_, now) = activity(&waiter).pop().unwrap();
            assert_eq!(now["activity"], "Waiting for a model slot");
            gate.release();
        };
        futures_util::future::join(waiter.drive(), watch).await;
    };
    futures_util::future::join(holder.drive(), waiting).await;

    let mut sent = waiter.host().live.borrow().clone();
    sent.retain(|delta| delta["kind"] != "activity");
    assert_eq!(sent[0]["slots"], "fixture", "{sent:?}");
    let kinds = kinds(&waiter);
    assert_eq!(kinds[..2], ["queued", "started"], "{sent:?}");
    assert!(kinds[2..].iter().all(|kind| kind == "text"), "{sent:?}");
    assert_eq!(sent[0]["turn"], sent[1]["turn"]);
}
