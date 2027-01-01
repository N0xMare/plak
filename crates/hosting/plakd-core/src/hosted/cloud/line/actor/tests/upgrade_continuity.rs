//! End-to-end offline tests for quiescent session upgrade continuity across
//! `TreeCoordinator`, `LineActor`, and real SQLite `AgentSessions` stores.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use plakd_wire_types::notice_remedy::NoticeRemedy;
use plakd_wire_types::views::transcript::{NoticeScope, NoticeTone, TranscriptRow};
use plakous::agent::{AgentBuilder, ResolvedHarnessPlan};
use plakous::construction::AgentBuilderSessionExt;
use plakous::sessions::{AgentSessions, AgentSessionsError, SessionBackend, SessionOperationId};
use plakous_offline_crash_harness::protocol::CrashBoundary;
use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
use plakous_offline_crash_harness::{
    BoundaryController, scripted_agent_builder_with_extensions_for_account,
};
use serde_json::json;

use crate::hosted::cloud::line::actor::{
    ConfigureFailure, HostError, LineActor, LineCut, LineHost, LocalFuture, SeedFailure, SetupTimes,
};
use crate::hosted::cloud::line::link::RunnerTools;
use crate::hosted::cloud::line::ops::{self, SeededLineStore};
use crate::hosted::cloud::line::{self, LineBinding, Phase, QueueEdit};
use crate::hosted::cloud::runner::RunnerRoute;
use crate::hosted::cloud::sql::{Database as _, NativeDatabase};
use crate::hosted::cloud::tree::{
    CreateTree, HistorySeed, LineDeltas, TopologyTool, TreeCoordinator, TreeProfile, TreeRequest,
};
use crate::hosted::cloud::{Delivery, Envelope, Expectations, Settlement, Stream};
use crate::hosted::product::line_object;
use crate::hosted::sessions::RunnerDisplay;
use crate::hosted::sessions::projector::{Submission, SubmissionKind};
use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};
use crate::orchestration::protocol::{
    NodeStatus, SpawnAgentRequest, SpawnWorkspace, TemplateName, Tier, TopologyErrorCode,
};
use crate::orchestration::tree::NodeLineId;
use crate::orchestration::tree::hosted::line_for_node;

const HOME_ID: &str = "00000000-0000-4000-8000-000000000050";
const TREE_ID: &str = "00000000-0000-4000-8000-000000000051";
const ACCOUNT: &str = "claude/root";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Build {
    /// Prior build: freezes an extra `legacy_amp_tool` in the harness plan.
    V1,
    /// Updated build: `legacy_amp_tool` removed -> `IncompatibleBuild`
    /// (`reconstruction: harness plan`) when reopening a V1 line.
    V2,
}

/// No-op legacy tool present only in Build V1.
struct LegacyTool;

impl plakous::tools::ToolExecutor for LegacyTool {
    fn execute(
        self: Arc<Self>,
        _: plakous::tools::ToolInvocation,
        _: plakous::tools::ToolContext,
    ) -> plakous::tools::ToolFuture {
        Box::pin(async { plakous::tools::ToolOutcome::success_text("legacy") })
    }
}

/// Mutating tool that increments a shared counter and ends with an unknown
/// outcome, leaving the runtime checkpoint in `RuntimeLifecycle::Working`.
struct UnknownMutating {
    calls: Arc<AtomicUsize>,
}

impl plakous::tools::ToolExecutor for UnknownMutating {
    fn execute(
        self: Arc<Self>,
        _: plakous::tools::ToolInvocation,
        _: plakous::tools::ToolContext,
    ) -> plakous::tools::ToolFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            plakous::tools::ToolOutcome::outcome_unknown_text("the runner cannot tell")
        })
    }
}

struct SharedRig {
    dir: PathBuf,
    workspace: PathBuf,
    now: Cell<i64>,
    build: Cell<Build>,
    script: RefCell<Arc<ScriptPlan>>,
    cursor: Arc<AtomicU64>,
    mutating_calls: Arc<AtomicUsize>,
    tree: RefCell<TreeCoordinator<NativeDatabase>>,
    lines: RefCell<BTreeMap<String, Rc<LineActor<RigHost>>>>,
    plan_v1: ResolvedHarnessPlan,
    plan_v2: ResolvedHarnessPlan,
    /// Optional hook to simulate a failing Build V2 replacement line.
    fail_v2_configure: Cell<bool>,
    /// Optional hook to fail `LineHost::deliver` from seeded replacement lines
    /// so we can test the pre-genesis ownership fence and move timeout.
    block_seeded_deliver: Cell<bool>,
    /// Optional hook to return an `AgentBuilder` bound to a different
    /// underlying provider account on Build V2 (same alias, rebound account).
    rebound_v2_account: Cell<bool>,
    /// Recorded `delete_command_images` calls for verifying staged-image cleanup.
    released_images: RefCell<Vec<String>>,
}

struct RigHost {
    line_key: String,
    db: NativeDatabase,
    rig: Rc<SharedRig>,
}

struct DiskSeedStore {
    path: PathBuf,
}

impl SeededLineStore for DiskSeedStore {
    fn open_seeded(&self, recorded_digest: &str) -> Result<AgentSessions, AgentSessionsError> {
        let backend = SessionBackend::open_seeded_hosted_sqlite(&self.path, recorded_digest)?;
        AgentSessions::new(backend)
    }
}

