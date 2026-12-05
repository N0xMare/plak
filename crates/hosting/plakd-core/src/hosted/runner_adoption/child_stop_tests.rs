//! Recorded child stops at the lease, tree intent and runner boundaries.
#![allow(clippy::unwrap_used, reason = "offline recorded-stop fixtures")]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use plakous::runner::ClientWindows;
use plakous::runner::protocol::{
    Bind, Hello, HostFrame, LineOwner as WireOwner, RunnerFrame, VersionTriple, frame,
};
use plakous::sessions::{CreateSessionOutcome, CreateSessionRequest, SessionLocator};
use plakous_host_protocol::topology::AttemptScopedRequest;
use plakous_offline_crash_harness::{BoundaryController, protocol::CrashBoundary, runtime_binding};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::oneshot;

use super::*;
use crate::hosted::agent::ProductStateRoots;
use crate::hosted::agent_tree::{InterruptCause, ProductAgentTree};
use crate::orchestration::protocol::SpawnAgentRequest;

type ContentionWatch = BTreeMap<LineId, oneshot::Sender<()>>;
static CONTENTION: LazyLock<Mutex<ContentionWatch>> = LazyLock::new(Mutex::default);

pub(crate) fn watch_contention(line: LineId) -> oneshot::Receiver<()> {
    let (seen, waiting) = oneshot::channel();
    assert!(CONTENTION.lock().unwrap().insert(line, seen).is_none());
    waiting
}

pub(super) fn child_stop_contended(line: LineId) {
    if let Some(seen) = CONTENTION.lock().unwrap().remove(&line) {
        let _ = seen.send(());
    }
}

#[derive(Default)]
pub(crate) struct StopTraffic {
    pub(crate) transfers: Vec<WireOwner>,
    pub(crate) stops: Vec<WireOwner>,
}

