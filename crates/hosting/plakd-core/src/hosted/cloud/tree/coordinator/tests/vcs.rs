//! The tree's VCS stages against the real runner service on a real git
//! repository: every crash point around a step, a restarted runner, a
//! refused or failed step, idle reclamation, two forked children landing
//! on one checkout, and a deleted session's teardown.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use futures_channel::mpsc;
use futures_util::StreamExt as _;
use plakd_runner::remote_vcs::vcs_runner_extension;
use plakd_runner::{RunnerIdentity, RunnerOptions, RunnerService, WorkspaceCatalog};
use plakd_wire_types::projects::Repository;
use plakd_wire_types::views::ResultState;
use plakous::runner::protocol::VersionTriple;
use plakous::tools::runner::{RunnerExtension, RunnerVerb, ServeFailure, ServeFuture};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};
use plakous_test_support::vcs::git_repo;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};
use crate::hosted::cloud::runner::{RunnerChannel, RunnerHost, RunnerPin, RunnerRoute, hex};
use crate::hosted::cloud::tree::VcsHost;
use crate::hosted::cloud::tree::coordinator::vcs::VcsCut;
use crate::orchestration::protocol::{
    AgentChangesAction, ApplyAgentChangesRequest, CandidateId, NodeStatus, StopAgentRequest,
    StopMode, WorkspaceStatus,
};
use crate::orchestration::tree::intents::{VcsStageIntent, VcsStageKind};

mod clone;

const RUNNER: &str = "fixture";
const MACHINE: &str = "fixture-machine";

fn version() -> VersionTriple {
    VersionTriple::current("vcs-test", "debug")
}

/// How the runner answers the next effect of one op instead of running it.
#[derive(Clone, Copy, Debug)]
enum Scripted {
    /// Refused without running anything.
    Refuse,
    /// A backend error that does not prove the effect had none.
    Fail,
    /// An answer in no schema the tree reads.
    Garbage,
}

type Script = Arc<Mutex<HashMap<String, Scripted>>>;

/// The runner's VCS extension, recording each effect that actually runs.
struct Counted {
    inner: Arc<dyn RunnerExtension>,
    effects: Arc<Mutex<Vec<String>>>,
    script: Script,
}

impl RunnerExtension for Counted {
    fn reclamation_path(&self, verb: RunnerVerb, payload: &Value) -> Option<PathBuf> {
        self.inner.reclamation_path(verb, payload)
    }

    fn quiet_workspace(&self, verb: RunnerVerb, payload: &Value) -> Option<(PathBuf, Value)> {
        self.inner.quiet_workspace(verb, payload)
    }

    fn serve(&self, verb: RunnerVerb, payload: Value) -> ServeFuture {
        if matches!(verb, RunnerVerb::VcsEffect | RunnerVerb::VcsRead) {
            let op = payload["op"].as_str().unwrap_or_default().to_owned();
            let answer = match self.script.lock().unwrap().remove(&op) {
                Some(Scripted::Refuse) => Err(ServeFailure::Unsupported),
                Some(Scripted::Fail) => Err(ServeFailure::Backend {
                    error: json!("the disk filled mid-landing"),
                    proven_no_effect: false,
                }),
                Some(Scripted::Garbage) => Ok(json!({"unexpected": true})),
                None => {
                    if matches!(verb, RunnerVerb::VcsEffect) {
                        self.effects.lock().unwrap().push(op);
                    }
                    return self.inner.serve(verb, payload);
                }
            };
            return Box::pin(std::future::ready(answer));
        }
        self.inner.serve(verb, payload)
    }
}

/// The runner end: the real service over the repository, replaceable to
/// model a runner restart, which forgets every key it answered.
struct Runner {
    service: RefCell<RunnerService>,
    repo: PathBuf,
    /// The product home of a runner new enough to serve projects.
    home: RefCell<Option<PathBuf>>,
    effects: Arc<Mutex<Vec<String>>>,
    script: Script,
    nonce: Cell<u64>,
}

