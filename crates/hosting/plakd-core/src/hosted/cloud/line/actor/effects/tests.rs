//! The line's runner calls against the real runner service: every cut
//! around a call, a successor's newer-owner adoption, a restarted runner,
//! a lost acknowledgement and per-connection request IDs.

#![expect(
    clippy::redundant_closure,
    reason = "a function path cannot name the transaction's higher-ranked lifetime"
)]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr as _;
use std::task::Poll;

use futures_channel::{mpsc, oneshot};
use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use plakous::agent::AgentBuilder;
use plakous::model::RunId;
use plakous::runner::protocol::{LineOwner, VersionTriple};
use plakous::runner::{RunnerIdentity, RunnerOptions, RunnerService};
use plakous::sessions::{AgentSessions, OpenedSession, SessionBackend};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
    ToolOutcome, ToolRuntimeError,
};
use rusqlite::Connection;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::super::{
    ConfigureFailure, HostError, LineActor, LineCut, LineHost, LocalFuture, SeedFailure,
};
use crate::hosted::cloud::line::shell::{RunnerTools, ToolJob, operation};
use crate::hosted::cloud::line::{self, LineBinding, runner as journal};
use crate::hosted::cloud::runner::{RunnerChannel, RunnerHost, RunnerPin, RunnerRoute, hex};
use crate::hosted::cloud::sql::{Database as _, NativeDatabase, Sql as _};
use crate::hosted::cloud::tree::{HistorySeed, LineDeltas};
use crate::hosted::cloud::{Delivery, Envelope};

const MACHINE: &str = "fixture-machine";

fn version() -> VersionTriple {
    VersionTriple::current("w18-test", "debug")
}

fn service(root: &Path) -> RunnerService {
    let scope = ExecutionEnvironmentScope::Run(
        RunId::from_str("00000000-0000-0000-0000-000000000018").unwrap(),
    );
    let environment =
        ExecutionEnvironment::host(scope, root, ".", ExecutionEnvironmentConfig::default())
            .unwrap();
    RunnerService::with_options(
        environment,
        RunnerIdentity {
            runner_id: RunnerId::new("fake").unwrap(),
            version: version(),
            boot_id: "boot-1".into(),
            binary_id: None,
        },
        RunnerOptions {
            machine_id: Some(MACHINE.into()),
            ..RunnerOptions::default()
        },
    )
    .unwrap()
}

/// The runner end the tests reach: the real service, replaceable to model a
/// runner restart, with a switch that loses frames before the runner.
struct Runner {
    service: RefCell<RunnerService>,
    blackhole: Cell<bool>,
    sever: Cell<bool>,
    nonce: Cell<u64>,
    channels: RefCell<Vec<Rc<Channel>>>,
}

struct Channel {
    writes: mpsc::UnboundedSender<Vec<u8>>,
    reads: RefCell<mpsc::UnboundedReceiver<Vec<u8>>>,
    runner: Rc<Runner>,
    intent: Cell<bool>,
    closed: Cell<bool>,
    tasks: RefCell<Vec<tokio::task::JoinHandle<()>>>,
}

impl RunnerChannel for Channel {
    fn send(&self, bytes: Vec<u8>) -> Result<(), HostError> {
        if self.closed.get() {
            return Err("closed".into());
        }
        // A severed relay drops the leg on the next frame, before the runner.
        if self.runner.sever.get() {
            self.close();
            return Err("severed".into());
        }
        // The uplink consumes the bind intent before the daemon, as natively.
        let bytes = if self.intent.replace(false) {
            if bytes.first() != Some(&1) {
                return Err("no bind intent".into());
            }
            bytes[1..].to_vec()
        } else {
            bytes
        };
        if !self.runner.blackhole.get() && !bytes.is_empty() {
            self.writes.unbounded_send(bytes).map_err(|_| "closed")?;
        }
        Ok(())
    }

    fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>> {
        Box::pin(std::future::poll_fn(move |context| {
            if self.closed.get() {
                return Poll::Ready(None);
            }
            self.reads.borrow_mut().poll_next_unpin(context)
        }))
    }