// A peer that records actual wire dispatches without owning processes.
pub(crate) async fn stop_runner() -> (RunnerClient, Arc<Mutex<StopTraffic>>) {
    let (host, mut runner) = tokio::io::duplex(65536);
    let traffic = Arc::new(Mutex::new(StopTraffic::default()));
    let recorded = traffic.clone();
    let version = VersionTriple::current("child-stop", "test");
    let hello = Hello {
        version: version.clone(),
        binary_id: None,
        runner_id: "child-stop".into(),
        instance: "runner".into(),
        boot_id: "boot".into(),
        machine_id: None,
        descriptor: serde_json::Value::Null,
        capabilities: Vec::new(),
        path: None,
        home: None,
        job_bound: 1,
    };
    tokio::spawn(async move {
        runner
            .write_all(&frame::encode(&RunnerFrame::Hello(hello)).unwrap())
            .await
            .unwrap();
        while let Ok(size) = runner.read_u32().await {
            let mut body = vec![0; size as usize];
            runner.read_exact(&mut body).await.unwrap();
            let answer = match frame::decode::<HostFrame>(&body).unwrap() {
                HostFrame::Bind(_) | HostFrame::Ack { .. } => continue,
                HostFrame::Ping { nonce } => RunnerFrame::Pong { nonce },
                HostFrame::TransferOwner(transfer) => {
                    recorded.lock().unwrap().transfers.push(transfer.to);
                    RunnerFrame::TransferAccepted {
                        control_id: transfer.control_id,
                        owner_lease_ms: 300_000,
                        stopped: Vec::new(),
                        unpromoted: Vec::new(),
                    }
                }
                HostFrame::Request(call) => {
                    assert_eq!(call.operation.verb, RunnerVerb::JobsStop.as_str());
                    assert_eq!(call.operation.payload["reason"], "user");
                    recorded.lock().unwrap().stops.push(call.owner.unwrap());
                    RunnerFrame::Result {
                        request_id: call.request_id,
                        payload: serde_json::json!({}),
                    }
                }
                HostFrame::Lines { request_id } => RunnerFrame::Lines {
                    request_id,
                    lines: Vec::new(),
                },
                other => panic!("unexpected runner traffic: {other:?}"),
            };
            if runner
                .write_all(&frame::encode(&answer).unwrap())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let (client, _) = RunnerClient::connect(
        host,
        Bind {
            host_id: "home".into(),
            host_instance: "instance".into(),
            version,
            inspect: false,
        },
        ClientWindows::default(),
    )
    .await
    .unwrap();
    (client, traffic)
}

pub(crate) async fn create_line(
    sessions: &AgentSessions,
    workspace: &Path,
    source: Option<SessionLocator>,
) -> (LineId, SessionLocator) {
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("stop-evidence.jsonl"),
    )
    .unwrap();
    let request = CreateSessionRequest::new(
        SessionOperationId::new(if source.is_some() {
            "stop:carry"
        } else {
            "stop:create"
        })
        .unwrap(),
        runtime_binding(workspace, controller).unwrap(),
    );
    let request = if let Some(source) = source {
        request.continuing_line(source)
    } else {
        request
    };
    let CreateSessionOutcome::Created { session, .. } = sessions.create(request).await.unwrap()
    else {
        panic!("the runtime did not create the requested head")
    };
    let line = session.line();
    (line, session.release().await.unwrap())
}

pub(crate) fn active_child_tree(
    tree_id: &str,
    workspace: &Path,
    locator: SessionLocator,
) -> (ProductAgentTree, String) {
    let mut tree =
        crate::hosted::topology_runtime::test_support::bootstrap(tree_id, workspace.into());
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    tree.bind_session_locator(&child, locator.to_string())
        .unwrap();
    tree.set_active_turn(&child, true).unwrap();
    (tree, child)
}

struct ChildStop {
    workspace: tempfile::TempDir,
    roots: ProductStateRoots,
    sessions: Arc<AgentSessions>,
    client: RunnerClient,
    traffic: Arc<Mutex<StopTraffic>>,
    line: LineId,
    locator: SessionLocator,
}

impl ChildStop {
    async fn new() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let (client, traffic) = stop_runner().await;
        let roots = ProductStateRoots::with_doubles(
            workspace.path().into(),
            workspace.path().join("state"),
        )
        .with_runner_client(client.clone());
        let sessions = roots.runtime_sessions().unwrap();
        let (line, locator) = create_line(&sessions, workspace.path(), None).await;
        Self {
            workspace,
            roots,
            sessions,
            client,
            traffic,
            line,
            locator,
        }
    }

    async fn hold(&self) -> LeaseOnlyHead {
        self.sessions
            .open_lease_only(
                &SessionOperationId::new("stop:held-child").unwrap(),
                self.line,
            )
            .await
            .unwrap()
    }

    async fn carry(&self) {
        let (line, successor) =
            create_line(&self.sessions, self.workspace.path(), Some(self.locator)).await;
        assert_eq!(line, self.line);
        assert_ne!(successor.session_id(), self.locator.session_id());
    }

    fn record(&self, tree_id: &str) -> (ProductAgentTree, String) {
        let (mut tree, child) = active_child_tree(tree_id, self.workspace.path(), self.locator);
        tree.interrupt_running_descendants_for(InterruptCause::Stopped)
            .unwrap();
        assert_eq!(tree.recorded_process_stops().len(), 1);
        self.publish(&mut tree);
        (tree, child)
    }

    fn publish(&self, tree: &mut ProductAgentTree) {
        let revision = self
            .roots
            .tree_store()
            .unwrap()
            .save_in_custody(tree)
            .unwrap();
        tree.acknowledge_revision(revision);
    }

    fn assert_no_dispatch(&self) {
        let traffic = self.traffic.lock().unwrap();
        assert!(
            traffic.transfers.is_empty(),
            "stale stop transferred the runner line"
        );
        assert!(traffic.stops.is_empty(), "stale stop dispatched JobsStop");
    }
}

impl Drop for ChildStop {
    fn drop(&mut self) {
        self.client.disconnect();
    }
}

#[tokio::test]
async fn child_stop_rejects_a_different_generation_of_the_same_head() {
    let case = ChildStop::new().await;
    let expected = case.sessions.line_head(case.line).await.unwrap();
    assert!(matches_stop_head(
        expected,
        case.locator,
        expected.generation()
    ));
    assert!(!matches_stop_head(
        expected,
        case.locator,
        expected.generation() + 1
    ));
}

#[tokio::test]
async fn child_stop_does_not_follow_a_carry_during_the_wait() {
    let case = ChildStop::new().await;
    let expected = case.sessions.line_head(case.line).await.unwrap();
    let child = case.hold().await;
    let waiting = watch_contention(case.line);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stop = std::pin::pin!(finish_child_recorded_stop(
        &case.client,
        &case.roots,
        expected,
        "stop:stale",
        deadline,
        || Ok(true)
    ));
    tokio::select! {
        outcome = &mut stop => panic!("stop ended before release: {outcome:?}"),
        seen = waiting => seen.unwrap(),
    }
    // Carry needs the source lease. Keep the stop future unpolled until
    // the child releases and the successor has taken and released it.
    child.release().await.unwrap();
    case.carry().await;
    assert!(stop.await.unwrap().is_none());
    case.assert_no_dispatch();
}

#[tokio::test]
async fn child_stop_does_not_dispatch_a_withdrawn_intent() {
    let case = ChildStop::new().await;
    let tree_id = "withdrawn-stop";
    let (mut tree, agent_id) = case.record(tree_id);
    let child = case.hold().await;
    let waiting = watch_contention(case.line);
    let mut stop = std::pin::pin!(case.roots.finish_child_process_stops(tree_id));
    tokio::select! {
        outcome = &mut stop => panic!("stop ended before release: {outcome:?}"),
        seen = waiting => seen.unwrap(),
    }
    tree.close_agent(
        "root",
        &AttemptScopedRequest {
            agent_id,
            expected_attempt_id: None,
        },
        None,
    )
    .unwrap();
    assert_eq!(tree.recorded_process_stops(), [] as [(String, String); 0]);
    case.publish(&mut tree);
    child.release().await.unwrap();
    stop.await.unwrap();
    case.assert_no_dispatch();
}

#[tokio::test]
async fn child_stop_skips_a_locator_already_superseded_before_waiting() {
    let case = ChildStop::new().await;
    let tree_id = "superseded-stop";
    let (_tree, _child) = case.record(tree_id);
    case.carry().await;
    case.roots
        .finish_child_process_stops(tree_id)
        .await
        .unwrap();
    case.assert_no_dispatch();
}

#[tokio::test]
async fn child_stop_skips_a_head_moved_inside_lease_acquisition() {
    let case = ChildStop::new().await;
    let expected = case.sessions.line_head(case.line).await.unwrap();
    let child = case.hold().await;
    let waiting = watch_contention(case.line);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stop = std::pin::pin!(finish_child_recorded_stop(
        &case.client,
        &case.roots,
        expected,
        "stop:moved",
        deadline,
        || Ok(true)
    ));
    tokio::select! {
        outcome = &mut stop => panic!("stop ended before release: {outcome:?}"),
        seen = waiting => seen.unwrap(),
    }
    // Make the store's pre-acquire head read and its post-acquire proof
    // disagree deterministically. A normal carry is serialized by that lease.
    let db = rusqlite::Connection::open(case.roots.runtime_database()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER move_stop_head AFTER UPDATE OF active_owner ON branches
        WHEN NEW.active_owner IS NOT NULL BEGIN
          UPDATE lines SET generation = X'0000000000000002' WHERE line_id = NEW.line_id;
        END;",
    )
    .unwrap();
    child.release().await.unwrap();
    assert!(stop.await.unwrap().is_none());
    assert_ne!(
        case.sessions
            .line_head(case.line)
            .await
            .unwrap()
            .generation(),
        expected.generation()
    );
    case.assert_no_dispatch();
}