impl Runner {
    fn service(
        repo: &Path,
        home: Option<&Path>,
        effects: &Arc<Mutex<Vec<String>>>,
        script: &Script,
    ) -> RunnerService {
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
                workspace_catalog: home.map(|home| {
                    let roots = vec![repo.to_owned()];
                    Arc::new(WorkspaceCatalog::machine(roots, home, false).unwrap())
                }),
                extension: Some(Arc::new(Counted {
                    inner: vcs_runner_extension(Arc::new(|_| true), None),
                    effects: Arc::clone(effects),
                    script: Arc::clone(script),
                })),
                ..RunnerOptions::default()
            },
        )
        .unwrap()
    }

    fn restart(&self) {
        *self.service.borrow_mut() = Self::service(
            &self.repo,
            self.home.borrow().as_deref(),
            &self.effects,
            &self.script,
        );
    }

    fn effects(&self) -> Vec<String> {
        self.effects.lock().unwrap().clone()
    }

    /// The next `op` effect is answered as `scripted`, and does not run.
    fn script(&self, op: &str, scripted: Scripted) {
        self.script.lock().unwrap().insert(op.to_owned(), scripted);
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
/// as a tree reset would; an offline host reaches no runner.
struct Host {
    runner: Rc<Runner>,
    instance: String,
    now: Cell<i64>,
    cut: Cell<Option<VcsCut>>,
    offline: Cell<bool>,
}

impl VcsHost for Host {
    fn route(&self, name: &str) -> Option<RunnerRoute> {
        (name == RUNNER && !self.offline.get()).then(|| RunnerRoute {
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
        Self::over(git_repo())
    }

    /// A tree over `repo`, its root line created.
    fn over(repo: tempfile::TempDir) -> (Self, TreeCoordinator<NativeDatabase>) {
        Self::with_roster(repo, RosterInput::test_working_set("fixture-tuple"))
    }

    /// A tree whose orchestrator may fork mutating children of its own.
    fn deep() -> (Self, TreeCoordinator<NativeDatabase>) {
        let mut roster = RosterInput::test_working_set("fixture-tuple");
        roster.bounds.max_depth = 2;
        for binding in roster.templates.values_mut() {
            if binding.template == "orchestrate" {
                binding.max_tier = Tier::Mutate;
            }
        }
        Self::with_roster(git_repo(), roster)
    }

    fn with_roster(
        repo: tempfile::TempDir,
        roster: RosterInput,
    ) -> (Self, TreeCoordinator<NativeDatabase>) {
        let path = repo.path().canonicalize().unwrap();
        let (fixture, tree) = Self::created(repo, roster, path, None);
        drain(&tree, &fixture.dir, 10);
        (fixture, tree)
    }

    /// A tree whose session was created at `workspace`, where `clone` is
    /// still to be cloned.
    fn created(
        repo: tempfile::TempDir,
        roster: RosterInput,
        workspace: PathBuf,
        clone: Option<Repository>,
    ) -> (Self, TreeCoordinator<NativeDatabase>) {
        let dir = tempfile::tempdir().unwrap();
        let path = repo.path().canonicalize().unwrap();
        let effects = Arc::new(Mutex::new(Vec::new()));
        let script = Script::default();
        let home = clone.is_some().then(|| dir.path().to_owned());
        let fixture = Self {
            dir: dir.path().to_owned(),
            _dir: dir,
            runner: Rc::new(Runner {
                service: RefCell::new(Runner::service(&path, home.as_deref(), &effects, &script)),
                repo: path.clone(),
                home: RefCell::new(home),
                effects,
                script,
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
                epoch: OrchestrationSnapshot::freeze(roster),
                composition: plakd_wire_types::CompositionSelection::default(),
            },
            runner: RunnerDisplay {
                name: RUNNER.to_owned(),
                runner_id: "fixture-runner".to_owned(),
                workspace_root: workspace.clone(),
                workspace_cwd: workspace,
            },
            seed: None,
            imported_rows: Vec::new(),
            clone,
        };
        send(
            &tree,
            "home",
            1,
            TreeRequest::CreateTree(Box::new(request)),
            10,
        );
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
            offline: Cell::new(false),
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
/// copy, and ends it. Returns the node's status once its turn ended.
fn run_child(
    fixture: &Fixture,
    tree: &TreeCoordinator<NativeDatabase>,
    agent: &str,
    n: u8,
    edit: &str,
    now: i64,
) -> NodeStatus {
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
    status(tree, agent)
}

/// The bodies of the root's result mail, unread or riding a root wake.
fn parent_mail(tree: &TreeCoordinator<NativeDatabase>) -> Vec<String> {
    rows(tree, |rows| {
        rows.hosted_mail_ids(ID)
            .into_iter()
            .chain(
                rows.commands()
                    .values()
                    .flat_map(|command| command.message_ids.clone()),
            )
            .filter_map(|id| rows.mail(&id).map(|mail| mail.body.clone()))
            .collect()
    })
}

fn failure(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> Option<String> {
    rows(tree, |rows| {
        rows.attempt(agent)
            .unwrap()
            .failure
            .as_ref()
            .map(|failure| failure.kind.clone())
    })
}

/// The candidate pins the launch checkout holds.
fn pins(fixture: &Fixture) -> Vec<String> {
    let listed = std::process::Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", "refs/plak/"])
        .current_dir(&fixture.repo)
        .output()
        .unwrap();
    String::from_utf8(listed.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn candidate(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> CandidateId {
    rows(tree, |rows| {
        rows.attempt(agent).unwrap().candidate_id.clone()
    })
    .expect("the seal recorded a candidate")
}

/// What a client is told became of the result of `agent`'s current attempt.
fn result(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> Option<ResultState> {
    let mut nodes = tree.topology_view().unwrap().unwrap().nodes.into_iter();
    nodes.find(|node| node.agent_id == agent).unwrap().result
}

/// The rows that keep a refused adopt.
fn refusals(tree: &TreeCoordinator<NativeDatabase>) -> usize {
    rows(tree, |rows| {
        let kinds = rows.operations().values().map(|row| &row.tool_name);
        kinds.filter(|kind| *kind == "vcs_adopt_conflict").count()
    })
}

fn adopt(agent: &str) -> TopologyTool {
    TopologyTool::ApplyAgentChanges(ApplyAgentChangesRequest {
        agent_id: agent.to_owned(),
        action: AgentChangesAction::Adopt,
        expected_target: None,
    })
}

fn discard(agent: &str) -> TopologyTool {
    TopologyTool::ApplyAgentChanges(ApplyAgentChangesRequest {
        agent_id: agent.to_owned(),
        action: AgentChangesAction::Discard,
        expected_target: None,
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
        for (n, agent) in [(1, &one), (2, &two)] {
            let edit = format!("{}\n", ["one", "two"][usize::from(n) - 1]);
            let ended = run_child(&fixture, &tree, agent, n, &edit, 100);
            assert_eq!(ended, NodeStatus::Sealing);
        }
        settle_stages(&tree, &host).await;
        assert_eq!(status(&tree, &one), NodeStatus::Failed);
        let (first, second) = (candidate(&tree, &one), candidate(&tree, &two));
        // The parent's result mail names each candidate, whether it is
        // still unread or already rides a root wake.
        let bodies = parent_mail(&tree);
        for sealed in [&first, &second] {
            assert!(
                bodies.iter().any(|body| body.contains(sealed.as_str())),
                "{sealed}: {bodies:?}"
            );
        }
        assert_eq!(seed(&fixture), "seed\n", "nothing lands before an adopt");
        let results = || [&one, &two].map(|agent| result(&tree, agent));
        assert_eq!(results(), [Some(ResultState::Waiting); 2]);

        let parked = fixture.call(&tree, "adopt-one", adopt(&one));
        assert_eq!(parked, json!({"kind": "pending"}));
        settle_stages(&tree, &host).await;
        let landed = fixture.call(&tree, "adopt-one", adopt(&one));
        assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
        assert_eq!(seed(&fixture), "one\n");
        assert_eq!(copy(&tree, &one).1, WorkspaceStatus::Adopted);
        let [applied, waiting] = [ResultState::Applied, ResultState::Waiting].map(Some);
        assert_eq!(results(), [applied, waiting]);

        fixture.call(&tree, "adopt-two", adopt(&two));
        settle_stages(&tree, &host).await;
        let refused = fixture.call(&tree, "adopt-two", adopt(&two));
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
        assert_eq!(results(), [applied, Some(ResultState::Conflicts)]);

        // A copy that the runner did not remove is not told as gone.
        fixture.runner.script("unmint", Scripted::Refuse);
        fixture.call(&tree, "discard-refused", discard(&two));
        assert_eq!(refusals(&tree), 0, "forgotten once the discard starts");
        settle_stages(&tree, &host).await;
        assert_eq!(copy(&tree, &two).1, WorkspaceStatus::Discarding);
        assert_eq!(results(), [applied, waiting]);
        assert!(two_path.is_dir());

        fixture.call(&tree, "discard-two", discard(&two));
        settle_stages(&tree, &host).await;
        let discarded = fixture.call(&tree, "discard-two", discard(&two));
        assert_eq!(discarded["result"]["status"], "discarded", "{discarded}");
        assert_eq!(copy(&tree, &two).1, WorkspaceStatus::Discarded);
        assert_eq!(results(), [applied, Some(ResultState::Discarded)]);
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

/// A result refused for a conflict says so, also after a reset, and is tried
/// again as before: the try forgets the refusal, and the result lands once
/// the parent's checkout allows it. Another task has a result of its own.
#[test]
fn a_refused_result_says_so_until_it_is_tried_again_or_its_child_is_retasked() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, _) = idle_child(&fixture, &tree, &host, "one", Some("one\n")).await;
        let parent = |text: &str| std::fs::write(fixture.repo.join("SEED.txt"), text).unwrap();
        parent("parent\n");
        fixture.call(&tree, "adopt-1", adopt(&child));
        settle_stages(&tree, &host).await;
        assert_eq!(result(&tree, &child), Some(ResultState::Conflicts));
        drop(tree);
        let (tree, host) = fixture.reopen(200);
        assert_eq!(result(&tree, &child), Some(ResultState::Conflicts));

        parent("seed\n");
        let parked = fixture.call(&tree, "adopt-2", adopt(&child));
        assert_eq!(parked, json!({"kind": "pending"}));
        assert_eq!(refusals(&tree), 0);
        assert_eq!(result(&tree, &child), Some(ResultState::Waiting));
        settle_stages(&tree, &host).await;
        assert_eq!(seed(&fixture), "one\n");
        assert_eq!(result(&tree, &child), Some(ResultState::Applied));

        // The copy stays adopted, whatever becomes of the second result.
        let retask = async |key: &str, seq: (i64, u8), text: &str| {
            fixture.call(&tree, key, followup(&child, Some(false)));
            settle_stages(&tree, &host).await;
            assert_eq!((refusals(&tree), result(&tree, &child)), (0, None));
            run_followup(&fixture, &tree, &host, &child, seq, |copy| {
                std::fs::write(copy.join("SEED.txt"), text).unwrap();
            })
            .await;
            assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopted);
            assert_eq!(result(&tree, &child), Some(ResultState::Waiting));
        };
        retask("second", (3, 2), "two\n").await;
        parent("parent\n");
        fixture.call(&tree, "adopt-3", adopt(&child));
        settle_stages(&tree, &host).await;
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopted);
        assert_eq!(result(&tree, &child), Some(ResultState::Conflicts));

        // A host that does not know the refusal keeps it beside the next result.
        let sql = |text: &str| {
            let store = rusqlite::Connection::open(fixture.dir.join("tree.sqlite")).unwrap();
            store.execute_batch(text).unwrap();
        };
        sql("CREATE TABLE refused AS SELECT * FROM agent_operations
             WHERE tool_name = 'vcs_adopt_conflict'");
        retask("third", (5, 3), "three\n").await;
        drop((tree, host));
        sql("INSERT INTO agent_operations SELECT * FROM refused; DROP TABLE refused");
        let (tree, _) = fixture.reopen(300);
        assert_eq!(refusals(&tree), 1);
        assert_eq!(result(&tree, &child), Some(ResultState::Waiting));
    });
}

/// An adopt fenced on a snapshot of the parent's checkout lands only on
/// that snapshot: a checkout that moved after the parent read it refuses
/// `target_changed`, naming its current snapshot, and changes nothing.
#[test]
fn an_adopt_fenced_on_a_moved_checkout_is_refused_and_changes_nothing() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let one = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        assert_eq!(
            run_child(&fixture, &tree, &one, 1, "one\n", 100),
            NodeStatus::Sealing
        );
        settle_stages(&tree, &host).await;
        let fenced = |target: &str| {
            TopologyTool::ApplyAgentChanges(ApplyAgentChangesRequest {
                agent_id: one.clone(),
                action: AgentChangesAction::Adopt,
                expected_target: Some(target.to_owned()),
            })
        };
        let run = async |key: &str, target: &str| {
            fixture.call(&tree, key, fenced(target));
            settle_stages(&tree, &host).await;
            fixture.call(&tree, key, fenced(target))["result"].clone()
        };
        let current = |result: &Value| {
            assert_eq!(result["outcome"], "refused", "{result}");
            assert_eq!(result["error"]["code"], "target_changed", "{result}");
            let message = result["error"]["message"].as_str().unwrap();
            message["the target moved: current is ".len()..]
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        };
        // The parent reads its checkout's snapshot from a refusal.
        let read = current(&run("adopt-read", "unknown").await);
        assert_eq!(seed(&fixture), "seed\n");
        // The checkout moves before the adopt.
        std::fs::write(fixture.repo.join("NOTES.txt"), "moved\n").unwrap();
        let moved = run("adopt-stale", &read).await;
        let now = current(&moved);
        assert_ne!(now, read);
        assert_eq!(seed(&fixture), "seed\n", "a refused adopt changes nothing");
        assert_eq!(copy(&tree, &one).1, WorkspaceStatus::Active);
        let landed = run("adopt-fresh", &now).await;
        assert_eq!(landed["outcome"], "adopted", "{landed}");
        assert_eq!(seed(&fixture), "one\n");
    });
}

/// What a parent runs in its own checkout for the id the adopt fence
/// takes: on git, `git rev-parse HEAD^{tree}` of a clean checkout; on jj,
/// the working-copy commit of `jj log -r @`.
fn own_target(repo: &Path, jj: bool) -> String {
    let output = if jj {
        std::process::Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
            .args([
                "--no-pager",
                "log",
                "--no-graph",
                "-r",
                "@",
                "-T",
                "commit_id",
            ])
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(repo)
            .output()
    } else {
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD^{tree}"])
            .current_dir(repo)
            .output()
    }
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A parent fences its first adopt on the id it reads from its own
/// checkout: the adopt lands when the checkout is still there, and is
/// refused `target_changed`, changing nothing, once its HEAD moved.
#[test]
fn a_first_adopt_fences_on_the_id_the_parent_reads_itself() {
    use plakous_test_support::vcs::{jj_available, jj_in, jj_repo};
    assert!(
        jj_available(),
        "workspace tests need jj (PLAK_TEST_JJ or PATH)"
    );
    for jj in [false, true] {
        for moved in [false, true] {
            local(async {
                let (fixture, tree) = if jj {
                    Fixture::over(jj_repo())
                } else {
                    Fixture::new()
                };
                let host = fixture.host(&tree, 100);
                let one = fixture.fork(&tree, "one");
                settle_stages(&tree, &host).await;
                assert_eq!(
                    run_child(&fixture, &tree, &one, 1, "one\n", 100),
                    NodeStatus::Sealing
                );
                settle_stages(&tree, &host).await;
                let target = own_target(&fixture.repo, jj);
                if moved {
                    std::fs::write(fixture.repo.join("NOTES.txt"), "moved\n").unwrap();
                    if jj {
                        jj_in(&fixture.repo, &["commit", "-m", "notes"]);
                    } else {
                        for args in [&["add", "NOTES.txt"][..], &["commit", "-qm", "notes"]] {
                            assert!(
                                std::process::Command::new("git")
                                    .args(args)
                                    .current_dir(&fixture.repo)
                                    .status()
                                    .unwrap()
                                    .success()
                            );
                        }
                    }
                }
                let adopt = TopologyTool::ApplyAgentChanges(ApplyAgentChangesRequest {
                    agent_id: one.clone(),
                    action: AgentChangesAction::Adopt,
                    expected_target: Some(target.clone()),
                });
                fixture.call(&tree, "adopt", adopt.clone());
                settle_stages(&tree, &host).await;
                let result = fixture.call(&tree, "adopt", adopt)["result"].clone();
                let case = format!("jj={jj} moved={moved} target={target}");
                if moved {
                    assert_eq!(result["outcome"], "refused", "{case}: {result}");
                    assert_eq!(
                        result["error"]["code"], "target_changed",
                        "{case}: {result}"
                    );
                    assert_eq!(seed(&fixture), "seed\n", "{case}: nothing changes");
                } else {
                    assert_eq!(result["outcome"], "adopted", "{case}: {result}");
                    assert_eq!(seed(&fixture), "one\n", "{case}");
                }
            });
        }
    }
}

/// A forked child is told it works in its own copy, and closing it with
/// `discard_workspace` removes that copy in the same call.
#[test]
fn a_forked_child_knows_its_copy_and_closing_it_can_discard_the_copy() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        drain(&tree, &fixture.dir, 100);
        drain(&tree, &fixture.dir, 100);
        let (path, _) = copy(&tree, &child);
        let start = rows(&tree, |rows| {
            rows.commands()
                .values()
                .find(|command| {
                    command.recipient == child && command.kind == AgentCommandKind::Start
                })
                .expect("the child was started")
                .text
                .clone()
        });
        assert!(
            start.contains(&format!("Workspace: {} (your own fork)", path.display()))
                && start.contains("your own fork of the parent's state")
                && !start.contains("shared"),
            "{start}"
        );
        let close = |fixture: &Fixture, tree| {
            fixture.call(
                tree,
                "close",
                TopologyTool::StopAgent(StopAgentRequest {
                    agent_id: child.clone(),
                    mode: StopMode::Close,
                    discard_workspace: Some(true),
                }),
            )
        };
        assert_eq!(close(&fixture, &tree), json!({"kind": "pending"}));
        settle_stages(&tree, &host).await;
        let closed = close(&fixture, &tree);
        assert_eq!(closed["result"]["status"], "discarded", "{closed}");
        assert_eq!(status(&tree, &child), NodeStatus::Closed);
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Discarded);
        assert!(!path.exists(), "the copy is removed");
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
        candidate(&tree, &child);
        assert_eq!(fixture.runner.effects(), ["mint", "seal"]);

        fixture.call(&tree, "adopt", adopt(&child));
        host.cut.set(Some(VcsCut::Recorded));
        tree.run_vcs(&host).await.unwrap();
        drop(tree);
        fixture.runner.restart();
        let (tree, host) = fixture.reopen(300);
        settle_stages(&tree, &host).await;
        let faulted = fixture.call(&tree, "adopt", adopt(&child));
        assert_eq!(
            faulted["result"]["outcome"], "recovery_required",
            "{faulted}"
        );
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopting);
        assert_eq!(fixture.runner.effects(), ["mint", "seal"], "no adopt ran");
        assert_eq!(seed(&fixture), "seed\n");
        // The adopter, having inspected its checkout, adopts again.
        fixture.call(&tree, "adopt-again", adopt(&child));
        settle_stages(&tree, &host).await;
        let landed = fixture.call(&tree, "adopt-again", adopt(&child));
        assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
        assert_eq!(seed(&fixture), "one\n");
        assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopted);
        assert_eq!(fixture.runner.effects(), ["mint", "seal", "adopt"]);
    });
}

/// A sealed copy idle for the epoch's `workspace_idle_seconds` is
/// reclaimed once its coverage is proved, on git and on jj; its candidate
/// stays.
#[test]
fn an_idle_copy_is_reclaimed_after_the_epochs_idle_seconds() {
    assert!(
        plakous_test_support::vcs::jj_available(),
        "workspace tests need jj (PLAK_TEST_JJ or PATH)"
    );
    for jj in [false, true] {
        local(async {
            let (fixture, tree) = if jj {
                Fixture::over(plakous_test_support::vcs::jj_repo())
            } else {
                Fixture::new()
            };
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
            assert_eq!(
                copy(&tree, &child).1,
                WorkspaceStatus::CleanRemoved,
                "jj={jj}"
            );
            assert!(!path.exists());
            assert!(rows(&tree, |rows| rows.candidates().contains_key(&sealed)));
            assert_eq!(fixture.runner.effects(), ["mint", "seal", "unmint"]);
            assert_eq!(result(&tree, &child), Some(ResultState::Waiting));
            // Its candidate still lands from the pin the launch checkout keeps.
            fixture.call(&tree, "adopt", adopt(&child));
            settle_stages(&tree, &host).await;
            let landed = fixture.call(&tree, "adopt", adopt(&child));
            assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
            assert_eq!(seed(&fixture), "one\n");
            assert_eq!(copy(&tree, &child).1, WorkspaceStatus::CleanRemoved);
            assert_eq!(result(&tree, &child), Some(ResultState::Applied));
        });
    }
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
            candidate(&tree, &child);
            fixture.call(&tree, "adopt", adopt(&child));
            host.cut.set(Some(cut));
            tree.run_vcs(&host).await.unwrap();
            assert_eq!(host.cut.get(), None, "{cut:?} was reached");
            drop(tree);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let (tree, host) = fixture.reopen(200);
            settle_stages(&tree, &host).await;
            let landed = fixture.call(&tree, "adopt", adopt(&child));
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

/// A runner that refuses a step will refuse it again: the stage settles in
/// the run that sent it. A refused seal reports its child with
/// `seal_failed`; a refused adopt leaves the copy as it was.
#[test]
fn a_refused_step_settles_in_the_run_that_sent_it() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let one = fixture.fork(&tree, "one");
        let two = fixture.fork(&tree, "two");
        settle_stages(&tree, &host).await;

        fixture.runner.script("seal", Scripted::Refuse);
        run_child(&fixture, &tree, &one, 1, "one\n", 100);
        tree.run_vcs(&host).await.unwrap();
        assert_eq!(open_stages(&tree), [] as [String; 0]);
        assert_eq!(status(&tree, &one), NodeStatus::Failed);
        assert_eq!(failure(&tree, &one).as_deref(), Some("seal_failed"));
        assert!(
            parent_mail(&tree)
                .iter()
                .any(|body| body.contains(&one) && body.contains("seal_failed")),
            "the child reports"
        );

        run_child(&fixture, &tree, &two, 2, "two\n", 100);
        settle_stages(&tree, &host).await;
        candidate(&tree, &two);
        fixture.runner.script("adopt", Scripted::Refuse);
        fixture.call(&tree, "adopt", adopt(&two));
        tree.run_vcs(&host).await.unwrap();
        assert_eq!(open_stages(&tree), [] as [String; 0]);
        let refused = fixture.call(&tree, "adopt", adopt(&two));
        assert_eq!(refused["result"]["outcome"], "refused", "{refused}");
        assert_eq!(copy(&tree, &two).1, WorkspaceStatus::Active);
        assert_eq!(seed(&fixture), "seed\n");
        assert_eq!(fixture.runner.effects(), ["mint", "mint", "seal"]);
    });
}