    fn close(&self) {
        self.closed.set(true);
        for task in self.tasks.borrow_mut().drain(..) {
            task.abort();
        }
    }
}

struct Opener(Rc<Runner>);

impl RunnerHost for Opener {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        Box::pin(async move {
            let (host, runner) = tokio::io::duplex(64 * 1024);
            let service = self.0.service.borrow().clone();
            let serving = tokio::task::spawn_local(async move {
                service.serve_connection(runner).await;
            });
            let (mut read, mut write) = tokio::io::split(host);
            let (writes, mut queued) = mpsc::unbounded::<Vec<u8>>();
            let (delivered, reads) = mpsc::unbounded();
            let sending = tokio::task::spawn_local(async move {
                while let Some(bytes) = queued.next().await {
                    if write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let receiving = tokio::task::spawn_local(async move {
                let mut buffer = vec![0; 64 * 1024];
                while let Ok(read) = read.read(&mut buffer).await {
                    if read == 0 || delivered.unbounded_send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            });
            let channel = Rc::new(Channel {
                writes,
                reads: RefCell::new(reads),
                runner: Rc::clone(&self.0),
                intent: Cell::new(true),
                closed: Cell::new(false),
                tasks: RefCell::new(vec![serving, sending, receiving]),
            });
            self.0.channels.borrow_mut().push(Rc::clone(&channel));
            Ok(channel as Rc<dyn RunnerChannel>)
        })
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
    }

    fn nonce(&self) -> String {
        self.0.nonce.set(self.0.nonce.get() + 1);
        format!("n{}", self.0.nonce.get())
    }
}

/// The platform of one line object activation. A cut armed here stalls the
/// activation and signals the test, which then drops it: a reset.
struct Host {
    database: Rc<NativeDatabase>,
    runner: Rc<Runner>,
    armed: RefCell<HashSet<&'static str>>,
    hit: RefCell<Option<oneshot::Sender<()>>>,
    reports: RefCell<Vec<String>>,
}

fn cut_name(cut: LineCut) -> &'static str {
    match cut {
        LineCut::BeforeStart => "before_start",
        LineCut::Streaming => "streaming",
        LineCut::BeforeSettle => "before_settle",
        LineCut::RunnerSent => "runner_sent",
        LineCut::RunnerAnswered => "runner_answered",
    }
}

impl LineHost for Host {
    type Database = NativeDatabase;

    fn database(&self) -> &NativeDatabase {
        &self.database
    }

    fn now_ms(&self) -> i64 {
        1_000
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
        _: RunnerTools,
    ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
        Box::pin(async { Err(ConfigureFailure::Refused("no model in runner tests".into())) })
    }

    fn runner(&self, runner: &str) -> Option<RunnerRoute> {
        (runner == "fake").then(|| RunnerRoute {
            host: Rc::new(Opener(Rc::clone(&self.runner))),
            home: "home-1".into(),
            version: version(),
            machine: hex(&Sha256::digest(MACHINE.as_bytes())),
            pin: Some(RunnerPin {
                runner_id: "fake".into(),
                machine_id: MACHINE.into(),
            }),
        })
    }

    fn seed<'a>(
        &'a self,
        _: &'a HistorySeed,
        _: &'a str,
        _: AgentBuilder,
    ) -> LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>> {
        Box::pin(async { Err(SeedFailure::Transient("no seeding in runner tests".into())) })
    }

    fn deliver<'a>(
        &'a self,
        _: &'a str,
        _: &'a [Envelope],
        _: i64,
    ) -> LocalFuture<'a, Result<Vec<Delivery>, HostError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn live(&self, _: &LineDeltas) {}

    fn alarm(&self, _: Option<i64>) {}

    fn report(&self, message: &str) {
        self.reports.borrow_mut().push(message.to_owned());
    }

    fn cut(&self, cut: LineCut) -> LocalFuture<'_, ()> {
        let armed = self.armed.borrow_mut().remove(cut_name(cut));
        if armed && let Some(hit) = self.hit.borrow_mut().take() {
            let _ = hit.send(());
        }
        Box::pin(async move {
            if armed {
                std::future::pending::<()>().await;
            }
        })
    }

    fn wake_flush(&self) {}

    fn delivery_failed(&self) -> u32 {
        1
    }

    fn delivery_settled(&self) {}
}