impl SharedRig {
    async fn new(steps: serde_json::Value) -> (tempfile::TempDir, Rc<Self>) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let script: Arc<ScriptPlan> = Arc::new(
            serde_json::from_value(json!({
                "version": SCRIPT_VERSION,
                "steps": steps,
            }))
            .unwrap(),
        );
        let cursor = Arc::new(AtomicU64::new(1));
        let mutating_calls = Arc::new(AtomicUsize::new(0));
        let plan_v1 = compile_plan(
            &dir,
            &workspace,
            Build::V1,
            &script,
            &cursor,
            &mutating_calls,
        )
        .await;
        let plan_v2 = compile_plan(
            &dir,
            &workspace,
            Build::V2,
            &script,
            &cursor,
            &mutating_calls,
        )
        .await;
        let tree = open_tree(&dir, 1_000);
        let rig = Rc::new(Self {
            dir,
            workspace,
            now: Cell::new(1_000),
            build: Cell::new(Build::V1),
            script: RefCell::new(script),
            cursor,
            mutating_calls,
            tree: RefCell::new(tree),
            lines: RefCell::new(BTreeMap::new()),
            plan_v1,
            plan_v2,
            fail_v2_configure: Cell::new(false),
            block_seeded_deliver: Cell::new(false),
            rebound_v2_account: Cell::new(false),
            released_images: RefCell::new(Vec::new()),
        });
        rig.create_tree();
        (tmp, rig)
    }

    fn bump_now(&self, delta: i64) -> i64 {
        let next = self.now.get() + delta;
        self.now.set(next);
        next
    }

    fn builder(&self) -> AgentBuilder {
        let build = self.build.get();
        let plan = match build {
            Build::V1 => self.plan_v1.clone(),
            Build::V2 => self.plan_v2.clone(),
        };
        build_agent(
            &self.workspace,
            build,
            &self.script.borrow(),
            &self.cursor,
            &self.mutating_calls,
        )
        .harness_plan(plan)
    }

    fn builder_for_account(&self, account: &[u8]) -> AgentBuilder {
        let build = self.build.get();
        build_agent_for_account(
            &self.workspace,
            build,
            &self.script.borrow(),
            &self.cursor,
            &self.mutating_calls,
            account,
        )
    }

    fn create_tree(&self) {
        let mut roster = RosterInput::test_working_set("fixture-tuple");
        roster.root.account = ACCOUNT.to_owned();
        let epoch = OrchestrationSnapshot::freeze(roster);
        let create = CreateTree {
            home_id: HOME_ID.to_owned(),
            tree_id: TREE_ID.to_owned(),
            session_id: TREE_ID.to_owned(),
            settings_revision: 1,
            profile: TreeProfile {
                name: Some("default".to_owned()),
                epoch,
                composition: plakd_wire_types::CompositionSelection::default(),
            },
            runner: RunnerDisplay {
                name: "fixture".to_owned(),
                runner_id: "fixture-runner".to_owned(),
                workspace_root: self.workspace.clone(),
                workspace_cwd: self.workspace.clone(),
            },
            seed: None,
            imported_rows: Vec::new(),
            clone: None,
        };
        let env = Envelope {
            proto: 1,
            stream: Stream {
                src: "home".to_owned(),
                dst: format!("tree:{TREE_ID}"),
            },
            seq: 1,
            msg_id: "create-tree".to_owned(),
            expect: Expectations::default(),
            body: serde_json::to_value(TreeRequest::CreateTree(Box::new(create))).unwrap(),
        };
        let reply = self
            .tree
            .borrow()
            .deliver(&env.stream, std::slice::from_ref(&env), 0, self.now.get())
            .unwrap();
        assert!(matches!(reply.first(), Some(Delivery::Receipt(_))));
    }

    fn line_dir(&self, line_key: &str) -> PathBuf {
        let id = line_key.strip_prefix("line:").unwrap_or(line_key);
        let path = self.dir.join("lines").join(id);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn line_actor(self: &Rc<Self>, line_key: &str) -> Rc<LineActor<RigHost>> {
        if let Some(existing) = self.lines.borrow().get(line_key).cloned() {
            return existing;
        }
        let dir = self.line_dir(line_key);
        let db = open_line_db(&dir);
        let object = db
            .transaction(|tx| line::admit(tx, line_key.to_owned(), self.now.get()))
            .unwrap();
        let sessions = AgentSessions::new(
            SessionBackend::open_hosted_sqlite(dir.join("session.sqlite3")).unwrap(),
        )
        .unwrap();
        let host = RigHost {
            line_key: line_key.to_owned(),
            db,
            rig: Rc::clone(self),
        };
        let actor = Rc::new(LineActor::new(host, object, sessions));
        self.lines
            .borrow_mut()
            .insert(line_key.to_owned(), Rc::clone(&actor));
        actor
    }

    /// Simulates an object eviction / cold restart of all lines and the tree.
    async fn cold_restart(&self) {
        let actors: Vec<_> = std::mem::take(&mut *self.lines.borrow_mut())
            .into_values()
            .collect();
        for actor in actors {
            actor.drop_session().await;
        }
        let now = self.bump_now(1_000);
        *self.tree.borrow_mut() = open_tree(&self.dir, now);
    }

    /// Delivers a Home request to the Tree and returns the receipt settlement.
    fn home_send(&self, seq: i64, msg_id: &str, request: TreeRequest) -> Settlement {
        let env = Envelope {
            proto: 1,
            stream: Stream {
                src: "home".to_owned(),
                dst: format!("tree:{TREE_ID}"),
            },
            seq,
            msg_id: msg_id.to_owned(),
            expect: Expectations::default(),
            body: serde_json::to_value(request).unwrap(),
        };
        let now = self.bump_now(10);
        let stream = env.stream.clone();
        let replies = self.tree.borrow().deliver(&stream, &[env], 0, now).unwrap();
        match replies.into_iter().next().unwrap() {
            Delivery::Receipt(receipt) => receipt.settlement,
            other => panic!("unexpected delivery reply: {other:?}"),
        }
    }

    fn submit_prompt(&self, seq: i64, command_id: &str, text: &str) -> Settlement {
        self.submit(seq, command_id, text, None)
    }

    fn submit_followup(&self, seq: i64, command_id: &str, text: &str) -> Settlement {
        self.submit(seq, command_id, text, Some("queue".to_owned()))
    }

    fn submit(
        &self,
        seq: i64,
        command_id: &str,
        text: &str,
        target_turn_id: Option<String>,
    ) -> Settlement {
        let submitted_at_ms = self.now.get().max(0).unsigned_abs();
        self.home_send(
            seq,
            command_id,
            TreeRequest::Submit {
                submission: Submission {
                    command_id: command_id.to_owned(),
                    kind: SubmissionKind::RootStart,
                    queue_item_id: command_id.to_owned(),
                    queue_item_revision: 1,
                    target_turn_id,
                    canonical_command: text.to_owned(),
                    submitted_at_ms,
                },
            },
        )
    }

    /// Pumps Tree outbox -> Line receive -> Line drive/flush -> Tree deliver
    /// until no pending outbox messages or unsettled lines remain.
    async fn pump(self: &Rc<Self>) {
        for _ in 0..48 {
            let mut progressed = false;
            let now = self.bump_now(100);
            let due = self.tree.borrow().alarm(now).unwrap();
            for delivery in due {
                progressed = true;
                let line = self.line_actor(&delivery.envelope.stream.dst);
                let reply = line.receive(&delivery.envelope, delivery.ack).unwrap();
                if let Delivery::Receipt(receipt) = reply {
                    self.tree.borrow().acknowledge(&receipt, now).unwrap();
                }
            }
            let keys: Vec<String> = self.lines.borrow().keys().cloned().collect();
            for key in keys {
                let actor = self.line_actor(&key);
                let had_work = actor.state().unwrap().is_some_and(|s| s.unsettled());
                actor.drive().await;
                actor.flush().await;
                if had_work {
                    progressed = true;
                }
            }
            let next = self.tree.borrow().next_alarm().unwrap();
            if !progressed && next.is_none_or(|at| at > self.now.get() + 500) {
                break;
            }
        }
    }

    fn root_line_id(&self) -> NodeLineId {
        let frame = self.tree.borrow().attach(TREE_ID, None).unwrap().unwrap();
        frame.roster[0].line_id.clone().unwrap()
    }

    fn root_status(&self) -> NodeStatus {
        let frame = self.tree.borrow().attach(TREE_ID, None).unwrap().unwrap();
        frame.roster[0].status
    }

    fn transcript(&self) -> Vec<TranscriptRow> {
        self.tree
            .borrow()
            .attach(TREE_ID, None)
            .unwrap()
            .unwrap()
            .transcript
    }

    fn roster_ids(&self) -> Vec<String> {
        self.tree
            .borrow()
            .attach(TREE_ID, None)
            .unwrap()
            .unwrap()
            .roster
            .into_iter()
            .map(|n| n.agent_id)
            .collect()
    }

    fn directory_closed_lines(&self) -> Vec<String> {
        self.tree
            .borrow()
            .directory()
            .unwrap()
            .unwrap()
            .closed_lines
    }
}