/// An adopt the runner failed without proving it inert, or answered in no
/// schema, may have landed in part: it faults, and its adopter's retry
/// lands it once.
#[test]
fn an_unproven_adopt_failure_faults_and_its_adopter_retries() {
    for scripted in [Scripted::Fail, Scripted::Garbage] {
        local(async move {
            let (fixture, tree) = Fixture::new();
            let host = fixture.host(&tree, 100);
            let child = fixture.fork(&tree, "one");
            settle_stages(&tree, &host).await;
            run_child(&fixture, &tree, &child, 1, "one\n", 100);
            settle_stages(&tree, &host).await;
            candidate(&tree, &child);
            fixture.runner.script("adopt", scripted);
            fixture.call(&tree, "adopt", adopt(&child));
            settle_stages(&tree, &host).await;
            let faulted = fixture.call(&tree, "adopt", adopt(&child));
            assert_eq!(
                faulted["result"]["outcome"], "recovery_required",
                "{scripted:?}: {faulted}"
            );
            assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopting);

            fixture.call(&tree, "retry", adopt(&child));
            settle_stages(&tree, &host).await;
            let landed = fixture.call(&tree, "retry", adopt(&child));
            assert_eq!(
                landed["result"]["outcome"], "adopted",
                "{scripted:?}: {landed}"
            );
            assert_eq!(seed(&fixture), "one\n");
            assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Adopted);
            assert_eq!(fixture.runner.effects(), ["mint", "seal", "adopt"]);
        });
    }
}

