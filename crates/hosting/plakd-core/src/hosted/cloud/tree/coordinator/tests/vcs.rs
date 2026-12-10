//! The tree's VCS stages against the real runner service on a real git
//! repository: every crash point around a step, a restarted runner, idle
//! reclamation, and two forked children landing on one checkout.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use futures_channel::mpsc;
use futures_util::StreamExt as _;
use plakd_runner::remote_vcs::vcs_runner_extension;
use plakd_runner::workspace::vcs_fixtures::git_repo;
use plakous::runner::protocol::VersionTriple;
use plakous::runner::{RunnerIdentity, RunnerOptions, RunnerService};
use plakous::tools::runner::{RunnerExtension, RunnerVerb, ServeFuture};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};
use crate::hosted::cloud::runner::{RunnerChannel, RunnerHost, RunnerPin, RunnerRoute, hex};
use crate::hosted::cloud::tree::{VcsCut, VcsHost};
use crate::orchestration::protocol::{
    AdoptCandidateRequest, CandidateId, NodeStatus, WorkspaceIdRequest, WorkspaceStatus,
};

const RUNNER: &str = "fixture";
const MACHINE: &str = "fixture-machine";

fn version() -> VersionTriple {
    VersionTriple::current("vcs-test", "debug")
}

/// The runner's VCS extension, recording each effect that actually runs.
struct Counted {
    inner: Arc<dyn RunnerExtension>,
    effects: Arc<Mutex<Vec<String>>>,
}

impl RunnerExtension for Counted {
    fn reclamation_path(&self, verb: RunnerVerb, payload: &Value) -> Option<PathBuf> {
        self.inner.reclamation_path(verb, payload)
    }

    fn serve(&self, verb: RunnerVerb, payload: Value) -> ServeFuture {
        if matches!(verb, RunnerVerb::VcsEffect) {
            self.effects
                .lock()
                .unwrap()
                .push(payload["op"].as_str().unwrap_or_default().to_owned());
        }
        self.inner.serve(verb, payload)
    }
}

/// The runner end: the real service over the repository, replaceable to
/// model a runner restart, which forgets every key it answered.
struct Runner {
    service: RefCell<RunnerService>,
    repo: PathBuf,
    effects: Arc<Mutex<Vec<String>>>,
    nonce: Cell<u64>,
}

impl Runner {
    fn service(repo: &Path, effects: &Arc<Mutex<Vec<String>>>) -> RunnerService {
        let scope =
            ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000d1a".parse().unwrap());
        RunnerService::with_options(
            ExecutionEnvironment::host(scope, repo, ".", ExecutionEnvironmentConfig::default())
                .unwrap(),
            RunnerIdentity {
                runner_id: RunnerId::new("fake").unwrap(),
                version: version(),
                boot_id: "boot-1".into(),
                binary_id: None,
            },
            RunnerOptions {
                machine_id: Some(MACHINE.into()),
                extension: Some(Arc::new(Counted {
                    inner: vcs_runner_extension(Arc::new(|_| true), None),
                    effects: Arc::clone(effects),
                })),
                ..RunnerOptions::default()
            },
        )
        .unwrap()
    }

    fn restart(&self) {
        *self.service.borrow_mut() = Self::service(&self.repo, &self.effects);
    }

    fn effects(&self) -> Vec<String> {
        self.effects.lock().unwrap().clone()
    }
}

struct Channel {
    writes: mpsc::UnboundedSender<Vec<u8>>,
    reads: RefCell<mpsc::UnboundedReceiver<Vec<u8>>>,
    intent: Cell<bool>,
    closed: Cell<bool>,
    tasks: RefCell<Vec<tokio::task::JoinHandle<()>>>,
}