struct Fixture {
    _root: tempfile::TempDir,
    root: PathBuf,
    database: Rc<NativeDatabase>,
    runner: Rc<Runner>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let database = Rc::new(NativeDatabase::new(Connection::open_in_memory().unwrap()));
        database
            .transaction(|tx| {
                let object = line::admit(tx, "line:test".into(), 0)?;
                let protocol = object.bind(tx)?;
                protocol.sql().run(
                    "INSERT INTO line_runner VALUES(1,'fake',?1,?1)",
                    &[crate::hosted::cloud::sql::Bind::Text(
                        path.to_str().unwrap(),
                    )],
                )?;
                Ok::<_, crate::hosted::cloud::Error>(())
            })
            .unwrap();
        Self {
            runner: Rc::new(Runner {
                service: RefCell::new(service(&path)),
                blackhole: Cell::new(false),
                sever: Cell::new(false),
                nonce: Cell::new(0),
                channels: RefCell::new(Vec::new()),
            }),
            root: path,
            _root: root,
            database,
        }
    }

    /// A fresh activation: a new generation, so a new host instance.
    fn activate(&self) -> (LineActor<Host>, oneshot::Receiver<()>) {
        let object = self
            .database
            .transaction(|tx| line::admit(tx, "line:test".into(), 0))
            .unwrap();
        let (hit, signal) = oneshot::channel();
        let host = Host {
            database: Rc::clone(&self.database),
            runner: Rc::clone(&self.runner),
            armed: RefCell::new(HashSet::new()),
            hit: RefCell::new(Some(hit)),
            reports: RefCell::new(Vec::new()),
        };
        let sessions = AgentSessions::new(SessionBackend::memory().unwrap()).unwrap();
        (LineActor::new(host, object, sessions), signal)
    }

    fn job(
        &self,
        fence: u64,
        call: &str,
    ) -> (
        ToolJob,
        oneshot::Receiver<Result<ToolOutcome, ToolRuntimeError>>,
    ) {
        let (reply, answer) = oneshot::channel();
        let placement = journal::Placement {
            runner: "fake".into(),
            root: self.root.to_string_lossy().into_owned(),
            cwd: self.root.to_string_lossy().into_owned(),
        };
        let job = ToolJob {
            owner: owner(fence),
            call: call_id(call),
            attempt: "00000000-0000-7000-8000-0000000000a1".into(),
            operation: operation(&placement, "echo ran >> count; wc -l < count"),
            claim: None,
            reply,
        };
        (job, answer)
    }

    fn runs(&self) -> usize {
        std::fs::read_to_string(self.root.join("count")).map_or(0, |text| text.lines().count())
    }
}

/// Call IDs are UUIDs on the wire; tests name them `call-N`.
fn call_id(name: &str) -> String {
    let number: u64 = name.trim_start_matches("call-").parse().unwrap_or(0);
    format!("00000000-0000-7000-8000-{number:012}")
}

fn journal_calls(actor: &LineActor<Host>) -> Vec<journal::CallRecord> {
    actor
        .transaction(|protocol| journal::calls(protocol))
        .unwrap()
}

fn owner(fence: u64) -> LineOwner {
    LineOwner {
        line: "00000000-0000-4000-8000-000000000001".into(),
        generation: 1,
        branch: "00000000-0000-4000-8000-000000000002".into(),
        fence,
    }
}

fn text(outcome: &Result<ToolOutcome, ToolRuntimeError>) -> String {
    match outcome {
        Ok(outcome) => format!("{:?}", outcome.parts()),
        Err(error) => format!("error: {error} no_effect={}", error.proven_no_effect()),
    }
}