/// Interrupting a child whose turn already ended leaves its seal to record
/// the candidate and report it.
#[test]
fn interrupting_a_sealing_child_keeps_its_result() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        assert_eq!(
            run_child(&fixture, &tree, &child, 1, "one\n", 100),
            NodeStatus::Sealing
        );
        fixture.call(
            &tree,
            "interrupt",
            TopologyTool::StopAgent(StopAgentRequest {
                agent_id: child.clone(),
                mode: StopMode::Interrupt,
                discard_workspace: None,
            }),
        );
        assert_eq!(status(&tree, &child), NodeStatus::Sealing);
        // The list counts a child whose copy is still being sealed as working.
        let working = || {
            tree.directory().unwrap().unwrap().projection.body.unwrap()["working_children"].clone()
        };
        assert_eq!(working(), 1);
        settle_stages(&tree, &host).await;
        assert_eq!(status(&tree, &child), NodeStatus::Failed);
        assert_eq!(working(), 0);
        let sealed = candidate(&tree, &child);
        assert!(
            parent_mail(&tree)
                .iter()
                .any(|body| body.contains(sealed.as_str())),
            "the result names its candidate"
        );
    });
}

/// A child that settles while a child it forked is still sealing closes
/// that child: the seal still records the candidate, and nothing is left
/// open.
#[test]
fn a_settled_parent_closes_a_sealing_child_cleanly() {
    local(async {
        let (fixture, tree) = Fixture::deep();
        let host = fixture.host(&tree, 100);
        let lead = SpawnAgentRequest::test_named("orchestrate", Tier::Mutate, "lead", "split it")
            .freeform();
        let body = fixture.call(&tree, "lead", TopologyTool::SpawnAgent(lead));
        let lead = body["result"]["agent_id"].as_str().unwrap().to_owned();
        drain(&tree, &fixture.dir, 100);
        drain(&tree, &fixture.dir, 100);
        let start = rows(&tree, |rows| {
            rows.commands()
                .values()
                .find(|command| {
                    command.recipient == lead && command.kind == AgentCommandKind::Start
                })
                .unwrap()
                .command_id
                .clone()
        });
        let line = line_object(&line_for_node(ID, &lead).unwrap());
        send(
            &tree,
            &line,
            1,
            facts(&lead, 1, vec![accepted(&start, turn(1))]),
            100,
        );
        let mut request =
            SpawnAgentRequest::test_named("implement", Tier::Mutate, "one", "edit SEED.txt as one");
        request.workspace = SpawnWorkspace::Fork;
        let spawned = send(
            &tree,
            &line,
            2,
            child_call(1, "fork", TopologyTool::SpawnAgent(request)),
            100,
        )
        .settlement;
        let Settlement::Applied(body) = &spawned else {
            panic!("{spawned:?}")
        };
        let child = body["result"]["agent_id"].as_str().unwrap().to_owned();
        settle_stages(&tree, &host).await;
        assert_eq!(
            run_child(&fixture, &tree, &child, 2, "one\n", 100),
            NodeStatus::Sealing
        );
        send(
            &tree,
            &line,
            3,
            says_and_ends(&lead, 2, &start, turn(1), "done early"),
            100,
        );
        assert_eq!(status(&tree, &lead), NodeStatus::Completed);
        assert_eq!(status(&tree, &child), NodeStatus::Closed);
        assert_eq!(open_stages(&tree).len(), 1, "the seal is still open");
        settle_stages(&tree, &host).await;
        drain(&tree, &fixture.dir, 200);
        assert_eq!(status(&tree, &child), NodeStatus::Closed);
        assert_eq!(status(&tree, &lead), NodeStatus::Completed);
        candidate(&tree, &child);
    });
}