impl LineHost for RigHost {
    type Database = NativeDatabase;

    fn database(&self) -> &NativeDatabase {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        self.rig.now.get()
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
        _: RunnerTools,
        existing_line: bool,
        _: &'a SetupTimes,
    ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
        if self.rig.build.get() == Build::V2 && self.rig.fail_v2_configure.get() && !existing_line {
            return Box::pin(async {
                Err(ConfigureFailure::Refused(
                    "replacement configure refused".to_owned(),
                ))
            });
        }
        let builder = if self.rig.build.get() == Build::V2 && self.rig.rebound_v2_account.get() {
            self.rig.builder_for_account(b"rebound-other-account")
        } else {
            self.rig.builder()
        };
        Box::pin(async move { Ok(builder) })
    }

    fn runner(&self, _: &str) -> Option<RunnerRoute> {
        None
    }

    fn seed<'a>(
        &'a self,
        seed: &'a HistorySeed,
        operation: &'a str,
        builder: AgentBuilder,
    ) -> LocalFuture<'a, Result<(AgentSessions, plakous::sessions::OpenedSession), SeedFailure>>
    {
        let rig = Rc::clone(&self.rig);
        let dest_line_key = self.line_key.clone();
        Box::pin(async move {
            let source_key = line_object(&seed.source_line);
            let source = rig.line_actor(&source_key);
            let reply = ops::export_history(&source, &seed.source_head)
                .await
                .map_err(|error| SeedFailure::Transient(error))?;
            // Release the destination line's exclusive session store lock before
            // opening the seeded SQLite store on the same path, matching native host.
            let dest = rig.line_actor(&dest_line_key);
            let placeholder = SessionBackend::memory()
                .and_then(AgentSessions::new)
                .map_err(|error| SeedFailure::Transient(error.to_string().into()))?;
            dest.replace_sessions(placeholder);
            let store = DiskSeedStore {
                path: rig.line_dir(&dest_line_key).join("session.sqlite3"),
            };
            ops::seed_line(&reply, seed, operation, builder, &store).await
        })
    }

    fn deliver<'a>(
        &'a self,
        _: &'a str,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, Result<Vec<Delivery>, HostError>> {
        let rig = Rc::clone(&self.rig);
        let line_key = self.line_key.clone();
        let batch = batch.to_vec();
        Box::pin(async move {
            let is_seeded = rig
                .line_actor(&line_key)
                .state()
                .ok()
                .flatten()
                .is_some_and(|s| s.seed.is_some());
            if is_seeded && rig.block_seeded_deliver.get() {
                return Err("simulated genesis delivery outage".into());
            }
            let Some(first) = batch.first() else {
                return Ok(Vec::new());
            };
            let now = rig.bump_now(10);
            let replies = rig
                .tree
                .borrow()
                .deliver(&first.stream, &batch, ack, now)
                .map_err(|error| Box::new(error) as HostError)?;
            Ok(replies)
        })
    }

    fn live(&self, _: &LineDeltas) {}
    fn alarm(&self, _: Option<i64>) {}
    fn report(&self, _: &str) {}
    fn cut(&self, _: LineCut) -> LocalFuture<'_, ()> {
        Box::pin(async {})
    }
    fn wake_flush(&self) {}
    fn delivery_failed(&self) -> u32 {
        0
    }
    fn delivery_settled(&self) {}
    fn delete_command_images<'a>(
        &'a self,
        command_id: &'a str,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        self.rig
            .released_images
            .borrow_mut()
            .push(command_id.to_owned());
        Box::pin(async { Ok(()) })
    }
}

fn open_tree(dir: &Path, now: i64) -> TreeCoordinator<NativeDatabase> {
    let conn = rusqlite::Connection::open(dir.join("tree.sqlite")).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    let tree =
        TreeCoordinator::open(TREE_ID.to_owned(), NativeDatabase::hosted(conn), now).unwrap();
    tree.pair_machines(Some(BTreeMap::from([(
        "fixture".to_owned(),
        "fixture-runner".to_owned(),
    )])));
    tree
}

fn open_line_db(dir: &Path) -> NativeDatabase {
    let conn = rusqlite::Connection::open(dir.join("line.sqlite")).unwrap();
    NativeDatabase::hosted(conn)
}

fn build_agent(
    workspace: &Path,
    build: Build,
    script: &Arc<ScriptPlan>,
    cursor: &Arc<AtomicU64>,
    mutating_calls: &Arc<AtomicUsize>,
) -> AgentBuilder {
    build_agent_for_account(
        workspace,
        build,
        script,
        cursor,
        mutating_calls,
        b"offline-loopback-account",
    )
}

fn build_agent_for_account(
    workspace: &Path,
    build: Build,
    script: &Arc<ScriptPlan>,
    cursor: &Arc<AtomicU64>,
    mutating_calls: &Arc<AtomicUsize>,
    account: &[u8],
) -> AgentBuilder {
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("evidence.jsonl"),
    )
    .unwrap();
    let mut extensions = vec![
        line::construct::actor_registration(
            "test",
            "unknown_mutating",
            "Mutating tool whose outcome is unknown.".to_owned(),
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
            plakous::model::ToolEffect::Mutating,
            Arc::new(UnknownMutating {
                calls: Arc::clone(mutating_calls),
            }),
        )
        .unwrap(),
    ];
    if build == Build::V1 {
        extensions.push(
            line::construct::actor_registration(
                "test",
                "z_legacy_amp_tool",
                "Legacy tool removed in Build V2.".to_owned(),
                json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
                plakous::model::ToolEffect::ReadOnly,
                Arc::new(LegacyTool),
            )
            .unwrap(),
        );
    }
    scripted_agent_builder_with_extensions_for_account(
        workspace,
        controller,
        Arc::clone(script),
        Arc::clone(cursor),
        extensions,
        account,
    )
    .unwrap()
}