impl RunnerChannel for Channel {
    fn send(&self, bytes: Vec<u8>) -> std::result::Result<(), HostError> {
        if self.closed.get() {
            return Err("closed".into());
        }
        // The uplink consumes the bind intent before the daemon.
        let bytes = if self.intent.replace(false) {
            if bytes.first() != Some(&1) {
                return Err("no bind intent".into());
            }
            bytes[1..].to_vec()
        } else {
            bytes
        };
        if !bytes.is_empty() {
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

    // The runner keeps serving what it was sent, as a real one does when
    // its host goes away; it only loses the connection.
    fn close(&self) {
        self.closed.set(true);
        for task in self.tasks.borrow_mut().drain(..) {
            task.abort();
        }
    }
}

struct Opener(Rc<Runner>);

impl RunnerHost for Opener {
    fn open(&self) -> LocalFuture<'_, std::result::Result<Rc<dyn RunnerChannel>, HostError>> {
        Box::pin(async move {
            let (host, runner) = tokio::io::duplex(64 * 1024);
            let service = self.0.service.borrow().clone();
            tokio::task::spawn_local(async move {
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
            Ok(Rc::new(Channel {
                writes,
                reads: RefCell::new(reads),
                intent: Cell::new(true),
                closed: Cell::new(false),
                tasks: RefCell::new(vec![sending, receiving]),
            }) as Rc<dyn RunnerChannel>)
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

/// One tree activation's runner host. An armed cut stops the run there,
/// as a tree reset would.
struct Host {
    runner: Rc<Runner>,
    instance: String,
    now: Cell<i64>,
    cut: Cell<Option<VcsCut>>,
}

impl VcsHost for Host {
    fn route(&self, name: &str) -> Option<RunnerRoute> {
        (name == RUNNER).then(|| RunnerRoute {
            host: Rc::new(Opener(Rc::clone(&self.runner))),
            home: "fixture-home".into(),
            version: version(),
            machine: hex(&Sha256::digest(MACHINE.as_bytes())),
            pin: Some(RunnerPin {
                runner_id: "fake".into(),
                machine_id: MACHINE.into(),
            }),
        })
    }

    fn instance(&self) -> String {
        self.instance.clone()
    }

    fn now_ms(&self) -> i64 {
        self.now.get()
    }

    fn proceed(&self, cut: VcsCut) -> bool {
        if self.cut.get() == Some(cut) {
            self.cut.set(None);
            return false;
        }
        true
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    _repo: tempfile::TempDir,
    repo: PathBuf,
    runner: Rc<Runner>,
    seq: Cell<i64>,
}

impl Fixture {
    /// A tree over a fresh git repository, its root line created.
    fn new() -> (Self, TreeCoordinator<NativeDatabase>) {
        let dir = tempfile::tempdir().unwrap();
        let repo = git_repo();
        let path = repo.path().canonicalize().unwrap();
        let effects = Arc::new(Mutex::new(Vec::new()));
        let fixture = Self {
            dir: dir.path().to_owned(),
            _dir: dir,
            runner: Rc::new(Runner {
                service: RefCell::new(Runner::service(&path, &effects)),
                repo: path.clone(),
                effects,
                nonce: Cell::new(0),
            }),
            repo: path,
            _repo: repo,
            seq: Cell::new(0),
        };
        let tree = reopen(&fixture.dir, 10);
        let request = CreateTree {
            home_id: "fixture-home".to_owned(),
            tree_id: ID.to_owned(),
            session_id: ID.to_owned(),
            settings_revision: 1,
            profile: TreeProfile {
                name: None,
                epoch: OrchestrationSnapshot::freeze(RosterInput::test_working_set(
                    "fixture-tuple",
                )),
                composition: crate::hosted::binding::CompositionSelection::default(),
            },
            runner: RunnerDisplay {
                name: RUNNER.to_owned(),
                runner_id: "fixture-runner".to_owned(),
                workspace_root: fixture.repo.clone(),
                workspace_cwd: fixture.repo.clone(),
            },
            seed: None,
        };
        send(
            &tree,
            "home",
            1,
            TreeRequest::CreateTree(Box::new(request)),
            10,
        );
        drain(&tree, &fixture.dir, 10);
        (fixture, tree)
    }

    /// A new activation of the tree: a new generation, so a new host
    /// instance, with its VCS timers rebuilt.
    fn reopen(&self, now: i64) -> (TreeCoordinator<NativeDatabase>, Host) {
        let tree = reopen(&self.dir, now);
        let host = self.host(&tree, now);
        (tree, host)
    }

    fn host(&self, tree: &TreeCoordinator<NativeDatabase>, now: i64) -> Host {
        Host {
            runner: Rc::clone(&self.runner),
            instance: format!("tree:{ID}:{}", tree.generation()),
            now: Cell::new(now),
            cut: Cell::new(None),
        }
    }

    /// A root topology call, on the root line's next sequence.
    fn call(&self, tree: &TreeCoordinator<NativeDatabase>, id: &str, call: TopologyTool) -> Value {
        self.seq.set(self.seq.get() + 1);
        match tool(tree, self.seq.get(), id, call) {
            Settlement::Applied(body) => body,
            other => panic!("{id}: {other:?}"),
        }
    }

    fn fork(&self, tree: &TreeCoordinator<NativeDatabase>, name: &str) -> String {
        let mut request = SpawnAgentRequest::test_named(
            "implement",
            Tier::Mutate,
            name,
            &format!("edit SEED.txt as {name}"),
        );
        request.workspace = SpawnWorkspace::Fork;
        let body = self.call(tree, name, TopologyTool::SpawnAgent(request));
        assert_eq!(body["result"]["workspace"]["mode"], "fork", "{body}");
        body["result"]["agent_id"].as_str().unwrap().to_owned()
    }
}

fn local<F: Future<Output = ()>>(test: F) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test);
}

fn rows<T>(tree: &TreeCoordinator<NativeDatabase>, read: impl FnOnce(&ProductAgentTree) -> T) -> T {
    tree.store
        .coordinate(|_, rows| Ok(read(rows.as_ref().unwrap())))
        .unwrap()
}

fn open_stages(tree: &TreeCoordinator<NativeDatabase>) -> Vec<String> {
    rows(tree, |rows| {
        rows.vcs_stages()
            .into_iter()
            .map(|(id, intent)| format!("{id}: {:?}", intent.stage))
            .collect()
    })
}

/// Runs due stages until none is open, letting a step the runner still
/// runs come due again.
async fn settle_stages(tree: &TreeCoordinator<NativeDatabase>, host: &Host) {
    for _ in 0..40 {
        tree.run_vcs(host).await.unwrap();
        if open_stages(tree).is_empty() {
            return;
        }
        host.now.set(host.now.get() + 6_000);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("stages never settled: {:?}", open_stages(tree));
}

fn copy(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> (PathBuf, WorkspaceStatus) {
    rows(tree, |rows| {
        let row = &rows.workspaces()[&format!("ws-{agent}")];
        (row.path.clone(), row.status)
    })
}

/// Creates `agent`'s line, runs its first turn, which `edit` does in its
/// copy, and ends it.
fn run_child(
    fixture: &Fixture,
    tree: &TreeCoordinator<NativeDatabase>,
    agent: &str,
    n: u8,
    edit: &str,
    now: i64,
) {
    drain(tree, &fixture.dir, now);
    drain(tree, &fixture.dir, now);
    let command = rows(tree, |rows| {
        rows.commands()
            .values()
            .find(|command| command.recipient == agent && command.kind == AgentCommandKind::Start)
            .expect("the child was started")
            .command_id
            .clone()
    });
    let line = line_object(&line_for_node(ID, agent).unwrap());
    send(
        tree,
        &line,
        1,
        facts(agent, 1, vec![accepted(&command, turn(n))]),
        now,
    );
    let (path, _) = copy(tree, agent);
    let roster = tree.attach(agent, None).unwrap().unwrap().roster;
    let row = roster.iter().find(|row| row.agent_id == agent).unwrap();
    assert_eq!(
        row.path.as_os_str(),
        path.as_os_str(),
        "the child runs in its copy, byte for byte"
    );
    std::fs::write(path.join("SEED.txt"), edit).unwrap();
    send(
        tree,
        &line,
        2,
        facts(
            agent,
            2,
            vec![ended(&command, turn(n), FeedTurnOutcome::Refused)],
        ),
        now,
    );
    assert_eq!(status(tree, agent), NodeStatus::Sealing);
}

fn candidate(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> CandidateId {
    rows(tree, |rows| {
        rows.attempt(agent).unwrap().candidate_id.clone()
    })
    .expect("the seal recorded a candidate")
}

fn adopt(candidate: &CandidateId) -> TopologyTool {
    TopologyTool::AdoptCandidate(AdoptCandidateRequest {
        revert: false,
        accept_conflicts: false,
        candidate_id: candidate.clone(),
        expected_target: None,
        evidence: None,
    })
}

fn discard(workspace: &str) -> TopologyTool {
    TopologyTool::DiscardWorkspace(WorkspaceIdRequest {
        workspace_id: workspace.to_owned(),
    })
}

fn seed(fixture: &Fixture) -> String {
    std::fs::read_to_string(fixture.repo.join("SEED.txt")).unwrap()
}

/// Two forked children edit the same file in their own copies. Both seal
/// into candidates; the parent lands one, the other reports a clean
/// conflict that leaves the checkout as it was, and discarding it removes
/// its copy and its pin.
#[test]
fn two_forked_children_seal_and_only_one_lands() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let one = fixture.fork(&tree, "one");
        let two = fixture.fork(&tree, "two");
        settle_stages(&tree, &host).await;
        let (one_path, state) = copy(&tree, &one);
        assert_eq!(state, WorkspaceStatus::Active);
        assert!(one_path.starts_with(&fixture.repo) && one_path.is_dir());
        run_child(&fixture, &tree, &one, 1, "one\n", 100);
        run_child(&fixture, &tree, &two, 2, "two\n", 100);
        settle_stages(&tree, &host).await;
        assert_eq!(status(&tree, &one), NodeStatus::Failed);
        let (first, second) = (candidate(&tree, &one), candidate(&tree, &two));
        // The parent's result mail names each candidate, whether it is
        // still unread or already rides a root wake.
        let bodies = rows(&tree, |rows| {
            rows.hosted_mail_ids(ID)
                .into_iter()
                .chain(
                    rows.commands()
                        .values()
                        .flat_map(|command| command.message_ids.clone()),
                )
                .filter_map(|id| rows.mail(&id).map(|mail| mail.body.clone()))
                .collect::<Vec<_>>()
        });
        for sealed in [&first, &second] {
            assert!(
                bodies.iter().any(|body| body.contains(sealed.as_str())),
                "{sealed}: {bodies:?}"
            );
        }
        assert_eq!(seed(&fixture), "seed\n", "nothing lands before an adopt");

        let parked = fixture.call(&tree, "adopt-one", adopt(&first));
        assert_eq!(parked, json!({"kind": "pending"}));
        settle_stages(&tree, &host).await;
        let landed = fixture.call(&tree, "adopt-one", adopt(&first));
        assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
        assert_eq!(seed(&fixture), "one\n");
        assert_eq!(copy(&tree, &one).1, WorkspaceStatus::Adopted);

        fixture.call(&tree, "adopt-two", adopt(&second));
        settle_stages(&tree, &host).await;
        let refused = fixture.call(&tree, "adopt-two", adopt(&second));
        let result = &refused["result"];
        assert_eq!(result["outcome"], "refused", "{refused}");
        assert_eq!(result["error"]["code"], "merge_conflict", "{refused}");
        assert_eq!(result["conflicts"][0]["path"], "SEED.txt", "{refused}");
        assert_eq!(seed(&fixture), "one\n", "a conflict changes nothing");
        let (two_path, state) = copy(&tree, &two);
        assert_eq!(state, WorkspaceStatus::Active);
        assert_eq!(
            std::fs::read_to_string(two_path.join("SEED.txt")).unwrap(),
            "two\n"
        );

        fixture.call(&tree, "discard-two", discard(&format!("ws-{two}")));
        settle_stages(&tree, &host).await;
        let discarded = fixture.call(&tree, "discard-two", discard(&format!("ws-{two}")));
        assert_eq!(discarded["result"]["status"], "discarded", "{discarded}");
        assert_eq!(copy(&tree, &two).1, WorkspaceStatus::Discarded);
        assert!(!two_path.exists(), "the copy is removed");
        assert!(rows(&tree, |rows| !rows.candidates().contains_key(&second)));
        assert!(one_path.is_dir(), "the adopted copy is kept");

        let effects = fixture.runner.effects();
        for (op, count) in [
            ("mint", 2),
            ("seal", 2),
            ("adopt", 2),
            ("unmint", 1),
            ("unpin", 1),
        ] {
            assert_eq!(
                effects.iter().filter(|effect| *effect == op).count(),
                count,
                "{op}: {effects:?}"
            );
        }
    });
}

/// A tree reset at each point of a mint's step: recorded and unsent, sent
/// and unanswered, answered and uncommitted. The successor learns the step
/// by replaying its key and the runner mints exactly once.
#[test]
fn every_crash_point_of_a_mint_runs_it_once() {
    for cut in [VcsCut::Recorded, VcsCut::Sent, VcsCut::Answered] {
        local(async move {
            let (fixture, tree) = Fixture::new();
            let host = fixture.host(&tree, 100);
            let child = fixture.fork(&tree, "one");
            host.cut.set(Some(cut));
            tree.run_vcs(&host).await.unwrap();
            assert_eq!(host.cut.get(), None, "{cut:?} was reached");
            assert_eq!(open_stages(&tree).len(), 1, "{cut:?}");
            drop(tree);
            // A sent step finishes on the runner after its host is gone.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let (tree, host) = fixture.reopen(200);
            settle_stages(&tree, &host).await;
            assert_eq!(fixture.runner.effects(), ["mint"], "{cut:?}");
            let (path, state) = copy(&tree, &child);
            assert!(path.is_dir() && state == WorkspaceStatus::Active, "{cut:?}");
            let created = tree
                .alarm(host.now.get())
                .unwrap()
                .into_iter()
                .any(|delivery| {
                    matches!(decode::<LineControl>(&delivery.envelope.body),
                    Ok(LineControl::Create { node, .. }) if node.agent_id == child)
                });
            assert!(created, "{cut:?}: the child's line is created once minted");
        });
    }
}

/// A runner restarted after a step was recorded proves nothing about it.
/// The seal reruns, since sealing twice leaves one candidate; the adopt
/// faults rather than risk landing twice on the adopter's checkout.
#[test]
fn a_restarted_runner_reruns_a_seal_and_faults_an_adopt() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        run_child(&fixture, &tree, &child, 1, "one\n", 100);
        host.cut.set(Some(VcsCut::Recorded));
        tree.run_vcs(&host).await.unwrap();
        drop(tree);
        fixture.runner.restart();
        let (tree, host) = fixture.reopen(200);
        settle_stages(&tree, &host).await;
        let sealed = candidate(&tree, &child);
        assert_eq!(fixture.runner.effects(), ["mint", "seal"]);

        fixture.call(&tree, "adopt", adopt(&sealed));
        host.cut.set(Some(VcsCut::Recorded));
        tree.run_vcs(&host).await.unwrap();
        drop(tree);
        fixture.runner.restart();
        let (tree, host) = fixture.reopen(300);
        settle_stages(&tree, &host).await;
        let faulted = fixture.call(&tree, "adopt", adopt(&sealed));
        assert_eq!(
            faulted["result"]["outcome"], "recovery_required",
            "{faulted}"
        );
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopting);
        assert_eq!(fixture.runner.effects(), ["mint", "seal"], "no adopt ran");
        assert_eq!(seed(&fixture), "seed\n");
        // Another adopt from the copy waits for the operator.
        let again = fixture.call(&tree, "adopt-again", adopt(&sealed));
        assert_eq!(again["code"], "live_work", "{again}");
    });
}

/// A sealed copy idle for the epoch's `workspace_idle_seconds` is
/// reclaimed once its coverage is proved; its candidate stays.
#[test]
fn an_idle_copy_is_reclaimed_after_the_epochs_idle_seconds() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        run_child(&fixture, &tree, &child, 1, "one\n", 100);
        settle_stages(&tree, &host).await;
        let sealed = candidate(&tree, &child);
        let (path, _) = copy(&tree, &child);
        let idle = i64::from(rows(&tree, |rows| {
            rows.caller_epoch(&child).unwrap().workspace_idle_seconds
        })) * 1000;
        assert!(idle > 0);
        let due = rows(&tree, ProductAgentTree::reclaimable);
        let [(workspace, due)] = due.as_slice() else {
            panic!("one idle copy: {due:?}");
        };
        assert_eq!(workspace, &format!("ws-{child}"));
        // Idle since its attempt ended, for exactly the epoch's seconds.
        let ended = rows(&tree, |rows| {
            rows.attempt(&child).unwrap().ended_at.unwrap()
        });
        assert_eq!(*due, ended + idle.unsigned_abs());
        let due = i64::try_from(*due).unwrap();
        host.now.set(due - 1);
        tree.run_vcs(&host).await.unwrap();
        assert_eq!(
            copy(&tree, &child).1,
            WorkspaceStatus::Active,
            "not yet idle"
        );
        // The timer survives a reset.
        drop(tree);
        let (tree, host) = fixture.reopen(due);
        settle_stages(&tree, &host).await;
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::CleanRemoved);
        assert!(!path.exists());
        assert!(rows(&tree, |rows| rows.candidates().contains_key(&sealed)));
        assert_eq!(fixture.runner.effects(), ["mint", "seal", "unmint"]);
        // Its candidate still lands from the pin the launch checkout keeps.
        fixture.call(&tree, "adopt", adopt(&sealed));
        settle_stages(&tree, &host).await;
        let landed = fixture.call(&tree, "adopt", adopt(&sealed));
        assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
        assert_eq!(seed(&fixture), "one\n");
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::CleanRemoved);
    });
}