/// An adopt landing on the checkout of an adopter that works in its own
/// copy holds that copy: it is neither sealed, discarded nor reclaimed
/// until the adopt settles.
#[test]
fn an_adopt_landing_in_its_adopters_copy_holds_that_copy() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        let workspace = format!("ws-{child}");
        let landing = |tree: &TreeCoordinator<NativeDatabase>| {
            tree.store
                .update_with(|_, rows| {
                    let intent =
                        VcsStageIntent::new(VcsStageKind::Adopt, &child, RUNNER, json!({}));
                    Ok(rows.record_vcs_stage(&intent).unwrap())
                })
                .unwrap()
        };
        let open = landing(&tree);
        assert_eq!(
            run_child(&fixture, &tree, &child, 1, "one\n", 100),
            NodeStatus::Sealing
        );
        assert_eq!(open_stages(&tree).len(), 1, "no seal opens mid-landing");
        tree.store
            .update_with(|_, rows| {
                rows.remove_hosted_operation(&open);
                Ok(())
            })
            .unwrap();
        drop(tree);
        let (tree, host) = fixture.reopen(host.now.get());
        settle_stages(&tree, &host).await;
        assert_eq!(status(&tree, &child), NodeStatus::Failed);
        candidate(&tree, &child);

        landing(&tree);
        let discard = fixture.call(&tree, "discard", discard(&child));
        assert_eq!(discard["code"], "live_work", "{discard}");
        assert_eq!(rows(&tree, |rows| rows.reclaim_due(&workspace)), None);
    });
}

/// A child that ends in its own copy on a tree with no runner reports at
/// once, its work left in the copy.
#[test]
fn a_seal_with_no_runner_reports_the_child() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        tree.store
            .update_with(|tx, _| {
                // A session's runner never changes, so the row is edited.
                tx.run("UPDATE sessions SET runner_display=NULL", &[])
                    .unwrap();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            run_child(&fixture, &tree, &child, 1, "one\n", 100),
            NodeStatus::Failed
        );
        assert_eq!(failure(&tree, &child).as_deref(), Some("seal_failed"));
        assert!(parent_mail(&tree).iter().any(|body| body.contains(&child)));
        assert_eq!(open_stages(&tree), [] as [String; 0]);
    });
}

/// Deleting a session removes every copy and candidate pin its tree holds
/// on the runner, adopted or not, before the tree lets its lines go.
#[test]
fn deleting_a_session_removes_its_copies_and_pins() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let one = fixture.fork(&tree, "one");
        let two = fixture.fork(&tree, "two");
        settle_stages(&tree, &host).await;
        run_child(&fixture, &tree, &one, 1, "one\n", 100);
        run_child(&fixture, &tree, &two, 2, "two\n", 100);
        settle_stages(&tree, &host).await;
        let first = candidate(&tree, &one);
        fixture.call(&tree, "adopt", adopt(&one));
        settle_stages(&tree, &host).await;
        let paths = [copy(&tree, &one).0, copy(&tree, &two).0];
        assert!(paths.iter().all(|path| path.is_dir()));
        let pinned = pins(&fixture);
        for sealed in [&first, &candidate(&tree, &two)] {
            assert!(
                pinned
                    .iter()
                    .any(|name| name.ends_with(&format!("/candidates/{sealed}"))),
                "{pinned:?}"
            );
        }

        // Home committed the deletion: the first ask opens the teardown.
        host.now.set(300);
        drain(&tree, &fixture.dir, 300);
        assert_eq!(tree.lines_after_close(300).unwrap(), None);
        let mut lines = None;
        for _ in 0..4 {
            settle_stages(&tree, &host).await;
            drain(&tree, &fixture.dir, host.now.get());
            lines = tree.lines_after_close(host.now.get()).unwrap();
            if lines.is_some() {
                break;
            }
        }
        assert!(
            lines.is_some_and(|lines| !lines.is_empty()),
            "{:?}",
            open_stages(&tree)
        );
        assert!(paths.iter().all(|path| !path.exists()), "{paths:?}");
        assert_eq!(pins(&fixture), [] as [String; 0]);
        let effects = fixture.runner.effects();
        for (op, count) in [("unmint", 2), ("unpin", 2)] {
            assert_eq!(
                effects.iter().filter(|effect| *effect == op).count(),
                count,
                "{op}: {effects:?}"
            );
        }
        assert_eq!(
            tree.next_alarm().unwrap(),
            None,
            "teardown must disarm idle workspace reclamation timers"
        );
    });
}

/// A deleted session whose runner never answers again still lets its
/// tree go, after a bounded wait well inside the teardown window.
#[test]
fn deleting_a_session_whose_runner_is_gone_still_finishes() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        run_child(&fixture, &tree, &child, 1, "one\n", 100);
        settle_stages(&tree, &host).await;
        host.now.set(300);
        // The root's wake on its child's result is still queued; the
        // deletion is committed, so the tree's teardown runs regardless.
        drain(&tree, &fixture.dir, 300);
        host.offline.set(true);
        let mut freed = None;
        for _ in 0..10 {
            freed = tree.lines_after_close(host.now.get()).unwrap();
            if freed.is_some() {
                break;
            }
            tree.run_vcs(&host).await.unwrap();
            host.now.set(host.now.get() + 60_000);
        }
        assert!(freed.is_some(), "stages: {:?}", open_stages(&tree));
        assert!(host.now.get() < 300 + 600_000, "bounded by retries");
        assert_eq!(open_stages(&tree), [] as [String; 0]);
        assert!(
            copy(&tree, &child).0.is_dir(),
            "the runner was never reached"
        );
        assert_eq!(fixture.runner.effects(), ["mint", "seal"]);
    });
}

fn followup(agent: &str, refresh: Option<bool>) -> TopologyTool {
    let mut request = mail_to(agent, "carry on");
    request.refresh = refresh;
    TopologyTool::MessageAgent(request)
}