async fn compile_plan(
    dir: &Path,
    workspace: &Path,
    build: Build,
    script: &Arc<ScriptPlan>,
    cursor: &Arc<AtomicU64>,
    mutating_calls: &Arc<AtomicUsize>,
) -> ResolvedHarnessPlan {
    let sessions = AgentSessions::new(
        SessionBackend::open_hosted_sqlite(dir.join(format!("plan-{build:?}.sqlite3"))).unwrap(),
    )
    .unwrap();
    let op = SessionOperationId::new(format!("compile-plan-{build:?}")).unwrap();
    let outcome = build_agent(workspace, build, script, cursor, mutating_calls)
        .create_session(&sessions, op)
        .await
        .unwrap();
    let plakous::sessions::CreateSessionOutcome::Created { session, .. } = outcome else {
        panic!("expected Created session while compiling harness plan");
    };
    let plan = session.agent().harness_plan().clone();
    session.release().await.unwrap();
    plan
}

/// (a) Idle quiescent session whose frozen tool surface disagrees with the
/// current build transparently re-seeds in place on the SAME session ID,
/// preserves full prior conversation history (Turn 2 sees Turn 1's context),
/// posts one quiet info notice, and completes with zero error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiescent_incompatible_root_line_transparently_reseeds_in_place_preserving_history() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": "history_report"}
    ]))
    .await;
    rig.pump().await;
    let initial_line = rig.root_line_id();

    // Turn 1 settles cleanly on Build V1 with a secret marker in history.
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "remember-zebra-42"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;
    assert_eq!(rig.root_status(), NodeStatus::Running);
    assert!(
        rig.transcript()
            .contains(&TranscriptRow::assistant("Ack turn 1."))
    );

    // Cold restart onto Build V2 (where `legacy_amp_tool` was removed from the
    // harness plan — exact equivalent of `strip-amp`).
    rig.build.set(Build::V2);
    rig.cold_restart().await;

    // Send Turn 2 on the SAME session ID!
    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "what was the marker?"),
        Settlement::Applied(json!("cmd-2"))
    );
    rig.pump().await;

    let continued_line = rig.root_line_id();
    assert_ne!(
        continued_line, initial_line,
        "root must seamlessly move to a fresh seeded line"
    );
    assert_eq!(rig.root_status(), NodeStatus::Running);
    assert!(
        rig.directory_closed_lines()
            .contains(&line_object(&initial_line)),
        "old line must be retired and reported in closed_lines"
    );
    assert_eq!(
        rig.line_actor(&line_object(&initial_line))
            .state()
            .unwrap()
            .unwrap()
            .phase,
        Phase::Closed
    );

    let transcript = rig.transcript();
    let info_notices: Vec<_> = transcript
        .iter()
        .filter_map(|row| match row {
            TranscriptRow::Notice(notice)
                if notice.tone == NoticeTone::Info
                    && notice.scope == NoticeScope::Session
                    && notice.text == "plakd: continued session on updated build" =>
            {
                Some(notice)
            }
            _ => None,
        })
        .collect();
    assert_eq!(info_notices.len(), 1, "{transcript:?}");

    let errors: Vec<_> = transcript
        .iter()
        .filter(|row| matches!(row, TranscriptRow::Notice(n) if n.tone == NoticeTone::Error))
        .collect();
    assert!(errors.is_empty(), "expected zero error rows: {errors:?}");

    // Turn 2's `history_report` echoes the actual conversation sent to the model.
    let history_reply = transcript
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("Turn 2 assistant reply");
    assert!(
        history_reply.contains("remember-zebra-42"),
        "re-seeded line must preserve prior conversation history, got: {history_reply}"
    );
    assert!(
        history_reply.contains("what was the marker?"),
        "Turn 2 prompt must be present, got: {history_reply}"
    );
}

/// Helper: settles Turn 1 on V1, then simulates an OLD build's refusal that
/// left the session stuck in `RecoveryRequired` (exact state of live `8d34883e`
/// before this fix deployed).
async fn setup_prior_incompatible_refusal(rig: &Rc<SharedRig>) -> NodeLineId {
    rig.pump().await;
    let initial_line = rig.root_line_id();
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "remember-zebra-42"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;
    assert_eq!(rig.root_status(), NodeStatus::Running);

    // Simulate an old build refusing an incoming prompt `cmd-old-failed` on
    // Build V2 without `reseed: true` (leaving `L0` in `Phase::Refused` with
    // `cmd-old-failed` still in `line_turn` and Tree in `RecoveryRequired`
    // with the old dead-end `RecoverSession` notice).
    assert_eq!(
        rig.submit_prompt(3, "cmd-old-failed", "old prompt that failed"),
        Settlement::Applied(json!("cmd-old-failed"))
    );
    // Deliver `cmd-old-failed` to `L0` without driving it, then refuse `L0`
    // the legacy way.
    let now = rig.bump_now(100);
    for delivery in rig.tree.borrow().alarm(now).unwrap() {
        let line = rig.line_actor(&delivery.envelope.stream.dst);
        let reply = line.receive(&delivery.envelope, delivery.ack).unwrap();
        if let Delivery::Receipt(receipt) = reply {
            rig.tree.borrow().acknowledge(&receipt, now).unwrap();
        }
    }
    let l0 = rig.line_actor(&line_object(&initial_line));
    let legacy_reason = "the session cannot be reopened: session 00000000-0000-4000-8000-000000000001 was created by an incompatible build; start a new session (reconstruction: harness plan)";
    l0.transaction(|protocol| line::refuse_line(protocol, legacy_reason, now + 50))
        .unwrap();
    l0.flush().await;
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    assert_eq!(l0.state().unwrap().unwrap().phase, Phase::Refused);

    // Upgrade to Build V2 and cold-restart.
    rig.build.set(Build::V2);
    rig.cold_restart().await;
    initial_line
}

/// (b1) Session ALREADY stuck in `RecoveryRequired` from a prior quiescent
/// incompatible-build refusal recovers cleanly in place when the operator
/// invokes `RecoverSession` (`QueueEdit::Recover`), without re-running the
/// already-rejected prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn already_refused_quiescent_session_recovers_in_place_via_recover_session() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": "history_report"}
    ]))
    .await;
    let initial_line = setup_prior_incompatible_refusal(&rig).await;

    // Operator clicks Recover (`QueueEdit::Recover` on `L0`).
    let l0 = rig.line_actor(&line_object(&initial_line));
    assert!(l0.edit_queue(&QueueEdit::Recover).unwrap());
    rig.pump().await;

    let continued_line = rig.root_line_id();
    assert_ne!(continued_line, initial_line);
    assert_eq!(rig.root_status(), NodeStatus::Running);
    // The old rejected prompt must NOT have run on the new line.
    assert_eq!(
        rig.cursor.load(Ordering::SeqCst),
        2,
        "Recover alone must not execute the previously rejected prompt"
    );

    // Now send a fresh prompt — runs cleanly on `L1` and sees Turn 1 history!
    assert_eq!(
        rig.submit_prompt(4, "cmd-after-recover", "after recover"),
        Settlement::Applied(json!("cmd-after-recover"))
    );
    rig.pump().await;

    let transcript = rig.transcript();
    assert!(
        !transcript.iter().any(|row| matches!(
            row,
            TranscriptRow::Notice(n) if n.remedy == Some(NoticeRemedy::RecoverSession {})
        )),
        "stale RecoverSession remedies must be cleared after recovery: {transcript:?}"
    );
    assert!(transcript.iter().any(|row| matches!(
        row,
        TranscriptRow::Notice(n)
            if n.tone == NoticeTone::Info
                && n.text == "plakd: continued session on updated build"
    )));
    let history_reply = transcript
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("assistant reply after recover");
    assert!(
        history_reply.contains("remember-zebra-42"),
        "{history_reply}"
    );
    assert!(history_reply.contains("after recover"), "{history_reply}");
    assert!(
        !history_reply.contains("old prompt that failed"),
        "previously rejected prompt must not leak into new line: {history_reply}"
    );
}