/// An adopt the runner answered, or still holds, is learned by replaying
/// its key after a reset: it lands once, never twice.
#[test]
fn an_adopt_sent_before_a_reset_lands_once() {
    for cut in [VcsCut::Sent, VcsCut::Answered] {
        local(async move {
            let (fixture, tree) = Fixture::new();
            let host = fixture.host(&tree, 100);
            let child = fixture.fork(&tree, "one");
            settle_stages(&tree, &host).await;
            run_child(&fixture, &tree, &child, 1, "one\n", 100);
            settle_stages(&tree, &host).await;
            let sealed = candidate(&tree, &child);
            fixture.call(&tree, "adopt", adopt(&sealed));
            host.cut.set(Some(cut));
            tree.run_vcs(&host).await.unwrap();
            assert_eq!(host.cut.get(), None, "{cut:?} was reached");
            drop(tree);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let (tree, host) = fixture.reopen(200);
            settle_stages(&tree, &host).await;
            let landed = fixture.call(&tree, "adopt", adopt(&sealed));
            assert_eq!(landed["result"]["outcome"], "adopted", "{cut:?}: {landed}");
            assert_eq!(seed(&fixture), "one\n");
            let adopts = fixture.runner.effects();
            assert_eq!(
                adopts.iter().filter(|effect| *effect == "adopt").count(),
                1,
                "{cut:?}: {adopts:?}"
            );
        });
    }
}