/// The text of `agent`'s followup Start.
fn followup_start(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> String {
    rows(tree, |rows| {
        rows.commands()
            .values()
            .find(|command| {
                command.recipient == agent && command.kind == AgentCommandKind::Followup
            })
            .expect("the followup was started")
            .text
            .clone()
    })
}

fn base(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> String {
    rows(tree, |rows| {
        rows.workspaces()[&format!("ws-{agent}")]
            .base_commit
            .clone()
            .unwrap()
    })
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// A forked child that ended in its copy, sealed and idle. The child left
/// `CHILD.txt` beside an unchanged `SEED.txt`, or `seed` as `SEED.txt`.
async fn idle_child(
    fixture: &Fixture,
    tree: &TreeCoordinator<NativeDatabase>,
    host: &Host,
    name: &str,
    seed: Option<&str>,
) -> (String, PathBuf) {
    let child = fixture.fork(tree, name);
    settle_stages(tree, host).await;
    let (path, _) = copy(tree, &child);
    std::fs::write(path.join("CHILD.txt"), "child\n").unwrap();
    run_child(fixture, tree, &child, 1, seed.unwrap_or("seed\n"), 100);
    settle_stages(tree, host).await;
    (child, path)
}

/// A followup to an idle child in its own live fork first merges the
/// parent's current, uncommitted state into the copy: the parent's file
/// arrives, the child's own work stays uncommitted beside it, the copy's
/// base moves to the parent's state, and the report rides both the
/// parent's receipt and the child's Start.
#[test]
fn a_followup_refreshes_a_live_fork_onto_its_parents_state() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, path) = idle_child(&fixture, &tree, &host, "one", None).await;
        let before = base(&tree, &child);
        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();

        let parked = fixture.call(&tree, "followup", followup(&child, None));
        assert_eq!(parked, json!({"kind": "pending"}));
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "followup", followup(&child, None));
        let result = &receipt["result"];
        assert_eq!(result["disposition"], "started", "{receipt}");
        assert_eq!(result["refresh"]["status"], "refreshed", "{receipt}");
        let after = base(&tree, &child);
        assert_ne!(after, before);
        assert_eq!(result["refresh"]["base"], after.as_str(), "{receipt}");

        assert_eq!(read(&path.join("SEED.txt")), "parent\n");
        assert_eq!(read(&path.join("CHILD.txt")), "child\n");
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&path)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(status.stdout).unwrap(),
            "?? CHILD.txt\n",
            "the parent's state is the new base; the child's work stays uncommitted"
        );
        assert_eq!(read(&fixture.repo.join("SEED.txt")), "parent\n");
        let start = followup_start(&tree, &child);
        assert!(start.contains("carry on"), "{start}");
        assert!(
            start.contains(&format!(
                "Your workspace was refreshed onto the parent's current state (base {}).",
                &after[..12]
            )),
            "{start}"
        );
        assert_eq!(
            fixture
                .runner
                .effects()
                .iter()
                .filter(|effect| *effect == "apply_refresh")
                .count(),
            1
        );
        assert_eq!(open_stages(&tree), Vec::<String>::new());
    });
}

/// Runs `agent`'s pending followup turn on line stream `seq`: `edit` works
/// in its copy, then the turn ends and the copy seals.
async fn run_followup(
    fixture: &Fixture,
    tree: &TreeCoordinator<NativeDatabase>,
    host: &Host,
    agent: &str,
    (seq, n): (i64, u8),
    edit: impl FnOnce(&Path),
) {
    drain(tree, &fixture.dir, 100);
    let command = rows(tree, |rows| {
        rows.commands()
            .values()
            .find(|command| {
                command.recipient == agent
                    && command.kind == AgentCommandKind::Followup
                    && command.unresolved()
            })
            .expect("the followup was started")
            .command_id
            .clone()
    });
    let line = line_object(&line_for_node(ID, agent).unwrap());
    let feed = u64::try_from(seq).unwrap();
    send(
        tree,
        &line,
        seq,
        facts(agent, feed, vec![accepted(&command, turn(n))]),
        100,
    );
    edit(&copy(tree, agent).0);
    let ended = ended(&command, turn(n), FeedTurnOutcome::Refused);
    send(
        tree,
        &line,
        seq + 1,
        facts(agent, feed + 1, vec![ended]),
        100,
    );
    settle_stages(tree, host).await;
}

fn conflict_paths(tree: &TreeCoordinator<NativeDatabase>, agent: &str) -> Vec<String> {
    rows(tree, |rows| {
        rows.workspaces()[&format!("ws-{agent}")]
            .conflict_paths
            .iter()
            .map(|path| path.path.clone())
            .collect()
    })
}

/// The decided design end to end: a parent and child edit the same line,
/// the adopt refuses, and the re-task merges the parent's state into the
/// copy with markers. Work that keeps the markers is refused; once the
/// child resolves them its work lands on the parent's state.
#[test]
fn a_retask_after_a_conflict_lands_the_childs_resolution() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, path) = idle_child(&fixture, &tree, &host, "one", Some("child\n")).await;
        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
        let before = base(&tree, &child);

        fixture.call(&tree, "adopt-1", adopt(&child));
        settle_stages(&tree, &host).await;
        let refused = fixture.call(&tree, "adopt-1", adopt(&child));
        assert_eq!(
            refused["result"]["error"]["code"], "merge_conflict",
            "{refused}"
        );

        fixture.call(&tree, "redo", followup(&child, None));
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "redo", followup(&child, None));
        let refresh = &receipt["result"]["refresh"];
        assert_eq!(refresh["status"], "merged", "{receipt}");
        assert_eq!(refresh["paths"][0]["path"], "SEED.txt", "{receipt}");
        assert_ne!(base(&tree, &child), before);
        assert_eq!(refresh["base"], base(&tree, &child).as_str(), "{receipt}");
        let marked = read(&path.join("SEED.txt"));
        let lines: Vec<&str> = marked.lines().collect();
        assert!(lines[0].starts_with("<<<<<<< "), "{marked}");
        assert_eq!(lines[1..4], ["parent", "=======", "child"], "{marked}");
        assert!(lines[4].starts_with(">>>>>>> "), "{marked}");
        assert_eq!(read(&path.join("CHILD.txt")), "child\n");
        assert_eq!(conflict_paths(&tree, &child), ["SEED.txt"]);
        let start = followup_start(&tree, &child);
        assert!(
            start.contains("conflicts with your work in 1 path(s): SEED.txt"),
            "{start}"
        );
        assert!(
            start.contains("between <<<<<<< and ======= are the parent's"),
            "{start}"
        );

        // The child ends without resolving: its markers are refused.
        run_followup(&fixture, &tree, &host, &child, (3, 2), |_| {}).await;
        fixture.call(&tree, "adopt-2", adopt(&child));
        settle_stages(&tree, &host).await;
        let refused = fixture.call(&tree, "adopt-2", adopt(&child));
        let result = &refused["result"];
        assert_eq!(result["error"]["code"], "merge_conflict", "{refused}");
        assert_eq!(
            result["conflicts"][0]["kind"], "unresolved markers",
            "{refused}"
        );
        let message = result["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("message the child to resolve them"),
            "{message}"
        );
        assert_eq!(seed(&fixture), "parent\n");

        // Re-tasked again on an unchanged parent, the child resolves.
        fixture.call(&tree, "finish", followup(&child, None));
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "finish", followup(&child, None));
        assert!(receipt["result"].get("refresh").is_none(), "{receipt}");
        run_followup(&fixture, &tree, &host, &child, (5, 3), |copy| {
            std::fs::write(copy.join("SEED.txt"), "parent and child\n").unwrap();
        })
        .await;
        fixture.call(&tree, "adopt-3", adopt(&child));
        settle_stages(&tree, &host).await;
        let landed = fixture.call(&tree, "adopt-3", adopt(&child));
        assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
        assert_eq!(seed(&fixture), "parent and child\n");
        assert_eq!(read(&fixture.repo.join("CHILD.txt")), "child\n");
        assert_eq!(conflict_paths(&tree, &child), Vec::<String>::new());
    });
}