/// (b2) Session ALREADY stuck in `RecoveryRequired` from a prior quiescent
/// incompatible-build refusal recovers cleanly in place when the operator
/// simply sends a new prompt (without clicking Recover first).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn already_refused_quiescent_session_recovers_in_place_on_next_prompt() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": "history_report"}
    ]))
    .await;
    let initial_line = setup_prior_incompatible_refusal(&rig).await;

    // Without calling `Recover`, user sends a brand-new prompt directly!
    assert_eq!(
        rig.submit_prompt(4, "cmd-fresh", "continue directly"),
        Settlement::Applied(json!("cmd-fresh"))
    );
    rig.pump().await;

    let continued_line = rig.root_line_id();
    assert_ne!(continued_line, initial_line);
    assert_eq!(rig.root_status(), NodeStatus::Running);

    let transcript = rig.transcript();
    assert!(
        !transcript.iter().any(|row| matches!(
            row,
            TranscriptRow::Notice(n) if n.remedy == Some(NoticeRemedy::RecoverSession {})
        )),
        "stale RecoverSession remedies must be cleared after recovery: {transcript:?}"
    );
    assert!(transcript.iter().any(|row| matches!(
        row,
        TranscriptRow::Notice(n)
            if n.tone == NoticeTone::Info
                && n.text == "plakd: continued session on updated build"
    )));
    let history_reply = transcript
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("assistant reply on direct prompt");
    assert!(
        history_reply.contains("remember-zebra-42"),
        "{history_reply}"
    );
    assert!(
        history_reply.contains("continue directly"),
        "{history_reply}"
    );
    assert!(
        !history_reply.contains("old prompt that failed"),
        "previously rejected prompt must be discarded, not re-run: {history_reply}"
    );
}

/// (c) Non-quiescent mid-turn crash (`RuntimeLifecycle::Working`) with an
/// incompatible harness plan strictly fails closed: never re-seeds, never
/// replays the mutating tool, and NEVER attaches a dead-end `RecoverSession`
/// remedy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_quiescent_working_checkpoint_on_incompatible_build_fails_closed_without_recover_remedy()
 {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"tool": {"name": "unknown_mutating", "arguments": {}}}, "finish": "tool_calls"},
        {"output": {"text": "must never run"}}
    ]))
    .await;
    rig.pump().await;
    let initial_line = rig.root_line_id();

    // Turn 1 invokes the mutating tool whose outcome is unknown, leaving the
    // persisted checkpoint in `RuntimeLifecycle::Working`.
    assert_eq!(
        rig.submit_prompt(2, "cmd-crash", "run dangerous side effect"),
        Settlement::Applied(json!("cmd-crash"))
    );
    rig.pump().await;
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 1);

    // Authoritatively verify the persisted checkpoint is non-quiescent (`Working`).
    let head = rig
        .line_actor(&line_object(&initial_line))
        .state()
        .unwrap()
        .unwrap()
        .head;
    assert!(
        !rig.line_actor(&line_object(&initial_line))
            .sessions()
            .head_is_quiescent(head)
            .await
            .unwrap(),
        "checkpoint must be non-quiescent Working before upgrade"
    );

    // Upgrade to incompatible Build V2 and cold-restart.
    rig.build.set(Build::V2);
    rig.cold_restart().await;

    // Attempt to send a new prompt: L0 tries to reopen, hits IncompatibleBuild,
    // probes export_history -> strictly refused because Working!
    assert_eq!(
        rig.submit_prompt(3, "cmd-after-crash", "try to continue"),
        Settlement::Applied(json!("cmd-after-crash"))
    );
    rig.pump().await;

    assert_eq!(
        rig.root_line_id(),
        initial_line,
        "non-quiescent checkpoint must NEVER create a successor line"
    );
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    assert_eq!(
        rig.mutating_calls.load(Ordering::SeqCst),
        1,
        "mutating tool must NEVER be replayed"
    );

    // Check the latest Turn error notice: clear terminal message, NO RecoverSession remedy!
    let transcript = rig.transcript();
    let turn_errors: Vec<_> = transcript
        .iter()
        .filter_map(|row| match row {
            TranscriptRow::Notice(n)
                if n.scope == NoticeScope::Turn && n.tone == NoticeTone::Error =>
            {
                Some(n)
            }
            _ => None,
        })
        .collect();
    let latest_error = turn_errors.last().expect("expected terminal turn error");
    assert!(
        latest_error.text.contains("stopped mid-turn")
            && latest_error.text.contains("start a new session"),
        "{latest_error:?}"
    );
    assert_eq!(
        latest_error.remedy, None,
        "non-quiescent incompatible-build error must NOT attach dead-end RecoverSession remedy"
    );
    assert!(
        !transcript.iter().any(|row| matches!(
            row,
            TranscriptRow::Notice(n)
                if n.text == "plakd: continued session on updated build"
        )),
        "must not emit continuation notice"
    );

    // Subsequent prompt must also refuse cleanly without probing/re-seeding or
    // replaying the mutating tool!
    let refused = rig.submit_prompt(4, "cmd-retry", "try again");
    assert!(
        matches!(
            &refused,
            Settlement::Applied(body)
                if body["code"] == serde_json::to_value(TopologyErrorCode::RecipientRecoveryRequired).unwrap()
        ),
        "subsequent prompt on unrecoverable non-quiescent session must refuse: {refused:?}"
    );
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 1);

    // Even an explicit Recover click must fail closed without re-seeding or
    // attaching a RecoverSession remedy!
    let l0 = rig.line_actor(&line_object(&initial_line));
    assert!(l0.edit_queue(&QueueEdit::Recover).unwrap());
    rig.pump().await;
    assert_eq!(rig.root_line_id(), initial_line);
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 1);
    let latest_after_recover = rig
        .transcript()
        .into_iter()
        .filter_map(|row| match row {
            TranscriptRow::Notice(n)
                if n.scope == NoticeScope::Turn && n.tone == NoticeTone::Error =>
            {
                Some(n)
            }
            _ => None,
        })
        .next_back()
        .unwrap();
    assert_eq!(latest_after_recover.remedy, None);
}