/// Runs `job` until it finishes or the armed cut resets the activation.
async fn run_until_cut(
    actor: &LineActor<Host>,
    cut: &'static str,
    signal: oneshot::Receiver<()>,
    job: &ToolJob,
) {
    actor.host().armed.borrow_mut().insert(cut);
    let effect = Box::pin(actor.effect(job));
    match select(effect, signal).await {
        Either::Left((outcome, _)) => panic!("cut {cut} never reached: {}", text(&outcome)),
        Either::Right(_) => {}
    }
}

/// Lets the runner finish a sent call: until `runs` reaches `expected`,
/// for at most ten seconds.
async fn settle(fixture: &Fixture, expected: usize) {
    for _ in 0..1_000 {
        if fixture.runs() >= expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // A late run would surface as a count above the expectation.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
}

fn local<F: Future<Output = ()>>(test: F) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test);
}

#[test]
fn a_call_runs_once_and_a_retry_returns_the_recorded_answer() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let (job, _) = fixture.job(1, "call-1");
        let first = actor.effect(&job).await;
        assert!(text(&first).contains('1'), "{}", text(&first));
        let again = actor.effect(&job).await;
        assert_eq!(text(&again), text(&first));
        assert_eq!(fixture.runs(), 1);
        let calls = journal_calls(&actor);
        assert!(calls.iter().all(|call| call.acked && call.consumed));
    });
}

#[test]
fn a_reset_after_send_replays_under_the_successors_newer_owner() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let (job, _) = fixture.job(1, "call-1");
        run_until_cut(&actor, "runner_sent", signal, &job).await;
        drop(actor);
        settle(&fixture, 1).await;
        assert_eq!(fixture.runs(), 1, "the runner ran the sent call");

        // The predecessor's owner cannot re-adopt from another instance.
        let (successor, _) = fixture.activate();
        successor.reconcile_runner(&owner(1)).await;
        assert!(journal_calls(&successor)[0].answer.is_none());
        // The reopened session's newer owner transfers, then replays.
        successor.reconcile_runner(&owner(2)).await;
        let calls = journal_calls(&successor);
        assert!(calls[0].answer.is_some() && calls[0].acked, "{calls:?}");
        let (job, _) = fixture.job(2, "call-1");
        let retained = successor.effect(&job).await;
        assert!(text(&retained).contains('1'), "{}", text(&retained));
        assert_eq!(fixture.runs(), 1, "never run again");
    });
}

#[test]
fn a_retried_call_after_reset_replays_rather_than_running() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let (job, _) = fixture.job(1, "call-1");
        run_until_cut(&actor, "runner_sent", signal, &job).await;
        drop(actor);
        settle(&fixture, 1).await;
        let (successor, _) = fixture.activate();
        let (job, _) = fixture.job(2, "call-1");
        let retained = successor.effect(&job).await;
        assert!(text(&retained).contains('1'), "{}", text(&retained));
        assert_eq!(fixture.runs(), 1);
    });
}

#[test]
fn a_call_lost_before_the_runner_is_tombstoned_by_its_replay() {
    local(async {
        let fixture = Fixture::new();
        // Claimed and sent, but the frame never reached the runner.
        let (actor, signal) = fixture.activate();
        let (job, _) = fixture.job(1, "call-2");
        let link = actor.runner_link().await.unwrap();
        actor.adopt(&link, &owner(1)).await.unwrap();
        fixture.runner.blackhole.set(true);
        run_until_cut(&actor, "runner_sent", signal, &job).await;
        drop(actor);
        fixture.runner.blackhole.set(false);
        settle(&fixture, 0).await;
        let (successor, _) = fixture.activate();
        successor.reconcile_runner(&owner(2)).await;
        let calls = journal_calls(&successor);
        let record = calls
            .iter()
            .find(|call| call.call == call_id("call-2"))
            .unwrap();
        assert!(
            matches!(
                record.answer,
                Some(plakous::runner::protocol::RunnerFrame::NotSeen { .. })
            ),
            "{record:?}"
        );
        let (job, _) = fixture.job(2, "call-2");
        let outcome = successor.effect(&job).await;
        assert!(
            text(&outcome).contains("no_effect=true"),
            "{}",
            text(&outcome)
        );
        assert_eq!(fixture.runs(), 0);
    });
}