/// A copy its child left unchanged seals to nothing: no candidate, and the
/// pin the seal took is dropped.
#[test]
fn an_unchanged_copy_seals_to_no_candidate() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        run_child(&fixture, &tree, &child, 1, "seed\n", 100);
        settle_stages(&tree, &host).await;
        assert_eq!(status(&tree, &child), NodeStatus::Failed);
        assert!(rows(&tree, |rows| rows
            .attempt(&child)
            .unwrap()
            .candidate_id
            .is_none()));
        assert!(rows(&tree, |rows| rows.candidates().is_empty()));
        assert_eq!(fixture.runner.effects(), ["mint", "seal", "unpin"]);
    });
}

/// A parked adopt's reply reaches its line as exactly the value the tree
/// recorded, and a wait's result still travels as a wait.
#[test]
fn a_parked_reply_travels_as_its_value_and_a_wait_as_a_wait() {
    use crate::hosted::cloud::tree::WaitResult;

    let reply = json!({"purpose": "adopt", "outcome": "adopted", "files": ["M SEED.txt"]});
    let parked = LineControl::WaitResult {
        call: "adopt".to_owned(),
        result: WaitResult {
            output: Some(reply.clone()),
            ..WaitResult::default()
        },
    };
    let encoded = serde_json::to_value(&parked).unwrap();
    assert_eq!(encoded["result"], reply);
    assert_eq!(
        serde_json::from_value::<LineControl>(encoded).unwrap(),
        parked
    );
    let wait = LineControl::WaitResult {
        call: "wait".to_owned(),
        result: WaitResult {
            timed_out: true,
            ..WaitResult::default()
        },
    };
    let encoded = serde_json::to_value(&wait).unwrap();
    assert_eq!(
        encoded["result"],
        json!({"agents": [], "mail": [], "timed_out": true})
    );
    assert_eq!(
        serde_json::from_value::<LineControl>(encoded).unwrap(),
        wait
    );
}