/// (d) Subagent / tree integrity is preserved across quiescent root re-seeding,
/// and repeated restarts after re-seeding open the new line directly without
/// re-seeding a second time (plus session deletion accounts for every line).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_tree_integrity_and_repeated_restarts_open_cleanly_without_second_reseed() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": {"text": "review done"}},
        {"output": {"text": "Noted child result."}},
        {"output": "history_report"},
        {"output": "history_report"}
    ]))
    .await;
    rig.pump().await;
    let l0_id = rig.root_line_id();

    // Turn 1 on Build V1.
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "marker-alpha"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;

    // Spawn a child subagent on the same Tree through L0's real protocol
    // stream before the build upgrade.
    {
        let l0_actor = rig.line_actor(&line_object(&l0_id));
        let spawn_tool = TopologyTool::SpawnAgent(SpawnAgentRequest {
            template: TemplateName::parse("review").unwrap(),
            description: "helper".to_owned(),
            prompt: "inspect repo".to_owned(),
            output_schema: None,
            tier: Some(Tier::ReadOnly),
            workspace: SpawnWorkspace::Inherit,
            machine: None,
            workspace_path: None,
            request_key: None,
        });
        let now = rig.bump_now(10);
        l0_actor
            .host
            .db
            .transaction(|tx| {
                let protocol = l0_actor.object.bind(tx)?;
                let _ = line::topology_call(&protocol, "call-spawn-1", &spawn_tool, false, now)?;
                Ok::<_, crate::hosted::cloud::Error>(())
            })
            .unwrap();
    }
    rig.pump().await;
    assert_eq!(rig.roster_ids(), [TREE_ID, "c1"]);

    // Upgrade to Build V2, cold-restart, and send Turn 2 (plus a follow-up).
    rig.build.set(Build::V2);
    rig.cold_restart().await;
    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "marker-beta"),
        Settlement::Applied(json!("cmd-2"))
    );
    rig.pump().await;

    let l1_id = rig.root_line_id();
    assert_ne!(l1_id, l0_id);
    assert_eq!(rig.root_status(), NodeStatus::Running);
    // Child node remains intact in the Tree roster!
    assert_eq!(rig.roster_ids(), [TREE_ID, "c1"]);

    // Cold-restart AGAIN on Build V2 (evicting L1 and Tree) and send Turn 3.
    rig.cold_restart().await;
    assert_eq!(
        rig.submit_prompt(4, "cmd-3", "marker-gamma"),
        Settlement::Applied(json!("cmd-3"))
    );
    rig.pump().await;

    // Must open L1 directly with ZERO second re-seed!
    assert_eq!(
        rig.root_line_id(),
        l1_id,
        "reopening after re-seeding must NOT re-seed a second time"
    );
    assert_eq!(rig.root_status(), NodeStatus::Running);
    assert_eq!(rig.roster_ids(), [TREE_ID, "c1"]);

    let transcript = rig.transcript();
    let continuation_notices = transcript
        .iter()
        .filter(|row| {
            matches!(
                row,
                TranscriptRow::Notice(n)
                    if n.text == "plakd: continued session on updated build"
            )
        })
        .count();
    assert_eq!(
        continuation_notices, 1,
        "expected exactly one continuation notice across repeated restarts: {transcript:?}"
    );

    let final_reply = transcript
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("Turn 3 reply");
    assert!(
        final_reply.contains("marker-alpha")
            && final_reply.contains("marker-beta")
            && final_reply.contains("marker-gamma"),
        "Turn 3 must see full multi-turn history across re-seed + restart: {final_reply}"
    );

    // Deleting the session accounts for retired L0, active L1, and child c1.
    let child_line = line_for_node(TREE_ID, "c1").unwrap();
    // Close child first so session is idle for delete.
    let _ = rig.home_send(
        5,
        "close-c1",
        TreeRequest::CloseNode {
            caller: TREE_ID.to_owned(),
            target: "c1".to_owned(),
        },
    );
    rig.pump().await;
    assert!(
        rig.tree
            .borrow()
            .close_for_delete(rig.bump_now(10), &[])
            .unwrap()
    );
    rig.pump().await;
    let to_erase = rig
        .tree
        .borrow()
        .lines_after_close(rig.bump_now(10))
        .unwrap()
        .expect("all lines closed");
    assert!(to_erase.contains(&line_object(&l0_id)), "{to_erase:?}");
    assert!(to_erase.contains(&line_object(&l1_id)), "{to_erase:?}");
    assert!(to_erase.contains(&line_object(&child_line)), "{to_erase:?}");
}

/// A replacement line that fails configure during build-upgrade continuation
/// cleanly fails once without looping, retires the replacement, and keeps the
/// source line refused so a later retry after fixing configuration works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_upgrade_replacement_does_not_loop_and_recovers_once_fixed() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": "history_report"}
    ]))
    .await;
    rig.pump().await;
    let l0_id = rig.root_line_id();
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "remember-zebra-42"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;

    rig.build.set(Build::V2);
    rig.fail_v2_configure.set(true);
    rig.cold_restart().await;

    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "during broken config"),
        Settlement::Applied(json!("cmd-2"))
    );
    rig.pump().await;

    // Verify the replacement line L1 was genuinely created & retired (not L0
    // failing configure before upgrade even started!), and L0 settled cleanly
    // in RecoveryRequired without infinite retries.
    assert_eq!(rig.root_line_id(), l0_id);
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    let closed_after_fail = rig.directory_closed_lines();
    assert!(
        closed_after_fail
            .iter()
            .any(|closed| closed != &line_object(&l0_id)),
        "expected replacement line L1 to be created and retired on configure failure: {closed_after_fail:?}"
    );
    assert_eq!(
        rig.line_actor(&line_object(&l0_id))
            .state()
            .unwrap()
            .unwrap()
            .phase,
        Phase::Refused
    );
    // Notice carries RecoverSession because the replacement failed configure
    // (transient/operator-fixable), NOT because L0 was non-quiescent.
    let err = rig
        .transcript()
        .into_iter()
        .filter_map(|row| match row {
            TranscriptRow::Notice(n)
                if n.scope == NoticeScope::Turn && n.tone == NoticeTone::Error =>
            {
                Some(n)
            }
            _ => None,
        })
        .next_back()
        .unwrap();
    assert_eq!(err.remedy, Some(NoticeRemedy::RecoverSession {}));

    // Fix configuration and Recover -> succeeds on a fresh L2!
    rig.fail_v2_configure.set(false);
    let l0 = rig.line_actor(&line_object(&l0_id));
    assert!(l0.edit_queue(&QueueEdit::Recover).unwrap());
    rig.pump().await;
    assert_ne!(rig.root_line_id(), l0_id);
    assert_eq!(rig.root_status(), NodeStatus::Running);
}