#[test]
fn a_reset_after_the_answer_acknowledges_from_the_successor() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let (job, _) = fixture.job(1, "call-1");
        run_until_cut(&actor, "runner_answered", signal, &job).await;
        drop(actor);
        let (successor, _) = fixture.activate();
        let calls = journal_calls(&successor);
        assert!(calls[0].answer.is_some() && !calls[0].acked, "lost Ack");
        successor.reconcile_runner(&owner(2)).await;
        assert!(journal_calls(&successor)[0].acked);
        assert_eq!(fixture.runs(), 1);
    });
}

#[test]
fn a_restarted_runner_cannot_prove_a_claim_and_it_stops_being_work() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let (job, _) = fixture.job(1, "call-1");
        run_until_cut(&actor, "runner_sent", signal, &job).await;
        drop(actor);
        settle(&fixture, 1).await;
        *fixture.runner.service.borrow_mut() = service(&fixture.root);
        let (successor, _) = fixture.activate();
        successor.reconcile_runner(&owner(2)).await;
        let unsettled = successor
            .transaction(|protocol| journal::unsettled(protocol))
            .unwrap();
        assert_eq!(unsettled, Vec::new(), "unknown and acknowledged");
        let (job, _) = fixture.job(2, "call-1");
        let outcome = successor.effect(&job).await;
        assert!(
            text(&outcome).contains("no_effect=false"),
            "{}",
            text(&outcome)
        );
        assert_eq!(fixture.runs(), 1);
    });
}

#[test]
fn a_failed_owner_adoption_closes_its_link() {
    local(async {
        let fixture = Fixture::new();
        let (holder, _) = fixture.activate();
        let (first, _) = fixture.job(2, "call-1");
        holder.effect(&first).await.unwrap();
        // Another activation on the older owner cannot adopt the line; its
        // unowned channel must not stay open until the relay times it out.
        let (stale, _) = fixture.activate();
        let (job, _) = fixture.job(1, "call-2");
        let outcome = stale.effect(&job).await;
        assert!(
            text(&outcome).contains("no_effect=true"),
            "{}",
            text(&outcome)
        );
        assert!(stale.link.borrow().is_none());
        stale.reconcile_runner(&owner(1)).await;
        assert!(stale.link.borrow().is_none());
        let channels = fixture.runner.channels.borrow();
        let closed: Vec<bool> = channels
            .iter()
            .map(|channel| channel.closed.get())
            .collect();
        assert_eq!(closed, [false, true], "only the holder's channel is open");
        assert_eq!(fixture.runs(), 1);
    });
}

#[test]
fn connections_never_reuse_request_ids() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let (first, _) = fixture.job(1, "call-1");
        actor.effect(&first).await.unwrap();
        actor.drop_link();
        let (second, _) = fixture.job(1, "call-2");
        actor.effect(&second).await.unwrap();
        let ids: Vec<_> = journal_calls(&actor)
            .into_iter()
            .map(|call| call.request.request_id)
            .collect();
        assert_eq!(ids.len(), 2);
        let prefix = |id: &str| id.rsplit_once('.').map(|(prefix, _)| prefix.to_owned());
        assert_ne!(prefix(&ids[0]), prefix(&ids[1]), "{ids:?}");
        assert_eq!(fixture.runs(), 2);
    });
}

/// A stand-in for the session ledger, covering only the evidence shapes
/// recovery offers: dispatched evidence with a claim, accepted when the
/// claim is this obligation's, and unclaimed undispatched evidence for an
/// unsent effect. The facade cannot build a recovery-only checkpoint.
struct Ledger {
    claim: Option<plakous::model::Digest>,
    offers: RefCell<Vec<(String, plakous::sessions::SessionEffectEvidence)>>,
}

impl Ledger {
    fn offer(
        &self,
        key: String,
        evidence: plakous::sessions::SessionEffectEvidence,
    ) -> Option<plakous::sessions::SessionLocator> {
        self.offers.borrow_mut().push((key, evidence));
        let accepted = match self.claim {
            Some(claim) => evidence.was_dispatched() && evidence.claim_digest() == Some(claim),
            None => !evidence.was_dispatched() && evidence.claim_digest().is_none(),
        };
        accepted.then(target)
    }
}