/// A child that undoes its work in a later attempt seals nothing, and its
/// earlier candidate, which its copy no longer holds, is not adopted; work
/// it seals again lands.
#[test]
fn an_empty_seal_leaves_nothing_to_adopt() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, _) = idle_child(&fixture, &tree, &host, "one", Some("child\n")).await;
        let first = candidate(&tree, &child);

        fixture.call(&tree, "undo", followup(&child, Some(false)));
        settle_stages(&tree, &host).await;
        fixture.call(&tree, "undo", followup(&child, Some(false)));
        run_followup(&fixture, &tree, &host, &child, (3, 2), |copy| {
            std::fs::write(copy.join("SEED.txt"), "seed\n").unwrap();
            std::fs::remove_file(copy.join("CHILD.txt")).unwrap();
        })
        .await;
        assert!(rows(&tree, |rows| rows
            .attempt(&child)
            .unwrap()
            .candidate_id
            .is_none()));
        assert!(rows(&tree, |rows| rows.candidates().contains_key(&first)));

        let refused = fixture.call(&tree, "adopt-1", adopt(&child));
        assert_eq!(refused["code"], "adopt_not_applicable", "{refused}");
        assert!(
            refused["message"]
                .as_str()
                .unwrap()
                .contains("left no work to adopt"),
            "{refused}"
        );
        settle_stages(&tree, &host).await;
        assert_eq!(seed(&fixture), "seed\n");
        assert!(!fixture.repo.join("CHILD.txt").exists());

        fixture.call(&tree, "redo", followup(&child, Some(false)));
        settle_stages(&tree, &host).await;
        fixture.call(&tree, "redo", followup(&child, Some(false)));
        run_followup(&fixture, &tree, &host, &child, (5, 3), |copy| {
            std::fs::write(copy.join("SEED.txt"), "again\n").unwrap();
        })
        .await;
        fixture.call(&tree, "adopt-2", adopt(&child));
        settle_stages(&tree, &host).await;
        let landed = fixture.call(&tree, "adopt-2", adopt(&child));
        assert_eq!(landed["result"]["outcome"], "adopted", "{landed}");
        assert_eq!(landed["result"]["candidate_id"], "cand-c1-a3", "{landed}");
        assert_eq!(seed(&fixture), "again\n");
        assert!(!fixture.repo.join("CHILD.txt").exists());
    });
}

/// A conflict a text merge cannot hold, here a binary file both sides
/// changed, changes nothing in the copy; the followup still starts,
/// naming the conflicting paths.
#[test]
fn a_binary_conflict_leaves_the_copy_and_reports_its_paths() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.repo)
                .status()
                .unwrap();
            assert!(status.success());
        };
        std::fs::write(fixture.repo.join("BIN.dat"), [0, 1]).unwrap();
        git(&["add", "BIN.dat"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "bin",
        ]);
        let child = fixture.fork(&tree, "one");
        settle_stages(&tree, &host).await;
        let (path, _) = copy(&tree, &child);
        std::fs::write(path.join("BIN.dat"), [0, 3]).unwrap();
        run_child(&fixture, &tree, &child, 1, "seed\n", 100);
        settle_stages(&tree, &host).await;
        let before = base(&tree, &child);
        std::fs::write(fixture.repo.join("BIN.dat"), [0, 2]).unwrap();

        fixture.call(&tree, "followup", followup(&child, None));
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "followup", followup(&child, None));
        let refresh = &receipt["result"]["refresh"];
        assert_eq!(receipt["result"]["disposition"], "started", "{receipt}");
        assert_eq!(refresh["status"], "conflict", "{receipt}");
        assert_eq!(refresh["paths"][0]["path"], "BIN.dat", "{receipt}");
        assert_eq!(refresh["paths"][0]["kind"], "binary", "{receipt}");
        assert_eq!(std::fs::read(path.join("BIN.dat")).unwrap(), [0, 3]);
        assert_eq!(base(&tree, &child), before);
        assert_eq!(conflict_paths(&tree, &child), Vec::<String>::new());
        let start = followup_start(&tree, &child);
        assert!(
            start.contains("merging the parent's current state conflicts in 1 path(s): BIN.dat"),
            "{start}"
        );
        assert!(
            !fixture
                .runner
                .effects()
                .contains(&"apply_refresh".to_owned())
        );
    });
}

/// `refresh=false` sends at once and leaves the copy; an unchanged parent
/// refreshes nothing and reports nothing; `refresh=true` to a child that
/// shares its parent's checkout is refused.
#[test]
fn a_refresh_is_opted_out_unchanged_or_refused_where_it_cannot_apply() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (one, _) = idle_child(&fixture, &tree, &host, "one", None).await;
        let (two, two_path) = idle_child(&fixture, &tree, &host, "two", None).await;

        let unchanged = fixture.call(&tree, "unchanged", followup(&one, Some(true)));
        assert_eq!(unchanged, json!({"kind": "pending"}));
        settle_stages(&tree, &host).await;
        let unchanged = fixture.call(&tree, "unchanged", followup(&one, Some(true)));
        assert_eq!(unchanged["result"]["disposition"], "started", "{unchanged}");
        assert!(unchanged["result"].get("refresh").is_none(), "{unchanged}");
        assert!(!followup_start(&tree, &one).contains("Your workspace"));

        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
        let opted = fixture.call(&tree, "opted", followup(&two, Some(false)));
        assert_eq!(opted["result"]["disposition"], "started", "{opted}");
        assert!(opted["result"].get("refresh").is_none(), "{opted}");
        assert_eq!(open_stages(&tree), Vec::<String>::new());
        assert_eq!(read(&two_path.join("SEED.txt")), "seed\n");

        let shared = fixture.call(
            &tree,
            "shared",
            TopologyTool::SpawnAgent(SpawnAgentRequest::test_named(
                "implement",
                Tier::Mutate,
                "three",
                "share the checkout",
            )),
        );
        let inherited = shared["result"]["agent_id"].as_str().unwrap().to_owned();
        let refused = fixture.call(&tree, "refused", followup(&inherited, Some(true)));
        assert_eq!(refused["code"], "schema_mismatch", "{refused}");
        assert!(
            !fixture
                .runner
                .effects()
                .contains(&"apply_refresh".to_owned())
        );
    });
}

/// A tree reset at each point of the apply step: the successor learns the
/// step by replaying its key, and the runner applies the plan once.
#[test]
fn every_crash_point_of_a_refresh_applies_it_once() {
    for cut in [VcsCut::Recorded, VcsCut::Sent, VcsCut::Answered] {
        local(async move {
            let (fixture, tree) = Fixture::new();
            let host = fixture.host(&tree, 100);
            let (child, path) = idle_child(&fixture, &tree, &host, "one", None).await;
            let before = base(&tree, &child);
            std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
            fixture.call(&tree, "followup", followup(&child, None));
            host.cut.set(Some(cut));
            tree.run_vcs(&host).await.unwrap();
            assert_eq!(host.cut.get(), None, "{cut:?} was reached");
            assert_eq!(open_stages(&tree).len(), 1, "{cut:?}");
            drop(tree);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let (tree, host) = fixture.reopen(200);
            settle_stages(&tree, &host).await;
            let receipt = fixture.call(&tree, "followup", followup(&child, None));
            assert_eq!(
                receipt["result"]["disposition"], "started",
                "{cut:?}: {receipt}"
            );
            let refresh = &receipt["result"]["refresh"];
            assert_eq!(refresh["status"], "refreshed", "{cut:?}: {receipt}");
            assert_eq!(read(&path.join("SEED.txt")), "parent\n", "{cut:?}");
            assert_ne!(base(&tree, &child), before, "{cut:?}");
            assert_eq!(refresh["base"], base(&tree, &child).as_str(), "{cut:?}");
            let applied = fixture
                .runner
                .effects()
                .iter()
                .filter(|effect| *effect == "apply_refresh")
                .count();
            assert_eq!(applied, 1, "{cut:?}");
        });
    }
}

/// A tree reset at each point of a conflict-mode apply, including between
/// its recorded plan and the apply: the copy ends on the planned tree with
/// its markers, applied once, and the paths are recorded.
#[test]
fn every_crash_point_of_a_conflict_refresh_reaches_the_planned_tree() {
    for cut in [VcsCut::Recorded, VcsCut::Sent, VcsCut::Answered] {
        local(async move {
            let (fixture, tree) = Fixture::new();
            let host = fixture.host(&tree, 100);
            let (child, path) = idle_child(&fixture, &tree, &host, "one", Some("child\n")).await;
            std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
            fixture.call(&tree, "followup", followup(&child, None));
            host.cut.set(Some(cut));
            tree.run_vcs(&host).await.unwrap();
            assert_eq!(host.cut.get(), None, "{cut:?} was reached");
            drop(tree);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let (tree, host) = fixture.reopen(200);
            settle_stages(&tree, &host).await;
            let receipt = fixture.call(&tree, "followup", followup(&child, None));
            let refresh = &receipt["result"]["refresh"];
            assert_eq!(refresh["status"], "merged", "{cut:?}: {receipt}");
            assert!(read(&path.join("SEED.txt")).contains("<<<<<<< "), "{cut:?}");
            assert_eq!(conflict_paths(&tree, &child), ["SEED.txt"], "{cut:?}");
            assert_eq!(refresh["base"], base(&tree, &child).as_str(), "{cut:?}");
            let applied = fixture
                .runner
                .effects()
                .iter()
                .filter(|effect| *effect == "apply_refresh")
                .count();
            assert_eq!(applied, 1, "{cut:?}");
        });
    }
}