/// Also verify queued follow-ups behind an active prompt survive quiescent
/// build-upgrade continuation in order without dropping or reordering.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_followup_behind_prompt_survives_quiescent_build_continuation() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": {"text": "Ack turn 2."}},
        {"output": "history_report"}
    ]))
    .await;
    rig.pump().await;
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "marker-first"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;

    rig.build.set(Build::V2);
    rig.cold_restart().await;

    // Submit prompt + queued follow-up before pumping!
    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "marker-second"),
        Settlement::Applied(json!("cmd-2"))
    );
    assert_eq!(
        rig.submit_followup(4, "cmd-3", "marker-third"),
        Settlement::Applied(json!("cmd-3"))
    );
    rig.pump().await;

    assert_eq!(rig.root_status(), NodeStatus::Running);
    let transcript = rig.transcript();
    let last_reply = transcript
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("Turn 3 reply");
    assert!(
        last_reply.contains("marker-first")
            && last_reply.contains("marker-second")
            && last_reply.contains("marker-third"),
        "all turns including queued follow-up must run in order: {last_reply}"
    );
}

/// Even if an older build previously refused a non-quiescent `Working`
/// checkpoint with a legacy `RecoverSession` remedy, sending a direct prompt
/// on the updated build strictly fails closed during `Hold` (export refused),
/// never re-seeds or replays mutating tools, and replaces the dead-end notice
/// with `remedy: None`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn already_refused_working_checkpoint_from_prior_build_fails_closed_on_direct_prompt() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"tool": {"name": "unknown_mutating", "arguments": {}}}, "finish": "tool_calls"},
        {"output": {"text": "must never run"}}
    ]))
    .await;
    rig.pump().await;
    let initial_line = rig.root_line_id();

    assert_eq!(
        rig.submit_prompt(2, "cmd-crash", "run dangerous side effect"),
        Settlement::Applied(json!("cmd-crash"))
    );
    rig.pump().await;
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 1);

    // Simulate an OLD pre-fix build having refused reopen on this Working
    // checkpoint with `reseed: false, unrecoverable: false` (attaching the
    // dead-end `RecoverSession` remedy).
    rig.build.set(Build::V2);
    rig.cold_restart().await;
    {
        let l0 = rig.line_actor(&line_object(&initial_line));
        let now = rig.bump_now(10);
        l0.host
            .db
            .transaction(|tx| {
                let protocol = l0.object.bind(tx)?;
                let _ = line::refuse_line(
                    &protocol,
                    "the session cannot be reopened: session old was created by an incompatible build; start a new session (reconstruction: harness plan)",
                    now,
                )?;
                Ok::<_, crate::hosted::cloud::Error>(())
            })
            .unwrap();
    }
    rig.pump().await;
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);

    // Sending a direct prompt now triggers the Hold probe -> strictly refused
    // (Working checkpoint cannot export!) -> no re-seed, no tool replay, and
    // dead-end RecoverSession remedy is permanently cleared.
    assert_eq!(
        rig.submit_prompt(3, "cmd-direct", "try direct prompt"),
        Settlement::Applied(json!("cmd-direct"))
    );
    rig.pump().await;

    assert_eq!(rig.root_line_id(), initial_line);
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 1);
    let latest_err = rig
        .transcript()
        .into_iter()
        .filter_map(|row| match row {
            TranscriptRow::Notice(n)
                if n.scope == NoticeScope::Turn && n.tone == NoticeTone::Error =>
            {
                Some(n)
            }
            _ => None,
        })
        .next_back()
        .expect("terminal refusal notice");
    assert_eq!(
        latest_err.remedy, None,
        "dead-end RecoverSession remedy must be stripped: {latest_err:?}"
    );
    // Every prior stale Turn-scope RecoverSession host notice in the transcript
    // must ALSO have its remedy cleared so no dead-end host Recover button
    // remains.
    let transcript = rig.transcript();
    assert!(
        !transcript.iter().any(|row| matches!(
            row,
            TranscriptRow::Notice(n)
                if n.scope == NoticeScope::Turn
                    && n.remedy == Some(NoticeRemedy::RecoverSession {})
        )),
        "all obsolete host Turn RecoverSession remedies must be cleared: {transcript:?}"
    );

    // Any subsequent prompt is rejected up front because the dead-end remedy
    // is gone.
    let again = rig.submit_prompt(4, "cmd-again", "try again");
    assert!(
        matches!(
            again,
            Settlement::Applied(ref body)
                if body["code"] == json!(TopologyErrorCode::RecipientRecoveryRequired)
        ),
        "expected RecipientRecoveryRequired after terminal refusal: {again:?}"
    );
}

/// Finding #1: Successor L1 MUST stay strictly fenced (adopted turns held)
/// until Tree receives L1's genesis and commits `finish_move()`; if genesis
/// delivery fails and the move times out, L1 NEVER runs any turn or mutating
/// tool before being retired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successor_line_is_fenced_until_tree_commits_genesis_and_never_runs_on_timeout() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": {"tool": {"name": "unknown_mutating", "arguments": {}}}, "finish": "tool_calls"},
        {"output": {"text": "must never run"}}
    ]))
    .await;
    rig.pump().await;
    let l0_id = rig.root_line_id();
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "remember-fence"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 0);

    // Upgrade to Build V2, block L1's genesis delivery to Tree, and submit a
    // prompt whose turn would invoke `unknown_mutating` if L1 ran pre-commit!
    rig.build.set(Build::V2);
    rig.block_seeded_deliver.set(true);
    rig.cold_restart().await;
    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "dangerous if run pre-commit"),
        Settlement::Applied(json!("cmd-2"))
    );
    rig.pump().await;

    // L1 was created and seeded, but its genesis never reached Tree -> adopted
    // turn MUST remain fenced (`held == true`) and ZERO mutating tool ran!
    assert_eq!(rig.root_line_id(), l0_id);
    assert_eq!(
        rig.mutating_calls.load(Ordering::SeqCst),
        0,
        "successor L1 must NEVER execute a mutating tool before Tree commits genesis"
    );
    let l1_key = rig
        .lines
        .borrow()
        .keys()
        .find(|k| *k != &line_object(&l0_id))
        .cloned()
        .expect("successor L1 must exist");
    let l1_state = rig.line_actor(&l1_key).state().unwrap().unwrap();
    assert!(l1_state.created, "L1 must have seeded");
    assert!(
        l1_state.turn.as_ref().is_some_and(|t| t.held),
        "adopted turn on L1 must stay fenced before Release(resume_adopted): {l1_state:?}"
    );

    // Advance past MOVE_MS (180s) -> Tree times out `fail_move`, retires L1,
    // and releases L0. Still ZERO mutating tools executed!
    rig.bump_now(200_000);
    rig.pump().await;
    assert_eq!(rig.mutating_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.root_line_id(), l0_id);
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    assert!(
        rig.directory_closed_lines().contains(&l1_key),
        "timed-out L1 must be retired"
    );
}