/// The head a finalized recovery reopens at.
fn target() -> plakous::sessions::SessionLocator {
    "00000000-0000-4000-8000-000000000101/00000000-0000-4000-8000-000000000102/00000000-0000-4000-8000-000000000103"
        .parse()
        .unwrap()
}

fn claim_digest(seed: &[u8]) -> plakous::model::Digest {
    plakous::model::Digest::sha256(plakous::model::DigestDomain::RequestPlan, 1, &[seed]).unwrap()
}

/// Journals a claimed call the way `effect` does.
fn claim(
    fixture: &Fixture,
    actor: &LineActor<Host>,
    call: &str,
    at: i64,
    digest: Option<plakous::model::Digest>,
    answered: bool,
) {
    let (job, _) = fixture.job(1, call);
    let request = plakous::runner::protocol::Request {
        request_id: format!("instance.nonce.{at}"),
        class: plakous::runner::protocol::RequestClass::EffectCall {
            call_id: job.call.clone(),
            attempt_id: job.attempt.clone(),
        },
        owner: Some(job.owner.clone()),
        deadline_ms: Some(1),
        digest: "digest".into(),
        replay: false,
        age_ms: None,
        operation: job.operation.clone(),
    };
    actor
        .transaction(|protocol| {
            journal::claim(protocol, &job.call, &job.attempt, &request, "runner", digest.as_ref(), at)?;
            if answered {
                journal::answer(
                    protocol,
                    &job.call,
                    &job.attempt,
                    &plakous::runner::protocol::RunnerFrame::Result {
                        request_id: request.request_id.clone(),
                        payload: serde_json::json!({"exit_code": 0, "stdout": "6f6b", "stderr": ""}),
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();
}

fn consumed(actor: &LineActor<Host>, call: &str) -> bool {
    journal_calls(actor)
        .into_iter()
        .find(|record| record.call == call_id(call))
        .is_some_and(|record| record.consumed)
}

#[test]
fn recovery_finalizes_only_the_claim_the_obligation_matches() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let real = claim_digest(b"real");
        // An older stale claim first, then the call the reset interrupted.
        claim(
            &fixture,
            &actor,
            "call-1",
            10,
            Some(claim_digest(b"stale")),
            false,
        );
        claim(&fixture, &actor, "call-2", 20, Some(real), true);
        let ledger = Ledger {
            claim: Some(real),
            offers: RefCell::new(Vec::new()),
        };
        let target = actor
            .offer_claims(7, |key, evidence, _| {
                std::future::ready(ledger.offer(key, evidence))
            })
            .await
            .unwrap();
        assert_eq!(target, self::target());
        let offers = ledger.offers.borrow();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].1.claim_digest(), Some(real));
        assert!(consumed(&actor, "call-2"), "the matching claim is consumed");
        assert!(!consumed(&actor, "call-1"), "the stale claim is left");
    });
}

#[test]
fn recovery_skips_a_newer_stale_claim_for_the_matching_one() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let real = claim_digest(b"real");
        claim(&fixture, &actor, "call-1", 10, Some(real), false);
        claim(
            &fixture,
            &actor,
            "call-2",
            20,
            Some(claim_digest(b"stale")),
            true,
        );
        let ledger = Ledger {
            claim: Some(real),
            offers: RefCell::new(Vec::new()),
        };
        actor
            .offer_claims(7, |key, evidence, _| {
                std::future::ready(ledger.offer(key, evidence))
            })
            .await
            .unwrap();
        let offers = ledger.offers.borrow();
        assert_eq!(offers.len(), 2, "the stale claim is refused first");
        assert!(consumed(&actor, "call-1"));
        assert!(!consumed(&actor, "call-2"));
    });
}