/// A runner restarted after a refresh step was recorded can no longer tell
/// the tree whether it ran, so the step reruns as a recovery from the
/// copy's exact state. A copy the runner merged before it restarted is
/// finished, not merged twice; a copy it never touched abandons the plan
/// and keeps its old base. The followup starts either way.
#[test]
fn a_restarted_runner_recovers_a_refresh_from_the_copys_state() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, path) = idle_child(&fixture, &tree, &host, "one", None).await;
        let before = base(&tree, &child);
        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
        fixture.call(&tree, "followup", followup(&child, None));
        host.cut.set(Some(VcsCut::Recorded));
        tree.run_vcs(&host).await.unwrap();
        drop(tree);
        fixture.runner.restart();
        let (tree, host) = fixture.reopen(200);
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "followup", followup(&child, None));
        let refresh = &receipt["result"]["refresh"];
        assert_eq!(receipt["result"]["disposition"], "started", "{receipt}");
        assert_eq!(refresh["status"], "skipped", "{receipt}");
        assert_eq!(
            refresh["reason"], "refresh stopped before applying; base unchanged",
            "{receipt}"
        );
        assert_eq!(read(&path.join("SEED.txt")), "seed\n");
        assert_eq!(base(&tree, &child), before);
        assert_eq!(
            fixture
                .runner
                .effects()
                .iter()
                .filter(|e| *e == "apply_refresh")
                .count(),
            1,
            "only the recovery ran"
        );
    });
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, path) = idle_child(&fixture, &tree, &host, "one", None).await;
        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
        fixture.call(&tree, "followup", followup(&child, None));
        host.cut.set(Some(VcsCut::Answered));
        tree.run_vcs(&host).await.unwrap();
        drop(tree);
        fixture.runner.restart();
        let (tree, host) = fixture.reopen(200);
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "followup", followup(&child, None));
        assert_eq!(
            receipt["result"]["refresh"]["status"], "refreshed",
            "{receipt}"
        );
        assert_eq!(read(&path.join("SEED.txt")), "parent\n");
        assert_eq!(read(&path.join("CHILD.txt")), "child\n");
        assert_eq!(
            fixture
                .runner
                .effects()
                .iter()
                .filter(|effect| *effect == "apply_refresh")
                .count(),
            2,
            "the apply, then its recovery"
        );
    });
}

/// A jj copy is not refreshed: the followup reports it skipped and starts
/// on the copy's old base.
#[test]
fn a_jj_copy_reports_its_refresh_skipped() {
    use plakous_test_support::vcs::{jj_available, jj_repo};
    assert!(
        jj_available(),
        "workspace tests need jj (PLAK_TEST_JJ or PATH)"
    );
    local(async {
        let (fixture, tree) = Fixture::over(jj_repo());
        let host = fixture.host(&tree, 100);
        let (child, path) = idle_child(&fixture, &tree, &host, "one", None).await;
        let before = base(&tree, &child);
        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
        fixture.call(&tree, "followup", followup(&child, None));
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "followup", followup(&child, None));
        let refresh = &receipt["result"]["refresh"];
        assert_eq!(receipt["result"]["disposition"], "started", "{receipt}");
        assert_eq!(refresh["status"], "skipped", "{receipt}");
        assert_eq!(
            refresh["reason"], "refresh is not yet available for jj copies",
            "{receipt}"
        );
        assert_eq!(read(&path.join("SEED.txt")), "seed\n");
        assert_eq!(base(&tree, &child), before);
        assert!(
            followup_start(&tree, &child)
                .contains("Your workspace was not refreshed: refresh is not yet available for jj copies; your base is unchanged."),
        );
    });
}

/// An apply that failed without proving it wrote nothing leaves the copy
/// in an unknown state: the followup is refused, nothing is sent, and the
/// copy is kept from reclamation. A later followup prepares again.
#[test]
fn an_unproven_refresh_failure_refuses_the_followup_and_keeps_the_copy() {
    local(async {
        let (fixture, tree) = Fixture::new();
        let host = fixture.host(&tree, 100);
        let (child, path) = idle_child(&fixture, &tree, &host, "one", None).await;
        std::fs::write(fixture.repo.join("SEED.txt"), "parent\n").unwrap();
        fixture.runner.script("apply_refresh", Scripted::Fail);
        fixture.call(&tree, "followup", followup(&child, None));
        settle_stages(&tree, &host).await;
        let refused = fixture.call(&tree, "followup", followup(&child, None));
        assert_eq!(
            refused["result"]["error"]["code"], "workspace_recovery_required",
            "{refused}"
        );
        assert!(refused["result"].get("message_id").is_none(), "{refused}");
        assert_eq!(
            status(&tree, &child),
            NodeStatus::Failed,
            "nothing was sent"
        );
        assert!(rows(&tree, |rows| rows
            .reclaim_due(&format!("ws-{child}"))
            .is_none()));
        assert!(path.is_dir());

        fixture.call(&tree, "again", followup(&child, None));
        settle_stages(&tree, &host).await;
        let receipt = fixture.call(&tree, "again", followup(&child, None));
        assert_eq!(
            receipt["result"]["refresh"]["status"], "refreshed",
            "{receipt}"
        );
        assert_eq!(read(&path.join("SEED.txt")), "parent\n");
    });
}

/// An untyped error from the read-only `check_reclaimable` probe never
/// dispatches removal and leaves the intact copy re-taskable; a failure after
/// `unmint` is dispatched requires recovery and refuses follow-ups.
#[test]
fn an_untyped_reclaim_probe_failure_keeps_copy_usable_while_removal_failure_blocks_followups() {
    for (op, scripted, should_admit) in [
        ("check_reclaimable", Scripted::Refuse, true),
        ("check_reclaimable", Scripted::Garbage, true),
        ("unmint", Scripted::Fail, false),
    ] {
        local(async move {
            let (fixture, tree) = Fixture::new();
            let host = fixture.host(&tree, 100);
            let child = fixture.fork(&tree, "one");
            settle_stages(&tree, &host).await;
            run_child(&fixture, &tree, &child, 1, "one\n", 100);
            settle_stages(&tree, &host).await;
            let (path, _) = copy(&tree, &child);
            let ws = format!("ws-{child}");
            let due = rows(&tree, |rows| rows.reclaim_due(&ws)).unwrap();
            host.now.set(i64::try_from(due).unwrap());
            fixture.runner.script(op, scripted);
            settle_stages(&tree, &host).await;

            assert_eq!(rows(&tree, |rows| rows.reclaim_due(&ws)), None);
            assert_eq!(copy(&tree, &child).1, WorkspaceStatus::Active);
            assert!(path.is_dir());
            if should_admit {
                assert_eq!(fixture.runner.effects(), ["mint", "seal"]);
            }

            let reply = fixture.call(&tree, "followup", followup(&child, Some(false)));
            if should_admit {
                assert!(
                    reply["result"].get("message_id").is_some(),
                    "{op}/{scripted:?} must keep copy re-taskable: {reply}"
                );
            } else {
                assert_eq!(reply["kind"], "refused", "{reply}");
                assert_eq!(
                    reply["code"], "followup_workspace_gone",
                    "{op}/{scripted:?} must block follow-ups: {reply}"
                );
            }
        });
    }
}