/// Catch A (`claude-opus-5-6` #276): If the actor died at `BeforeSettle` (the
/// turn's terminal already committed in the SQLite store with
/// `RuntimeLifecycle::Quiescent`, but `line_turn` still had `settled=0` and
/// `turn=Some(..)`), reopening on Build V2 settles the finished turn first
/// instead of misclassifying it as mid-turn, then cleanly re-seeds onto L1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn before_settle_finished_turn_on_incompatible_build_settles_and_reseeds_cleanly() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": "history_report"}
    ]))
    .await;
    rig.pump().await;
    let l0_id = rig.root_line_id();
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "before-settle-marker"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;

    // Also pin composition & an MCP listing on L0 to verify they carry end-to-end
    // through `HoldOutcome::Held` -> `LineControl::Create` onto L1 (even when
    // L0 has zero or more turns!).
    let mut expected_mcp = BTreeMap::new();
    expected_mcp.insert("lebop".to_owned(), json!([{"name": "search"}]));
    {
        let l0 = rig.line_actor(&line_object(&l0_id));
        line::composition::pin(
            &l0.host.db,
            plakd_wire_types::CompositionSelection::CodeModeJs,
        )
        .unwrap();
        line::composition::set_mcp(&l0.host.db, &expected_mcp).unwrap();
    }

    // Clear recorded image releases from Turn 1's initial run so we prove
    // `BeforeSettle` settlement explicitly runs staged-image cleanup for `cmd-1`.
    rig.released_images.borrow_mut().clear();

    // Simulate a real `LineCut::BeforeSettle` crash: `publish_feed` already
    // recorded Turn 1's terminal fact (`fact IS NOT NULL`) and SQLite committed
    // `RuntimeLifecycle::Quiescent`, but the actor died right before
    // `settle_turn` marked `settled=1`.
    {
        let l0 = rig.line_actor(&line_object(&l0_id));
        l0.host
            .db
            .transaction(|tx| {
                use crate::hosted::cloud::sql::Sql as _;
                tx.run("UPDATE line_turn SET settled=0 WHERE command='cmd-1'", &[])?;
                Ok::<_, crate::hosted::cloud::Error>(())
            })
            .unwrap();
        let state = l0.state().unwrap().unwrap();
        assert!(
            state
                .turn
                .as_ref()
                .is_some_and(|t| t.turn.is_some() && t.fact.is_some()),
            "expected unsettled BeforeSettle turn row with published fact: {state:?}"
        );
    }

    // Upgrade to Build V2, cold-restart, and send Turn 2!
    rig.build.set(Build::V2);
    rig.cold_restart().await;
    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "after-before-settle"),
        Settlement::Applied(json!("cmd-2"))
    );
    rig.pump().await;

    let l1_id = rig.root_line_id();
    assert_ne!(l1_id, l0_id);
    assert_eq!(rig.root_status(), NodeStatus::Running);
    // Fix #4: `BeforeSettle` recovery must release staged images for `cmd-1`.
    assert!(
        rig.released_images.borrow().iter().any(|id| id == "cmd-1"),
        "BeforeSettle recovery must run staged-image cleanup for cmd-1: {:?}",
        rig.released_images.borrow()
    );
    // Fix #1: pinned composition and MCP listings carried onto L1 via Create!
    {
        let l1 = rig.line_actor(&line_object(&l1_id));
        assert_eq!(
            line::composition::pinned(&l1.host.db).unwrap(),
            Some(plakd_wire_types::CompositionSelection::CodeModeJs)
        );
        assert_eq!(
            line::composition::pinned_mcp(&l1.host.db).unwrap(),
            Some(expected_mcp)
        );
    }
    let transcript = rig.transcript();
    let reply = transcript
        .iter()
        .rev()
        .find_map(|row| match row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("Turn 2 reply");
    assert!(
        reply.contains("before-settle-marker") && reply.contains("after-before-settle"),
        "re-seeded session after BeforeSettle must preserve Turn 1 & Turn 2: {reply}"
    );
}

/// Finding #6: When an account alias is rebound to a different underlying
/// provider account simultaneously with a build change, neither `open_failed`
/// nor `ops::seed_line` may silently cross the account boundary via
/// `BuildUpgrade`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_binding_change_with_build_change_refuses_silent_upgrade_continuation() {
    let (_tmp, rig) = SharedRig::new(json!([
        {"output": {"text": "Ack turn 1."}},
        {"output": "history_report"}
    ]))
    .await;
    rig.pump().await;
    let l0_id = rig.root_line_id();
    assert_eq!(
        rig.submit_prompt(2, "cmd-1", "secret-on-account-a"),
        Settlement::Applied(json!("cmd-1"))
    );
    rig.pump().await;

    // (1) Reopening L0 on Build V2 with a DIFFERENT underlying provider
    // account binding must refuse without starting BuildUpgrade!
    rig.build.set(Build::V2);
    rig.rebound_v2_account.set(true);
    rig.cold_restart().await;
    assert_eq!(
        rig.submit_prompt(3, "cmd-2", "must not silently cross accounts"),
        Settlement::Applied(json!("cmd-2"))
    );
    rig.pump().await;

    assert_eq!(
        rig.root_line_id(),
        l0_id,
        "account binding change must NOT trigger silent same-account BuildUpgrade"
    );
    assert_eq!(rig.root_status(), NodeStatus::RecoveryRequired);
    assert!(
        !rig.transcript().iter().any(|row| matches!(
            row,
            TranscriptRow::Notice(n) if n.text == "plakd: continued session on updated build"
        )),
        "must not emit build continuation notice across an account change"
    );

    // (2) Direct `ops::seed_line` check (Path 2b): a same-account BuildUpgrade
    // seed (`moved.notice.is_empty()`) MUST refuse when the target builder's
    // provider account binding differs from `export.history.replay_account()`.
    let l0 = rig.line_actor(&line_object(&l0_id));
    let head = l0.state().unwrap().unwrap().head.to_string();
    let reply = ops::export_history(&l0, &head).await.unwrap();
    let line::ExportReply::Export(export) = serde_json::from_str(&reply).unwrap() else {
        panic!("expected export");
    };
    let upgrade_seed = HistorySeed {
        source_line: l0_id.clone(),
        source_head: head,
        history_digest: export.history_digest,
        moved: Some(crate::hosted::cloud::tree::MovedSession {
            feed_base: 5,
            notice: String::new(),
        }),
    };
    let store = DiskSeedStore {
        path: rig.dir.join("account-mismatch-seed.sqlite3"),
    };
    let Err(err) = ops::seed_line(
        &reply,
        &upgrade_seed,
        "seed-account-mismatch",
        rig.builder_for_account(b"rebound-other-account"),
        &store,
    )
    .await
    else {
        panic!("same-account BuildUpgrade seed must refuse mismatched provider account");
    };
    assert!(
        matches!(err, SeedFailure::Refused(ref msg) if msg.contains("provider account changed")),
        "expected SeedFailure::Refused naming provider account change, got: {err:?}"
    );
}