#[test]
fn recovery_before_any_claim_finalizes_unsent() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        // A row without a claim is never offered.
        claim(&fixture, &actor, "call-1", 10, None, false);
        let ledger = Ledger {
            claim: None,
            offers: RefCell::new(Vec::new()),
        };
        actor
            .offer_claims(7, |key, evidence, _| {
                std::future::ready(ledger.offer(key, evidence))
            })
            .await
            .unwrap();
        let offers = ledger.offers.borrow();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].0, "unsent:7");
        assert!(!offers[0].1.was_dispatched() && offers[0].1.claim_digest().is_none());
        assert!(!consumed(&actor, "call-1"));
    });
}

#[test]
fn an_unknown_outcome_stays_offerable_until_recovery_finalizes_it() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let (mut job, _) = fixture.job(1, "call-1");
        let claimed = claim_digest(b"interrupted");
        job.claim = Some(claimed);
        let link = actor.runner_link().await.unwrap();
        actor.adopt(&link, &owner(1)).await.unwrap();
        // The relay loses the request and every replay channel.
        fixture.runner.sever.set(true);
        let outcome = actor.effect(&job).await;
        assert!(
            text(&outcome).contains("no_effect=false"),
            "{}",
            text(&outcome)
        );
        let record = journal_calls(&actor).pop().unwrap();
        assert!(record.answer.is_none() && !record.consumed, "{record:?}");
        fixture.runner.sever.set(false);

        let ledger = Ledger {
            claim: Some(claimed),
            offers: RefCell::new(Vec::new()),
        };
        let finalized = actor
            .offer_claims(9, |key, evidence, _| {
                std::future::ready(ledger.offer(key, evidence))
            })
            .await
            .unwrap();
        assert_eq!(finalized, target());
        let offers = ledger.offers.borrow();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].1.claim_digest(), Some(claimed));
        assert!(offers[0].1.was_dispatched());
        assert!(
            consumed(&actor, "call-1"),
            "consumed once recovery finalized it"
        );
    });
}

#[test]
fn a_reset_mid_call_delivers_the_retained_answer_to_the_model() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let (mut job, _) = fixture.job(1, "call-1");
        let claimed = claim_digest(b"interrupted");
        job.claim = Some(claimed);
        // The object resets after the call is sent, while the runner runs it.
        run_until_cut(&actor, "runner_sent", signal, &job).await;
        drop(actor);
        settle(&fixture, 1).await;

        // The reopened object finalizes the call from its claim: no answer
        // is journaled yet, so the turn is told the outcome is unknown.
        let (successor, _) = fixture.activate();
        let ledger = Ledger {
            claim: Some(claimed),
            offers: RefCell::new(Vec::new()),
        };
        let finalized = RefCell::new(Vec::new());
        successor
            .offer_claims(7, |key, evidence, outcome| {
                finalized.borrow_mut().push(text(&Ok(outcome)));
                std::future::ready(ledger.offer(key, evidence))
            })
            .await
            .unwrap();
        assert!(finalized.borrow()[0].contains("outcome is unknown"));
        assert!(consumed(&successor, "call-1"));
        let steers = |actor: &LineActor<Host>| {
            actor
                .transaction(|protocol| line::pending_steers(protocol, "turn"))
                .unwrap()
        };
        assert_eq!(steers(&successor), Vec::new());
        assert!(!successor.steer_pending.get());

        // The reopened session's newer owner replays the call: the runner's
        // retained answer reaches the turn as one steer, never a rerun, and
        // wakes a running turn's steer loop to inject it.
        successor.reconcile_runner(&owner(2)).await;
        assert!(successor.steer_pending.get());
        successor.reconcile_runner(&owner(2)).await;
        let delivered = steers(&successor);
        assert_eq!(delivered.len(), 1, "{delivered:?}");
        assert!(
            delivered[0].text.contains("exit code: 0\nstdout:\n1"),
            "{}",
            delivered[0].text
        );
        assert!(journal_calls(&successor)[0].acked);
        assert_eq!(fixture.runs(), 1);
        // The steer starts no turn of its own.
        let turns = successor
            .transaction(|protocol| {
                protocol
                    .sql()
                    .optional("SELECT count(*) FROM line_turn", &[], |row| row.i64(0))
                    .map_err(Into::into)
            })
            .unwrap();
        assert_eq!(turns, Some(0));
    });
}
