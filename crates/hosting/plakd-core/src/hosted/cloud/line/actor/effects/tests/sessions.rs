//! A line with a live session on the real runner: a reopen consumes the
//! calls a settled turn left untaken, the job watch leaves that session to
//! the drive, and a reopen whose runner has no free channel waits for one.

use std::sync::atomic::AtomicU64;

use plakous::construction::AgentBuilderSessionExt as _;
use plakous::sessions::feed::FeedChange;
use plakous::sessions::{CreateSessionOutcome, SessionOperationId};
use plakous::tools::ToolRegistration;
use plakous_offline_crash_harness::gate::GateHandle;
use plakous_offline_crash_harness::protocol::CrashBoundary;
use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
use plakous_offline_crash_harness::{BoundaryController, scripted_agent_builder_with_extensions};
use serde_json::{Value, json};

use super::*;
use crate::hosted::cloud::line::jobs::Watched;
use crate::hosted::cloud::line::tests::{OPERATION, TREE, create, expect, line_id, submit};
use crate::hosted::cloud::tree::TreeRequest;
use crate::hosted::cloud::{Expectations, Stream};
use crate::hosted::product::line_object;

/// The scripted model every activation of one line runs, so its rounds
/// continue across activations.
struct Script {
    workspace: tempfile::TempDir,
    controller: BoundaryController,
    plan: Arc<ScriptPlan>,
    cursor: Arc<AtomicU64>,
}

impl Script {
    /// `plan` is a script document without its version.
    fn new(mut plan: Value) -> Rc<Self> {
        let workspace = tempfile::tempdir().unwrap();
        let controller = BoundaryController::quiet_from_evidence_path(
            CrashBoundary::None,
            workspace.path().join("evidence.jsonl"),
        )
        .unwrap();
        plan["version"] = json!(SCRIPT_VERSION);
        let plan = serde_json::from_value(plan).unwrap();
        Rc::new(Self {
            workspace,
            controller,
            plan: Arc::new(plan),
            cursor: Arc::new(AtomicU64::new(1)),
        })
    }

    fn builder(&self, extensions: Vec<ToolRegistration>) -> AgentBuilder {
        self.builder_with(self.workspace.path(), Arc::clone(&self.plan), extensions)
    }

    fn builder_with(
        &self,
        workspace: &Path,
        plan: Arc<ScriptPlan>,
        extensions: Vec<ToolRegistration>,
    ) -> AgentBuilder {
        scripted_agent_builder_with_extensions(
            workspace,
            self.controller.clone(),
            plan,
            Arc::clone(&self.cursor),
            extensions,
        )
        .unwrap()
    }
}

/// One line object whose session store outlives its activations.
struct SessionLine {
    fixture: Fixture,
    store: tempfile::TempDir,
    script: Rc<Script>,
    seq: Cell<i64>,
}

impl SessionLine {
    fn new(steps: Value) -> Self {
        Self::scripted(json!({ "steps": steps }))
    }

    /// A line whose model follows `plan`, a script document without its
    /// version.
    fn scripted(plan: Value) -> Self {
        Self {
            fixture: Fixture::unplaced(&line_object(&line_id())),
            store: tempfile::tempdir().unwrap(),
            script: Script::new(plan),
            seq: Cell::new(0),
        }
    }

    fn activate(&self, build: Build) -> LineActor<Host> {
        self.activate_cut(build).0
    }

    /// An activation, and the signal an armed cut sends when it resets it.
    fn activate_cut(&self, build: Build) -> (LineActor<Host>, oneshot::Receiver<()>) {
        let sessions = SessionBackend::sqlite(self.store.path().join("runtime.sqlite"))
            .and_then(AgentSessions::new)
            .unwrap();
        self.fixture.activate_with(sessions, Some(build))
    }

    /// The current build: the shell tool over the line's runner link.
    fn current(&self) -> Build {
        let script = Rc::clone(&self.script);
        Box::new(move |tools: RunnerTools| {
            let Some(runner) = tools.runner else {
                return Err(ConfigureFailure::Refused("expected runner tools".into()));
            };
            let shell = shell::registration(&runner.placement, runner.link)
                .map_err(|error| ConfigureFailure::Refused(error.to_string()))?;
            Ok(script.builder(vec![shell]))
        })
    }

    fn send(&self, actor: &LineActor<Host>, msg_id: &str, expect: Expectations, body: Value) {
        self.seq.set(self.seq.get() + 1);
        let envelope = Envelope {
            proto: line::LINE_REVISION,
            stream: Stream {
                src: TREE.to_owned(),
                dst: line_object(&line_id()),
            },
            seq: self.seq.get(),
            msg_id: msg_id.to_owned(),
            expect,
            body,
        };
        actor.receive(&envelope, 0).unwrap();
    }

    fn submit(&self, actor: &LineActor<Host>, command: &str, text: &str) {
        self.send(actor, command, expect("c1-a1", None), submit(command, text));
    }
}

/// A line placed on the fixture's runner whose agent offers the shell
/// tool, after its first turn, with its session released.
async fn shell_line(steps: Value) -> SessionLine {
    let line = SessionLine::new(steps);
    line.fixture.place();
    let actor = line.activate(line.current());
    let body = serde_json::to_value(create(OPERATION)).unwrap();
    line.send(&actor, "create", Expectations::default(), body);
    line.submit(&actor, "cmd-1", "hello");
    actor.drive().await;
    let state = actor.state().unwrap().unwrap();
    assert!(
        state.created && state.turn.is_none(),
        "{state:?}: {:?}",
        actor.host().reports
    );
    // The idle renewal gives back the channel its tools were found over.
    actor.renew().await;
    assert!(actor.runner_owner().is_none());
    actor.drop_session().await;
    drop(actor);
    line
}

const SHELL_STEPS: &str = r#"[
    {"output": {"text": "hello"}},
    {"output": {"tool": {"name": "shell",
        "arguments": {"command": "echo ran >> count; wc -l < count"}}},
     "finish": "tool_calls"},
    {"output": {"text": "done"}}
]"#;

fn steps(extra: &[Value]) -> Value {
    let mut steps: Vec<Value> = serde_json::from_str(SHELL_STEPS).unwrap();
    steps.extend_from_slice(extra);
    Value::Array(steps)
}

#[test]
fn a_reopen_consumes_the_calls_a_settled_turn_left_untaken() {
    local(async {
        let line = shell_line(steps(&[])).await;
        let actor = line.activate(line.current());
        // A call an earlier activation claimed and a reset left untaken,
        // sent to a runner instance that is gone.
        let request = fixture_request();
        let key = journal::Key {
            call: "lost",
            attempt: "attempt",
            verb: "process.execute",
        };
        actor
            .transaction(|protocol| journal::claim(protocol, key, &request, "gone", 5, None))
            .unwrap();
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        let lost = actor
            .transaction(|protocol| journal::call(protocol, key))
            .unwrap()
            .unwrap();
        // Taken by the reopen, and settled by the replay: prunable.
        assert!(
            lost.consumed && lost.acked && lost.answer.is_some(),
            "{lost:?}"
        );
    });
}

/// The tree waits for a new line's first record, which nothing else would
/// make a line without a turn publish.
#[test]
fn a_line_reset_before_its_first_record_was_published_publishes_it() {
    local(async {
        let line = SessionLine::new(json!([]));
        let actor = line.activate(line.current());
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        let operation = SessionOperationId::new(OPERATION).unwrap();
        let CreateSessionOutcome::Created { session, .. } = line
            .script
            .builder(Vec::new())
            .create_session(&actor.sessions(), operation)
            .await
            .unwrap()
        else {
            panic!("the session was not created")
        };
        actor
            .transaction(|protocol| line::record_created(protocol))
            .unwrap();
        session.release().await.unwrap();
        drop(actor);

        let actor = line.activate(line.current());
        assert!(drive_at(&actor).is_some(), "nothing wakes the line");
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(!state.unsettled(), "{state:?}: {:?}", actor.host().reports);
        let sent = actor
            .transaction(|protocol| protocol.pending(TREE, 8))
            .unwrap();
        let Ok(TreeRequest::Facts(facts)) = serde_json::from_value(sent[0].body.clone()) else {
            panic!("not a record: {sent:?}")
        };
        assert!(matches!(
            facts.records[0].header().change,
            FeedChange::Created { .. }
        ));
    });
}

/// A skill the line's listing leaves out is told to the tree once, when
/// the line freezes its sources; a later activation keeps the frozen
/// sources and tells nothing again.
#[test]
fn a_malformed_skill_is_told_to_the_tree_once_when_the_sources_freeze() {
    local(async {
        let line = SessionLine::new(json!([
            {"output": {"text": "hello"}},
            {"output": {"text": "again"}}
        ]));
        let skill = line.fixture.root.join(".agents/skills/broken");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: broken\n").unwrap();
        line.fixture.place();
        let notices = |actor: &LineActor<Host>| {
            actor
                .transaction(|protocol| protocol.pending(TREE, 32))
                .unwrap()
                .into_iter()
                .filter(|frame| frame.msg_id == "line-skill-notices")
                .map(|frame| frame.body.to_string())
                .collect::<Vec<_>>()
        };
        let actor = line.activate(line.current());
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "hello");
        actor.drive().await;
        let sent = notices(&actor);
        assert_eq!(sent.len(), 1, "{sent:?}: {:?}", actor.host().reports);
        assert!(
            sent[0].contains("skill not listed") && sent[0].contains("front matter is not closed"),
            "{sent:?}"
        );
        actor.drop_session().await;
        drop(actor);
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "again");
        actor.drive().await;
        assert_eq!(notices(&actor).len(), 1);
    });
}

#[test]
fn a_session_whose_model_changed_since_it_was_recorded_refuses_its_line() {
    local(async {
        let line = SessionLine::new(json!([
            {"output": {"text": "hello"}},
            {"output": {"text": "never"}}
        ]));
        let script = Rc::clone(&line.script);
        let first: Build = Box::new(move |_| Ok(script.builder(Vec::new())));
        let actor = line.activate(first);
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "hello");
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(state.created && state.turn.is_none(), "{state:?}");
        actor.drop_session().await;
        drop(actor);
        // The served model's context window changed, as a provider's model
        // row can at any time: the recorded session no longer reopens.
        let script = Rc::clone(&line.script);
        let changed: Build = Box::new(move |_| {
            let mut plan = (*script.plan).clone();
            plan.maximum_projected_input /= 2;
            Ok(script.builder_with(script.workspace.path(), Arc::new(plan), Vec::new()))
        });
        let actor = line.activate(changed);
        line.submit(&actor, "cmd-2", "again");
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert_eq!(state.phase, line::Phase::Refused, "the line kept retrying");
        // One refusal reaches the tree, naming what changed.
        let refusals: Vec<_> = actor
            .transaction(|protocol| protocol.pending(TREE, 32))
            .unwrap()
            .into_iter()
            .filter(|frame| frame.msg_id.starts_with("line-refused"))
            .collect();
        assert_eq!(refusals.len(), 1);
        let body = refusals[0].body.to_string();
        assert!(
            body.contains("its model capability binding")
                && body.contains("changed since it was recorded"),
            "{body}"
        );
        // A second drive changes nothing.
        actor.drive().await;
        let again = actor
            .transaction(|protocol| protocol.pending(TREE, 32))
            .unwrap()
            .into_iter()
            .filter(|frame| frame.msg_id.starts_with("line-refused"))
            .count();
        assert_eq!(again, 1);
    });
}

#[test]
fn an_outage_of_credential_authority_defers_the_open_and_never_refuses_the_line() {
    local(async {
        let line = SessionLine::new(json!([
            {"output": {"text": "hello"}},
            {"output": {"text": "after the outage"}}
        ]));
        let script = Rc::clone(&line.script);
        let first: Build = Box::new(move |_| Ok(script.builder(Vec::new())));
        let actor = line.activate(first);
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "hello");
        actor.drive().await;
        assert!(actor.state().unwrap().unwrap().turn.is_none());
        actor.drop_session().await;
        drop(actor);
        // The credential's authority cannot be produced, as while the
        // gateway that serves its facts is down: they read as stale.
        let script = Rc::clone(&line.script);
        let down: Build = Box::new(move |_| {
            let before = plakous::model::Timestamp::new(5, 0).unwrap();
            let clock = Arc::new(plakous::model::FixedClock::new(before));
            Ok(script.builder(Vec::new()).clock(clock))
        });
        let actor = line.activate(down);
        line.submit(&actor, "cmd-2", "again");
        let attempts = line::MAX_LINE_FAILURES + 2;
        for _ in 0..attempts {
            // Each drive runs once the earlier retry is due.
            actor
                .host()
                .now
                .set(actor.host().now.get() + line::LINE_RETRY_MS.1);
            actor.drive().await;
        }
        let state = actor.state().unwrap().unwrap();
        assert_eq!(state.phase, line::Phase::Open, "an outage refused the line");
        assert!(state.turn.is_some_and(|turn| turn.fact.is_none()));
        let failures = actor
            .transaction(|protocol| {
                Ok(protocol
                    .sql()
                    .optional("SELECT count FROM line_failure", &[], |row| row.i64(0))?)
            })
            .unwrap();
        assert_eq!(failures, None, "the outage counted toward refusal");
        let opens = actor
            .host()
            .reports
            .borrow()
            .iter()
            .filter(|report| report.contains("fresh runtime authority"))
            .count();
        assert_eq!(
            u32::try_from(opens).unwrap(),
            attempts,
            "each due retry opens"
        );
        actor.drop_session().await;
        drop(actor);
        // The gateway is back: the next due retry opens and runs the turn.
        let script = Rc::clone(&line.script);
        let back: Build = Box::new(move |_| Ok(script.builder(Vec::new())));
        let actor = line.activate(back);
        let due = line::LINE_RETRY_MS.1 * i64::from(attempts + 2);
        actor.host().now.set(actor.host().now.get() + due);
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(state.turn.is_none(), "{state:?}");
        assert_eq!(
            actor
                .transaction(|protocol| line::configure_not_before(protocol))
                .unwrap(),
            None
        );
    });
}

/// Serves the line's runner calls in process. A native create reads the
/// line's jobs synchronously, which must not wait on the actor's queue.
struct InProcess {
    environment: ExecutionEnvironment,
    sessions: plakous::tools::JoinedProcessSessions,
}

impl RunnerLink for InProcess {
    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        use plakous::tools::runner::{RunnerVerbFamily, serve, serve_probe, serve_sessions};
        let control = OperationContext::new(call.cancellation().clone());
        let verb = call.verb().as_str();
        let payload = call.payload().clone();
        let served = match call.verb().family() {
            RunnerVerbFamily::Probe => serve_probe(payload, &|_| true),
            RunnerVerbFamily::Environment => serve(&self.environment, verb, payload, control),
            RunnerVerbFamily::Sessions => serve_sessions(
                &self.environment,
                &self.sessions,
                "instance",
                verb,
                payload,
                control,
            ),
            _ => return Box::pin(std::future::ready(Err(RunnerFailure::Unsupported))),
        };
        Box::pin(async move {
            served.await.map_err(|failure| match failure {
                ServeFailure::Backend { error, .. } => RunnerFailure::Backend(error),
                ServeFailure::Unsupported => RunnerFailure::Unsupported,
            })
        })
    }
}

/// The line's runner calls through the actor's link, but for workspace
/// probes, which the native build waits for on the actor's own thread and
/// a wasm32 host never sends: those are answered in process.
struct Probed {
    probes: Arc<InProcess>,
    line: Arc<dyn RunnerLink>,
}

impl RunnerLink for Probed {
    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        if call.verb().family() == plakous::tools::runner::RunnerVerbFamily::Probe {
            self.probes.call(call)
        } else {
            self.line.call(call)
        }
    }
}

impl SessionLine {
    /// The current build of a line on its runner. Its backend sends
    /// through `direct` on `pool`, or through the actor's link.
    fn on_runner(&self, direct: &Arc<InProcess>, pool: Option<&tokio::runtime::Runtime>) -> Build {
        let script = Rc::clone(&self.script);
        let root = self.fixture.root.clone();
        let direct = Arc::clone(direct);
        let pool = pool.map(|pool| pool.handle().clone());
        Box::new(move |tools: RunnerTools| {
            let Some(runner) = tools.runner else {
                return Err(ConfigureFailure::Refused("expected runner tools".into()));
            };
            let (link, runtime): (Arc<dyn RunnerLink>, _) = match &pool {
                Some(pool) => (Arc::clone(&direct) as Arc<dyn RunnerLink>, pool.clone()),
                None => (
                    Arc::new(Probed {
                        probes: Arc::clone(&direct),
                        line: runner.link,
                    }),
                    tokio::runtime::Handle::current(),
                ),
            };
            let backend = RunnerBackend::new(runner.descriptor, link)
                .map_err(|error| ConfigureFailure::Refused(error.to_string()))?;
            let services = plakous::tools::runner::RunnerServices::new(Arc::new(backend), runtime);
            // The runner checks every call against the line's placement.
            let builder = scripted_agent_builder_with_extensions(
                &root,
                script.controller.clone(),
                Arc::clone(&script.plan),
                Arc::clone(&script.cursor),
                Vec::new(),
            )
            .unwrap();
            Ok(plakous::agent::select_runner_services(builder, services)
                .job_host(Arc::new(plakous::tools::LocalJobHost::new())))
        })
    }
}

/// The line's counted failures, if any.
fn failures(actor: &LineActor<Host>) -> Option<i64> {
    actor
        .transaction(|protocol| {
            Ok(protocol.sql().optional(
                concat!("SELECT ", crate::sql_i64!("count"), " FROM line_failure"),
                &[],
                |row| row.i64(0),
            )?)
        })
        .unwrap()
}

/// When the line's drive timer fires next.
fn drive_at(actor: &LineActor<Host>) -> Option<i64> {
    actor
        .transaction(|protocol| {
            Ok(protocol.sql().optional(
                concat!(
                    "SELECT ",
                    crate::sql_i64!("deadline"),
                    " FROM object_protocol_timer WHERE kind='line_drive'"
                ),
                &[],
                |row| row.i64(0),
            )?)
        })
        .unwrap()
}

/// The notices that `command` waits, pending for the tree.
fn deferred(actor: &LineActor<Host>, command: &str) -> Vec<String> {
    actor
        .transaction(|protocol| protocol.pending(TREE, 32))
        .unwrap()
        .into_iter()
        .filter(|frame| {
            frame
                .msg_id
                .starts_with(&format!("line-deferred:{command}:"))
        })
        .map(|frame| frame.body.to_string())
        .collect()
}

#[test]
fn a_reopen_waits_for_a_free_runner_channel_and_backs_off_when_the_runner_fails() {
    local(async {
        let line = SessionLine::new(json!([
            {"output": {"text": "hello"}},
            {"output": {"text": "after the wait"}},
            {"output": {"text": "after the outage"}}
        ]));
        line.fixture.place();
        let environment = ExecutionEnvironment::host(
            ExecutionEnvironmentScope::Run(
                RunId::from_str("00000000-0000-0000-0000-000000000018").unwrap(),
            ),
            &line.fixture.root,
            ".",
            ExecutionEnvironmentConfig::default(),
        )
        .unwrap();
        let sessions = plakous::tools::runner::line_sessions(
            &environment,
            &plakous::tools::runner::job_capacity(8),
        )
        .unwrap();
        let direct = Arc::new(InProcess {
            environment,
            sessions,
        });
        let pool = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let actor = line.activate(line.on_runner(&direct, Some(&pool)));
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "hello");
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.created && state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        actor.drop_session().await;
        drop(actor);

        // Every channel of the runner is in use when the next turn reopens
        // the session: the line waits for one on the short pace, counts no
        // failure, and tells the tree once why the turn waits.
        line.fixture.runner.busy.set(true);
        let actor = line.activate(line.on_runner(&direct, None));
        line.submit(&actor, "cmd-2", "again");
        for _ in 0..3 {
            actor.drive().await;
            let now = actor.host().now.get();
            let state = actor.state().unwrap().unwrap();
            assert_eq!(state.phase, line::Phase::Open, "{:?}", actor.host().reports);
            assert!(state.turn.is_some_and(|turn| turn.fact.is_none()));
            assert_eq!(failures(&actor), None, "a busy runner counted a failure");
            assert_eq!(drive_at(&actor), Some(now + line::RUNNER_BUSY_RETRY_MS));
            actor.host().now.set(now + line::RUNNER_BUSY_RETRY_MS);
        }
        let notices = deferred(&actor, "cmd-2");
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].contains("waiting for a free channel on the line's runner"),
            "{notices:?}"
        );
        // A channel frees: the next paced drive reopens and runs the turn.
        line.fixture.runner.busy.set(false);
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        actor.drop_session().await;
        drop(actor);

        // The runner cannot be reached at the next reopen: that failure
        // backs off on the line's failure bound, and the due retry runs the
        // turn.
        line.fixture.runner.down.set(true);
        let actor = line.activate(line.on_runner(&direct, None));
        line.submit(&actor, "cmd-3", "once more");
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert_eq!(state.phase, line::Phase::Open, "{:?}", actor.host().reports);
        assert_eq!(failures(&actor), Some(1));
        let due = actor.host().now.get() + line::LINE_RETRY_MS.0;
        assert_eq!(drive_at(&actor), Some(due));
        line.fixture.runner.down.set(false);
        actor.host().now.set(due);
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        assert_eq!(failures(&actor), None);
        drop(actor);
        pool.shutdown_background();
    });
}

fn fixture_request() -> plakous::runner::protocol::Request {
    use plakous::runner::protocol::{Operation, Request, RequestClass};
    Request {
        request_id: "line:x:1.1".into(),
        class: RequestClass::EffectCall {
            call_id: "lost".into(),
            attempt_id: "attempt".into(),
        },
        owner: None,
        deadline_ms: Some(1),
        digest: "d".into(),
        replay: false,
        age_ms: None,
        operation: Operation {
            verb: "process.execute".into(),
            payload: Value::Null,
        },
    }
}

/// A model tool call's operation context under `owner`.
fn owned_context(owner: plakous::tools::LineOwner, call: &str) -> OperationContext {
    OperationContext::new(CancellationToken::new())
        .with_owner(owner)
        .with_class(OperationClass::EffectCall {
            call_id: CallId::from_str(&call_id(call)).unwrap(),
            attempt_id: AttemptId::from_str(ATTEMPT).unwrap(),
        })
}

#[test]
fn a_job_watch_beside_the_drive_leaves_the_live_session_to_it() {
    local(async {
        let line = shell_line(steps(&[json!({"output": {"text": "noted"}})])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        let owner = actor
            .session
            .borrow()
            .as_ref()
            .and_then(OpenedSession::runner_owner)
            .expect("a live session");
        // Two promoted jobs of the session's owner: one ends at once.
        let line_link = actor.line_link();
        let environment = line
            .fixture
            .environment(Arc::clone(&line_link) as Arc<dyn RunnerLink>);
        let sessions =
            RunnerSessions::from_link(line_link as Arc<dyn RunnerLink>, &environment, owner);
        let mut numbers = Vec::new();
        for (call, command) in [("call-20", "sleep 0.2"), ("call-21", "sleep 30")] {
            let request = JoinedProcessStartRequest::new(
                JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), command.to_owned()])
                    .unwrap(),
                ".",
                Vec::new(),
                false,
                JoinedProcessTerminalMode::Pipes,
            )
            .unwrap();
            let id = served(&actor, async {
                let id = sessions
                    .start(request, owned_context(owner, call))
                    .await
                    .unwrap();
                sessions.promote(id).await.unwrap();
                id
            })
            .await;
            numbers.push(plakous::tools::JoinedProcessSessions::job_number(id));
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        actor.watch_jobs(numbers.clone()).unwrap();

        // The alarm wakes the line but never touches its session.
        assert_eq!(actor.job_watch().await.unwrap(), Watched::Woke);
        assert!(
            actor.session.borrow().is_some(),
            "the drive owns the session"
        );
        let record = actor
            .transaction(|protocol| journal::host(protocol))
            .unwrap();
        assert_eq!(record.watched, numbers[1..]);
        // The drive reopens it before the wake turn while another alarm
        // reads the runner beside it.
        let ((), watched) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(actor.drive(), actor.job_watch()),
        )
        .await
        .expect("the drive and the alarm both finish");
        assert_eq!(watched.unwrap(), Watched::Waiting);
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        let reopened = actor.session_owner().expect("a reopened session");
        assert!(reopened.is_newer_than(&wire_owner(&owner)), "{reopened:?}");
        assert_eq!(
            actor.stop_processes(None, false).await.unwrap(),
            line::jobs::Stopped::Accepted
        );
    });
}

/// A job running when its runner restarts: the restarted runner holds no
/// owner for the line, so the next alarm wakes the line at once instead of
/// counting failed reads, and the wake turn's reopened session no longer
/// reports the job running, since its outcome is unknown.
#[test]
fn a_runner_restart_wakes_the_job_watch_at_once() {
    local(async {
        let line = shell_line(steps(&[json!({"output": {"text": "noted"}})])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        // Runs until the test ends it, for at most 30 seconds.
        let script =
            "i=0; while [ ! -e release ] && [ \"$i\" -lt 600 ]; do sleep 0.05; i=$((i + 1)); done";
        let number = promote_job(&line, &actor, "call-20", script).await;
        actor.watch_jobs(vec![number]).unwrap();
        actor.drop_session().await;
        drop(actor);

        // The old runner process keeps the job; a new one serves the line.
        let _old = line
            .fixture
            .runner
            .service
            .replace(service(&line.fixture.root));
        let actor = line.activate(line.current());
        assert_eq!(
            actor.job_watch().await.unwrap(),
            Watched::Woke,
            "{:?}",
            actor.host().reports
        );
        let record = actor
            .transaction(|protocol| journal::host(protocol))
            .unwrap();
        assert_eq!(
            (record.watched, record.woken, record.watch_failures),
            (Vec::new(), vec![number], 0)
        );
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        let record = actor
            .transaction(|protocol| journal::host(protocol))
            .unwrap();
        assert_eq!(record.watched, Vec::<u32>::new(), "the job reads unknown");
        std::fs::write(line.fixture.root.join("release"), "").unwrap();
    });
}

/// Starts and promotes a `sleep 30` job of the actor's live session.
async fn promote_sleeper(line: &SessionLine, actor: &LineActor<Host>, call: &str) -> u32 {
    promote_job(line, actor, call, "sleep 30").await
}

/// Starts and promotes a `script` job of the actor's live session.
async fn promote_job(line: &SessionLine, actor: &LineActor<Host>, call: &str, script: &str) -> u32 {
    let owner = actor
        .session
        .borrow()
        .as_ref()
        .and_then(OpenedSession::runner_owner)
        .expect("a live session");
    let line_link = actor.line_link();
    let environment = line
        .fixture
        .environment(Arc::clone(&line_link) as Arc<dyn RunnerLink>);
    let sessions = RunnerSessions::from_link(line_link as Arc<dyn RunnerLink>, &environment, owner);
    let request = JoinedProcessStartRequest::new(
        JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), script.to_owned()]).unwrap(),
        ".",
        Vec::new(),
        false,
        JoinedProcessTerminalMode::Pipes,
    )
    .unwrap();
    let id = served(actor, async {
        let id = sessions
            .start(request, owned_context(owner, call))
            .await
            .unwrap();
        sessions.promote(id).await.unwrap();
        id
    })
    .await;
    plakous::tools::JoinedProcessSessions::job_number(id)
}

/// The runtime committed a turn's terminal and the line published it, but
/// the object reset before it stored the watch of the job the turn left
/// running. The recovering activation settles the published terminal and
/// watches that job, read from the runner by the reopened session, so its
/// end still wakes the idle line.
#[test]
fn a_recovered_terminal_watches_the_jobs_its_turn_left_running() {
    local(async {
        let line = SessionLine::new(json!([
            {"output": {"text": "hello"}},
            {"output": {"text": "started"}},
            {"output": {"text": "noted"}}
        ]));
        line.fixture.place();
        let environment = ExecutionEnvironment::host(
            ExecutionEnvironmentScope::Run(
                RunId::from_str("00000000-0000-0000-0000-000000000018").unwrap(),
            ),
            &line.fixture.root,
            ".",
            ExecutionEnvironmentConfig::default(),
        )
        .unwrap();
        let sessions = plakous::tools::runner::line_sessions(
            &environment,
            &plakous::tools::runner::job_capacity(8),
        )
        .unwrap();
        let direct = Arc::new(InProcess {
            environment,
            sessions,
        });
        let pool = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let actor = line.activate(line.on_runner(&direct, Some(&pool)));
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "hello");
        actor.drive().await;
        actor.drop_session().await;
        drop(actor);

        let (actor, reset) = line.activate_cut(line.on_runner(&direct, None));
        line.submit(&actor, "cmd-2", "start a job");
        actor.drive().await;
        let number = promote_sleeper(&line, &actor, "call-20").await;
        line.submit(&actor, "cmd-3", "note it");
        actor.host().armed.borrow_mut().insert("before_settle");
        if let Either::Left(((), _)) = select(pin!(actor.drive()), reset).await {
            panic!("the turn settled: {:?}", actor.host().reports);
        }
        // The reset came before the watch was stored.
        actor.watch_jobs(Vec::new()).unwrap();
        actor.drop_session().await;
        drop(actor);

        let actor = line.activate(line.on_runner(&direct, None));
        let turn = actor
            .state()
            .unwrap()
            .unwrap()
            .turn
            .expect("an unsettled turn");
        assert!(turn.fact.is_some(), "{turn:?}");
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        let record = actor
            .transaction(|protocol| journal::host(protocol))
            .unwrap();
        assert_eq!(record.watched, [number], "{:?}", actor.host().reports);
        // Its alarm is armed with the settlement.
        let now = actor.host().now_ms();
        actor.host().now.set(now + line::jobs::WATCH_FIRST_MS);
        assert!(actor.take_alarm().unwrap().job_watch);
        assert_eq!(
            actor.stop_processes(None, false).await.unwrap(),
            line::jobs::Stopped::Accepted
        );
        drop(actor);
        pool.shutdown_background();
    });
}

/// An idle line whose activation was evicted while its promoted job ran
/// reopens its session for the user's stop: the runner refuses the evicted
/// activation's owner to its successor, even orphaned, and takes the stop
/// from the reopened session's newer owner.
#[test]
fn a_stop_on_an_evicted_idle_line_runs_as_its_reopened_session() {
    local(async {
        let line = shell_line(steps(&[])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        let evicted = actor.session_owner().expect("a live session");
        promote_sleeper(&line, &actor, "call-20").await;
        actor.drop_session().await;
        drop(actor);

        let actor = line.activate(line.current());
        assert!(!actor.holds_session());
        assert_eq!(
            actor.stop_processes(None, false).await.unwrap(),
            line::jobs::Stopped::Accepted,
            "{:?}",
            actor.host().reports
        );
        let owner = actor.runner_owner().expect("the stop's owner");
        let deadline = renewal_deadline(&actor).unwrap();
        assert!(deadline <= actor.host().now_ms() + line::actor::IDLE_RELEASE_MS);
        actor
            .transaction(|p| journal::arm_renewal(p, deadline + 100_000))
            .unwrap();
        assert_eq!(renewal_deadline(&actor), Some(deadline));
        assert!(owner.is_newer_than(&evicted), "{owner:?}");
        assert_eq!(actor.session_owner(), Some(owner));
    });
}

/// The tree is told which processes the user stopped, each once, without the
/// secrets of their commands. One that ended by itself is not among them.
#[test]
fn the_tree_is_told_of_each_process_the_user_stopped() {
    local(async {
        let line = shell_line(steps(&[])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        let secret = "sleep 30\nexport DB_PASSWORD=hunter2hunter2";
        let one = promote_job(&line, &actor, "call-20", secret).await;
        promote_job(&line, &actor, "call-21", "sleep 31").await;
        promote_job(&line, &actor, "call-22", "true").await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        // The line watches none of them, as a sub-agent's does: it says what
        // the user stopped once its runner can be read, and wakes for none.
        let told = async || {
            line.fixture.runner.sever.set(true);
            assert_eq!(actor.job_watch().await.unwrap(), Watched::Waiting);
            line.fixture.runner.sever.set(false);
            assert_eq!(actor.job_watch().await.unwrap(), Watched::Idle);
            sent(&actor, "line-user-stop:")
        };
        let owner = actor.session_owner().expect("a live session");
        let process = format!("{}:p{one}", owner.line);
        for _ in 0..2 {
            let stopped = actor.stop_processes(Some(&process), false).await.unwrap();
            assert_eq!(stopped, line::jobs::Stopped::Accepted);
            let told = told().await;
            assert_eq!(told.len(), 1, "{told:?}");
            assert!(
                told[0].contains("You stopped a background process: /bin/sh -c sleep 30"),
                "{told:?}"
            );
            assert!(!told[0].contains("hunter2"), "{told:?}");
        }
        for _ in 0..2 {
            let stopped = actor.stop_processes(None, false).await.unwrap();
            assert_eq!(stopped, line::jobs::Stopped::Accepted);
            let told = told().await;
            assert_eq!(told.len(), 2, "{told:?}");
            assert!(told[1].contains("sleep 31"), "{told:?}");
        }
    });
}

/// Whether `frame` asks the runner for `verb`.
fn asks(frame: &HostFrame, verb: RunnerVerb) -> bool {
    matches!(frame, HostFrame::Request(request) if request.operation.verb == verb.as_str())
}

/// The runner answers no job list. A stop of every process needs none, so it is
/// as quick as ever, and the watch says what the user stopped with the wake it
/// admits.
#[test]
fn a_lost_job_list_neither_delays_a_stop_nor_what_it_says() {
    local(async {
        let line = shell_line(steps(&[])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        let number = promote_sleeper(&line, &actor, "call-20").await;
        actor.watch_jobs(vec![number]).unwrap();

        let answers = |frame: &HostFrame| !asks(frame, RunnerVerb::JobsSnapshot);
        let runner = &line.fixture.runner;
        runner.passes.replace(Some(Box::new(answers)));
        // The alarm rings while the stop still runs.
        let watch = async {
            while actor.job_watch().await.unwrap() != Watched::Woke {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            sent(&actor, "line-user-stop:")
        };
        let (stopped, told) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            futures_util::future::join(actor.stop_processes(None, false), watch),
        )
        .await
        .expect("the stop waits for no list");
        assert_eq!(stopped.unwrap(), line::jobs::Stopped::Accepted);
        assert_eq!(told.len(), 1, "{told:?}");
    });
}

fn said(text: &str) -> Value {
    json!({ "output": { "text": text } })
}

/// A line whose agent has the process tools, after its first turn, with a
/// `script` job promoted. Its model answers `next`, then three more times.
async fn line_with_a_job(
    script: &str,
    next: impl IntoIterator<Item = Value>,
) -> (SessionLine, LineActor<Host>, u32) {
    let mut steps = vec![said("hello")];
    steps.extend(next);
    steps.extend(["2", "3", "4"].map(said));
    let line = SessionLine::new(Value::Array(steps));
    line.fixture.place();
    let actor = line.activate(process_tools(&line));
    let body = serde_json::to_value(create(OPERATION)).unwrap();
    line.send(&actor, "create", Expectations::default(), body);
    line.submit(&actor, "cmd-1", "hello");
    actor.drive().await;
    let number = promote_job(&line, &actor, "call-20", script).await;
    (line, actor, number)
}

/// How many ended jobs the runner still keeps for the line.
async fn kept(actor: &LineActor<Host>) -> usize {
    let owner = actor.accepted_owner().unwrap();
    let ended = actor.job_terminals(&owner).await.unwrap();
    ended.unwrap_or_default().len()
}

/// The line restarts after the user's stop, before it has read what ended:
/// while idle, or as a turn that took the end settles. It still says once what
/// the user stopped, also when it watches no job, and the runner keeps no job.
#[test]
fn a_restart_forgets_neither_a_stop_nor_an_acknowledgement() {
    for (watches, takes) in [(false, false), (false, true), (true, false), (true, true)] {
        local(async move {
            let (line, actor, number) = line_with_a_job("sleep 30", [said("1")]).await;
            let watched = if watches { vec![number] } else { Vec::new() };
            actor.watch_jobs(watched).unwrap();
            let stopped = actor.stop_processes(None, false).await.unwrap();
            assert_eq!(stopped, line::jobs::Stopped::Accepted);
            actor.drop_session().await;
            drop(actor);

            let mut reset = line.activate_cut(process_tools(&line));
            if takes {
                let (actor, cut) = reset;
                line.submit(&actor, "cmd-2", "go on");
                actor.host().armed.borrow_mut().insert("before_settle");
                if let Either::Left(((), _)) = select(pin!(actor.drive()), cut).await {
                    panic!("the turn settled: {:?}", actor.host().reports);
                }
                actor.drop_session().await;
                drop(actor);
                reset = line.activate_cut(process_tools(&line));
            }
            let (actor, _) = reset;
            assert!(actor.take_alarm().unwrap().job_watch);
            actor.job_watch().await.unwrap();
            let told = sent(&actor, "line-user-stop:");
            assert_eq!(told.len(), 1, "{watches} {takes}: {told:?}");
            for command in ["cmd-3", "cmd-4"] {
                line.submit(&actor, command, "go on");
                actor.drive().await;
            }
            assert_eq!(sent(&actor, "line-user-stop:").len(), 1);
            assert_eq!(kept(&actor).await, 0, "{watches} {takes}");
        });
    }
}

/// The line restarts once the user's stop is on its way, before the runner
/// answers it. The next activation says what the user stopped.
#[test]
fn a_restart_during_a_stop_does_not_forget_it() {
    local(async {
        let (line, actor, _) = line_with_a_job("sleep 30", [said("1")]).await;
        let (sent_stop, stopping) = oneshot::channel();
        let mut sent_stop = Some(sent_stop);
        line.fixture
            .runner
            .passes
            .replace(Some(Box::new(move |frame| {
                if asks(frame, RunnerVerb::JobsStop) {
                    let _ = sent_stop.take().map(|sent| sent.send(()));
                }
                true
            })));
        let stop = Box::pin(actor.stop_processes(None, false));
        if let Either::Left((stopped, _)) = select(stop, stopping).await {
            panic!("the stop was answered: {stopped:?}");
        }
        // Long enough for the runner to end the process.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        actor.drop_session().await;
        drop(actor);

        let actor = line.activate(process_tools(&line));
        assert!(actor.take_alarm().unwrap().job_watch);
        actor.job_watch().await.unwrap();
        assert_eq!(sent(&actor, "line-user-stop:").len(), 1);
    });
}

/// Waits until the runner retains `count` ended jobs for `actor`.
async fn wait_kept(actor: &LineActor<Host>, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while kept(actor).await != count {
        assert!(
            std::time::Instant::now() < deadline,
            "expected {count} ended jobs"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Another turn arrives while the runner's answer to the job watch is on its
/// way — either still active when the answer lands, or already finished. In
/// neither case does the answer admit a wake turn; while active, the watch is
/// kept armed with `watched` intact.
#[test]
fn an_end_that_races_a_turn_does_not_wake_the_line() {
    for finished in [false, true] {
        local(async move {
            let (line, actor, number) = line_with_a_job("true", [said("1")]).await;
            actor.watch_jobs(vec![number]).unwrap();
            wait_kept(&actor, 1).await;
            actor.drop_session().await;
            drop(actor);
            let actor = line.activate(process_tools(&line));
            let (asked, asks) = oneshot::channel();
            let mut asked = Some(asked);
            line.fixture
                .runner
                .passes
                .replace(Some(Box::new(move |frame| {
                    if matches!(frame, HostFrame::JobTerminals { .. }) {
                        let _ = asked.take().map(|asked| asked.send(()));
                    }
                    true
                })));
            let watch = Box::pin(actor.job_watch());
            let watch = match select(watch, asks).await {
                Either::Left((watched, _)) => panic!("no read: {watched:?}"),
                Either::Right((_, watch)) => watch,
            };
            line.submit(&actor, "cmd-2", "go on");
            if finished {
                actor.drive().await;
                assert!(actor.state().unwrap().unwrap().turn.is_none());
                assert_eq!(watch.await.unwrap(), Watched::Idle);
                assert!(actor.state().unwrap().unwrap().turn.is_none());
            } else {
                assert_eq!(watch.await.unwrap(), Watched::Waiting);
                let turn = actor.state().unwrap().unwrap().turn.unwrap();
                assert_eq!(turn.command, "cmd-2");
                assert_eq!(actor.queue().unwrap().items, []);
                let record = actor.transaction(|p| journal::host(p)).unwrap();
                assert_eq!(record.watched, [number]);
                assert!(record.woken.is_empty(), "{record:?}");
                let now = actor.host().now_ms();
                actor.host().now.set(now + line::jobs::WATCH_CAP_MS);
                assert!(actor.take_alarm().unwrap().job_watch);
            }
        });
    }
}

/// A paused line admits no wake for an ended job, whether or not a follow-up is
/// held in the queue: it keeps the job in `watched` (not `woken`), keeps the
/// watch armed, and marks the warm session to reopen. Resuming without a held
/// follow-up wakes immediately; resuming a held follow-up lets that turn
/// consume the ended job without a separate wake turn.
#[test]
fn a_paused_line_keeps_its_watch_until_resumed_or_taken_by_the_next_turn() {
    for holds in [false, true] {
        local(async move {
            let (line, actor, number) = line_with_a_job("true", [said("1")]).await;
            actor.watch_jobs(vec![number]).unwrap();
            wait_kept(&actor, 1).await;
            if holds {
                line.submit(&actor, "cmd-2", "held prompt");
            }
            actor
                .transaction(|p| {
                    p.sql()
                        .run("INSERT OR IGNORE INTO line_drain VALUES(1,NULL)", &[])?;
                    Ok(())
                })
                .unwrap();
            let state = actor.state().unwrap().unwrap();
            assert!(state.paused);
            if holds {
                assert!(state.turn.as_ref().is_some_and(|t| t.held));
            }
            assert!(actor.holds_session());

            assert_eq!(actor.job_watch().await.unwrap(), Watched::Waiting);
            let record = actor.transaction(|p| journal::host(p)).unwrap();
            assert_eq!(record.watched, [number], "holds={holds}: {record:?}");
            assert!(record.woken.is_empty(), "holds={holds}: {record:?}");
            let state = actor.state().unwrap().unwrap();
            assert_eq!(
                state.turn.as_ref().map(|t| (t.command.as_str(), t.held)),
                holds.then_some(("cmd-2", true))
            );
            let now = actor.host().now_ms();
            actor.host().now.set(now + line::jobs::WATCH_CAP_MS);
            assert!(actor.take_alarm().unwrap().job_watch, "holds={holds}");

            assert!(actor.edit_queue(&line::QueueEdit::Resume).unwrap());
            if holds {
                actor.drive().await;
                let state = actor.state().unwrap().unwrap();
                assert!(state.turn.is_none(), "{state:?}");
                let record = actor.transaction(|p| journal::host(p)).unwrap();
                assert!(record.watched.is_empty(), "{record:?}");
                assert!(record.woken.is_empty(), "{record:?}");
                assert_eq!(kept(&actor).await, 0);
            } else {
                assert!(actor.take_alarm().unwrap().job_watch);
                assert_eq!(actor.job_watch().await.unwrap(), Watched::Woke);
                let record = actor.transaction(|p| journal::host(p)).unwrap();
                assert!(record.watched.is_empty(), "{record:?}");
                assert_eq!(record.woken, [number]);
                assert!(actor.state().unwrap().unwrap().turn.is_some());
            }
        });
    }
}

/// A held turn resumed before `job_watch` runs reopens the warm session,
/// delivers `<process_notice>` once for the process that exited while paused,
/// and leaves no trailing wake turn.
#[test]
fn a_held_turn_resumed_before_job_watch_delivers_ended_process_notice() {
    local(async {
        let start = json!({
            "finish": "tool_calls",
            "output": {
                "tool": {
                    "name": "process_session_start",
                    "arguments": {
                        "command": "i=0; while [ ! -e release ] && [ \"$i\" -lt 600 ]; do sleep 0.02; i=$((i + 1)); done; echo done",
                        "workdir": ".",
                        "login": false,
                        "tty": false,
                        "keep_stdin_open": false,
                        "yield_time_ms": 0,
                        "max_output_bytes": 8192
                    }
                }
            }
        });
        let line = SessionLine::new(Value::Array(vec![start, said("started"), said("resumed")]));
        line.fixture.place();
        let actor = line.activate(process_tools(&line));
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "start bg");
        actor.drive().await;
        assert!(actor.holds_session());
        assert_eq!(
            actor.transaction(|p| journal::host(p)).unwrap().watched,
            [1]
        );

        // Queue and hold a follow-up, then let the background process exit while
        // the warm session stays open and before `job_watch` ever runs.
        line.submit(&actor, "cmd-2", "held prompt");
        actor
            .transaction(|p| {
                p.sql()
                    .run("INSERT OR IGNORE INTO line_drain VALUES(1,NULL)", &[])?;
                Ok(())
            })
            .unwrap();
        std::fs::write(line.fixture.root.join("release"), "").unwrap();
        wait_kept(&actor, 1).await;
        assert!(actor.holds_session());

        // Resume before `job_watch` runs.
        assert!(actor.edit_queue(&line::QueueEdit::Resume).unwrap());
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(state.turn.is_none(), "{state:?}");
        let record = actor.transaction(|p| journal::host(p)).unwrap();
        assert!(record.watched.is_empty(), "{record:?}");
        assert!(record.woken.is_empty(), "{record:?}");
        assert_eq!(kept(&actor).await, 0);
        let history = actor.sessions().export_history(state.head).await.unwrap();
        let json = serde_json::to_string(history.segments()).unwrap();
        assert_eq!(json.matches("<process_notice ").count(), 1, "{json}");
        assert!(json.contains("id=\\\"p1\\\""), "{json}");
        assert!(json.contains("done"), "{json}");
        assert_eq!(actor.job_watch().await.unwrap(), Watched::Idle);
    });
}

/// A runner outage longer than `WATCH_MAX_FAILURES` stops ordinary wake
/// polling, but keeps pending user-stop notices and deferred acknowledgements
/// alive until the runner recovers.
#[test]
fn a_long_runner_outage_does_not_drop_user_stop_notices_or_kept_acks() {
    local(async {
        let (line, actor, number) = line_with_a_job("sleep 30", [said("1")]).await;
        actor.watch_jobs(vec![number]).unwrap();
        let stopped = actor.stop_processes(None, false).await.unwrap();
        assert_eq!(stopped, line::jobs::Stopped::Accepted);
        wait_kept(&actor, 1).await;
        assert!(
            actor
                .keeps_ack(&serde_json::json!({ "numbers": [number] }))
                .unwrap()
        );

        let runner = &line.fixture.runner;
        runner.sever.set(true);
        for attempt in 1..=(line::jobs::WATCH_MAX_FAILURES + 5) {
            assert_eq!(
                actor.job_watch().await.unwrap(),
                Watched::Waiting,
                "attempt {attempt}"
            );
            let now = actor.host().now_ms();
            actor.host().now.set(now + line::jobs::WATCH_CAP_MS);
            assert!(
                actor.take_alarm().unwrap().job_watch,
                "attempt {attempt} must keep watch armed"
            );
            let record = actor.transaction(|p| journal::host(p)).unwrap();
            assert!(record.user_stopped, "attempt {attempt}: {record:?}");
            if attempt >= line::jobs::WATCH_MAX_FAILURES {
                assert!(record.watched.is_empty(), "attempt {attempt}: {record:?}");
            }
        }
        assert_eq!(sent(&actor, "line-user-stop:"), Vec::<String>::new());
        assert_eq!(*actor.kept_acks.borrow(), [number].into());

        // Once the runner returns, the stop notice is published and the kept
        // acknowledgement is delivered.
        runner.sever.set(false);
        assert_eq!(kept(&actor).await, 1);
        assert_eq!(actor.job_watch().await.unwrap(), Watched::Waiting);
        assert_eq!(sent(&actor, "line-user-stop:").len(), 1);
        assert_eq!(kept(&actor).await, 0);
        assert_eq!(actor.job_watch().await.unwrap(), Watched::Idle);
        let record = actor.transaction(|p| journal::host(p)).unwrap();
        assert!(!record.user_stopped, "{record:?}");
    });
}

/// The user's stop starts while the runner answers a read, which does not show
/// the process ended, or fails as the last one the watch allows. The line reads
/// again.
#[test]
fn a_stop_outlives_a_read_that_does_not_show_it() {
    for fails in [false, true] {
        local(async move {
            let (line, actor, _) = line_with_a_job("sleep 30", [said("1")]).await;
            let runner = &line.fixture.runner;
            // No job is p99, but the line reads its ends after any stop.
            let other = format!("{}:p99", actor.session_owner().unwrap().line);
            let refused = actor.stop_processes(Some(&other), false).await.unwrap();
            assert_eq!(refused, line::jobs::Stopped::Refused);
            let failed = actor.transaction(|protocol| {
                let mut record = line::runner::host(protocol)?;
                record.watch_failures = line::jobs::WATCH_MAX_FAILURES - 1;
                line::runner::set_host(protocol, &record)
            });
            failed.unwrap();
            runner.late.set(true);
            let stop = async {
                if fails {
                    // This stop fails with the read, so the user stops again.
                    runner
                        .channels
                        .borrow()
                        .iter()
                        .for_each(|link| link.close());
                    let failed = actor.stop_processes(None, false).await.unwrap();
                    assert_eq!(failed, line::jobs::Stopped::Refused);
                }
                actor.stop_processes(None, false).await
            };
            let (read, stopped) = futures_util::future::join(actor.job_watch(), stop).await;
            assert_eq!(stopped.unwrap(), line::jobs::Stopped::Accepted);
            assert_eq!(sent(&actor, "line-user-stop:"), Vec::<String>::new());
            assert_eq!(read.unwrap(), Watched::Waiting);
            assert_eq!(actor.job_watch().await.unwrap(), Watched::Idle);
            assert_eq!(sent(&actor, "line-user-stop:").len(), 1);
        });
    }
}

/// A turn waits for a process as the user stops it, takes its end and ends
/// itself before the line could read who stopped it. Then the runner is out of
/// reach for the read, and again for the acknowledgement. With no other prompt
/// the line says it once, and the runner forgets the process, whose end wakes no
/// line that watches another one. Nothing reads while the stop is on its way,
/// and no turn waits for a read.
#[test]
fn a_turn_that_takes_a_stopped_process_does_not_hide_who_stopped_it() {
    for stops in [true, false] {
        local(async move {
            let wait = |id: u32, ms: u32| {
                let wait = json!({"session_id": id, "wait_for_exit": true, "yield_time_ms": ms,
                    "max_output_bytes": 8192, "max_output_records": 100});
                json!({"finish": "tool_calls",
                    "output": {"tool": {"name": "process_session_poll", "arguments": wait}}})
            };
            // The session acknowledges the first end while the turn still runs.
            let waits = [wait(1, 30_000), wait(2, 500)];
            let script = if stops { "sleep 30" } else { "sleep 2" };
            let (line, actor, number) = line_with_a_job(script, waits).await;
            promote_sleeper(&line, &actor, "call-21").await;
            // The session that waits finds the job as it opens.
            actor.drop_session().await;
            drop(actor);
            let actor = line.activate(process_tools(&line));
            let runner = &line.fixture.runner;
            let asked = Rc::new(Cell::new((0, 0)));
            let cut = Rc::new(Cell::new(false));
            let (seen, cuts, relay) = (Rc::clone(&asked), Rc::clone(&cut), Rc::clone(runner));
            runner.passes.replace(Some(Box::new(move |frame| {
                let (lists, ends) = seen.get();
                let lists = lists + u32::from(asks(frame, RunnerVerb::JobsSnapshot));
                let read = matches!(frame, HostFrame::JobTerminals { .. });
                seen.set((lists, ends + u32::from(read)));
                relay.sever.set(read && cuts.get());
                true
            })));
            line.submit(&actor, "cmd-2", "wait for it");
            let stop = async {
                // The session's opening asks for one list, the wait for more.
                for _ in 0..1000 {
                    if asked.get().0 >= 3 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                assert!(asked.get().0 >= 3, "the turn does not wait");
                if stops {
                    let process = format!("{}:p{number}", actor.session_owner().unwrap().line);
                    let stop = actor.stop_processes(Some(&process), false);
                    let (stopped, read) = futures_util::future::join(stop, actor.job_watch()).await;
                    assert_eq!(stopped.unwrap(), line::jobs::Stopped::Accepted);
                    assert_eq!(read.unwrap(), Watched::Waiting);
                }
            };
            futures_util::future::join(actor.drive(), stop).await;
            let state = actor.state().unwrap().unwrap();
            assert!(state.turn.is_none(), "{:?}", actor.host().reports);
            assert_eq!(asked.get().1, 0);

            let watch = async || {
                let host = actor.host();
                host.now.set(host.now.get() + line::jobs::WATCH_CAP_MS);
                assert!(actor.take_alarm().unwrap().job_watch);
                actor.job_watch().await.unwrap()
            };
            for (before, after) in [(true, false), (false, true)] {
                runner.sever.set(before);
                cut.set(after);
                assert_eq!(watch().await, Watched::Waiting);
            }
            runner.sever.set(false);
            cut.set(false);
            let told = sent(&actor, "line-user-stop:");
            assert_eq!(told.len(), usize::from(stops), "{told:?}");
            if stops {
                // The other process wakes the line before that acknowledgement.
                actor.stop_processes(None, false).await.unwrap();
                assert_eq!(watch().await, Watched::Woke);
                actor.drive().await;
                assert_eq!(watch().await, Watched::Waiting);
                assert_eq!(watch().await, Watched::Idle);
                assert_eq!(sent(&actor, "line-user-stop:").len(), 2);
            }
            assert_eq!(kept(&actor).await, 0);
        });
    }
}

/// A process ends by itself just before the user's stop reaches it, and the
/// next job list is lost. The user did not stop it, so nothing says so.
#[test]
fn a_process_that_ended_before_the_stop_is_not_called_stopped() {
    for every in [true, false] {
        local(async move {
            let line = shell_line(steps(&[])).await;
            let actor = line.activate(line.current());
            line.submit(&actor, "cmd-2", "count once");
            actor.drive().await;
            // Runs until the stop is on its way, for at most 30 seconds.
            let script = "i=0; while [ ! -e release ] && [ \"$i\" -lt 600 ]; do sleep 0.05; \
                          i=$((i + 1)); done; echo > ended";
            let number = promote_job(&line, &actor, "call-20", script).await;
            actor.watch_jobs(vec![number]).unwrap();

            let root = line.fixture.root.clone();
            let mut stopped = false;
            line.fixture
                .runner
                .passes
                .replace(Some(Box::new(move |frame| {
                    if asks(frame, RunnerVerb::JobsStop) || asks(frame, RunnerVerb::ProcessStop) {
                        stopped = true;
                        std::fs::write(root.join("release"), "").unwrap();
                        let by = std::time::Instant::now() + std::time::Duration::from_secs(20);
                        while !root.join("ended").exists() {
                            assert!(std::time::Instant::now() < by, "the process runs on");
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        // Long enough for the runner to see the process gone.
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                    !(stopped && asks(frame, RunnerVerb::JobsSnapshot))
                })));
            let process = format!("{}:p{number}", actor.session_owner().unwrap().line);
            let process = (!every).then_some(process.as_str());
            actor.stop_processes(process, false).await.unwrap();
            assert_eq!(actor.job_watch().await.unwrap(), Watched::Woke);
            let told = sent(&actor, "line-user-stop:");
            assert_eq!(told, Vec::<String>::new(), "{every}");
        });
    }
}

#[test]
fn a_stop_does_not_wait_behind_a_running_tool_call() {
    local(async {
        let line = shell_line(steps(&[])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        // A tool call holds the keyed calls' turn for as long as it runs.
        let _tool_call = actor.keyed_gate.lock().await;
        let stopped = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            actor.stop_processes(None, false),
        )
        .await
        .expect("the user's stop is not queued behind the tool call");
        assert_eq!(stopped.unwrap(), line::jobs::Stopped::Accepted);
    });
}

#[test]
fn an_interrupting_stop_cancels_the_running_turn() {
    local(async {
        let gate = GateHandle::new();
        let held = json!({"gate": gate.script(), "output": {"text": "never"}});
        let line = shell_line(steps(&[held])).await;
        let actor = line.activate(line.current());
        line.submit(&actor, "cmd-2", "count once");
        actor.drive().await;
        line.submit(&actor, "cmd-3", "wait");
        let interrupt = async {
            tokio::time::timeout(std::time::Duration::from_secs(20), gate.entered())
                .await
                .expect("the turn reached its model call");
            // The drive records the turn's control once it published the
            // turn's acceptance.
            let mut control = None;
            for _ in 0..500 {
                control = actor
                    .running
                    .borrow()
                    .as_ref()
                    .map(|(_, control)| control.clone());
                if control.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let control = control.expect("a running turn");
            let stopped = actor.stop_processes(None, true).await.unwrap();
            assert_eq!(stopped, line::jobs::Stopped::Accepted);
            assert!(control.is_cancelled(), "the stop cancelled the turn");
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(actor.drive(), interrupt),
        )
        .await
        .expect("the cancelled turn settles");
        let state = actor.state().unwrap().unwrap();
        assert!(state.turn.is_none(), "{state:?}");
    });
}

/// When the line's owner renewal fires next.
fn renewal_at(actor: &LineActor<Host>) -> Option<i64> {
    actor
        .transaction(|protocol| {
            Ok(protocol.sql().optional(
                concat!(
                    "SELECT ",
                    crate::sql_i64!("deadline"),
                    " FROM object_protocol_timer WHERE kind='owner_renewal'"
                ),
                &[],
                |row| row.i64(0),
            )?)
        })
        .unwrap()
}

/// A shell line whose follow-up turn ran and settled, its session
/// still open, and whose idle renewal then gave its runner channel back:
/// the next turn is warm.
async fn warm_line(extra: &[Value]) -> (SessionLine, LineActor<Host>) {
    let line = shell_line(steps(extra)).await;
    let actor = line.activate(line.current());
    line.submit(&actor, "cmd-2", "count once");
    actor.drive().await;
    assert!(actor.state().unwrap().unwrap().turn.is_none());
    actor.renew().await;
    assert!(
        actor.runner_owner().is_none(),
        "the idle line kept its channel"
    );
    assert!(actor.session.borrow().is_some(), "the session went cold");
    (line, actor)
}

#[test]
fn a_warm_turn_reaches_its_model_before_its_channel_opens_and_gives_it_back_when_idle() {
    local(async {
        let gate = GateHandle::new();
        let warm = json!({"gate": gate.script(), "output": {"text": "warm"}});
        let (line, actor) = warm_line(&[warm]).await;
        let runner = &line.fixture.runner;
        let (open, hold) = oneshot::channel();
        *runner.hold.borrow_mut() = Some(hold);
        let (opens, channels) = (runner.opens.get(), runner.channels.borrow().len());
        line.submit(&actor, "cmd-3", "warm");
        let started = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered())
                .await
                .expect("the model started while the channel was still opening");
            assert_eq!(runner.opens.get(), opens + 1, "the turn opened no channel");
            assert_eq!(runner.channels.borrow().len(), channels);
            assert!(actor.runner_owner().is_none());
            gate.release();
            let _ = open.send(());
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(actor.drive(), started),
        )
        .await
        .expect("the warm turn settles");
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        // The turn called no tool, yet settled holding the channel it
        // opened, and gives it back at the idle release, not a third of a
        // lease later.
        assert_eq!(runner.opens.get(), opens + 1);
        assert!(actor.runner_owner().is_some(), "{:?}", actor.host().reports);
        assert_eq!(
            renewal_at(&actor),
            Some(actor.host().now.get() + super::super::super::IDLE_RELEASE_MS)
        );
        actor.renew().await;
        assert!(actor.runner_owner().is_none());
        assert!(
            runner
                .channels
                .borrow()
                .iter()
                .all(|channel| channel.closed.get())
        );
    });
}

#[test]
fn a_tool_call_in_a_warm_turn_takes_the_channel_its_turn_is_opening() {
    local(async {
        let shell: Vec<Value> = serde_json::from_str(SHELL_STEPS).unwrap();
        let (line, actor) =
            warm_line(&[shell[1].clone(), json!({"output": {"text": "again"}})]).await;
        let runner = &line.fixture.runner;
        let (open, hold) = oneshot::channel();
        *runner.hold.borrow_mut() = Some(hold);
        let (opens, channels) = (runner.opens.get(), runner.channels.borrow().len());
        line.submit(&actor, "cmd-3", "count again");
        // The tool call comes while the channel is still opening.
        let slow = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = open.send(());
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(actor.drive(), slow),
        )
        .await
        .expect("the warm turn settles");
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        assert_eq!(line.fixture.runs(), 2, "{:?}", actor.host().reports);
        assert_eq!(
            runner.opens.get(),
            opens + 1,
            "the tool call opened another"
        );
        assert_eq!(runner.channels.borrow().len(), channels + 1);
        let calls = journal_calls(&actor);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls.iter().all(|call| call.acked && call.consumed),
            "{calls:?}"
        );
        actor.renew().await;
        assert!(
            runner
                .channels
                .borrow()
                .iter()
                .all(|channel| channel.closed.get())
        );
    });
}

/// A warm turn whose runner has no free channel still starts at once: its
/// tool call waits for a channel, as the turn would have before it started,
/// and runs once one frees.
#[test]
fn a_tool_call_in_a_warm_turn_waits_for_a_free_channel() {
    local(async {
        let shell: Vec<Value> = serde_json::from_str(SHELL_STEPS).unwrap();
        let (line, actor) =
            warm_line(&[shell[1].clone(), json!({"output": {"text": "again"}})]).await;
        let runner = &line.fixture.runner;
        runner.busy.set(true);
        line.submit(&actor, "cmd-3", "count again");
        let free = async {
            tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
            assert_eq!(line.fixture.runs(), 1, "the tool ran without a channel");
            runner.busy.set(false);
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(actor.drive(), free),
        )
        .await
        .expect("the warm turn settles");
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        assert_eq!(line.fixture.runs(), 2, "{:?}", actor.host().reports);
        let calls = journal_calls(&actor);
        assert!(
            calls.iter().all(|call| call.acked && call.consumed),
            "{calls:?}"
        );
        actor.renew().await;
        assert!(actor.runner_owner().is_none());
    });
}

/// A root submission of `kind` for the line's root node, targeting
/// `target` where it names a turn.
fn root_command(
    command: &str,
    text: &str,
    kind: crate::hosted::sessions::projector::SubmissionKind,
    target: Option<&str>,
) -> Value {
    use crate::hosted::product::{CommandEffect, RootCommandSubmission};
    use crate::orchestration::tree::{AgentCommand, AgentCommandKind};
    serde_json::to_value(CommandEffect {
        line_id: line_id(),
        expected_locator: None,
        expected_attempt: None,
        command: AgentCommand::intent(
            command,
            "root",
            None,
            AgentCommandKind::RootBatch,
            text,
            Vec::new(),
        ),
        root: Some(RootCommandSubmission {
            session_id: "session".into(),
            kind,
            target_turn_id: target.map(str::to_owned),
            queue: None,
        }),
    })
    .unwrap()
}

/// Whether the line accepted `command` (it records only what it accepts).
fn accepted_command(actor: &LineActor<Host>, command: &str) -> bool {
    actor
        .transaction(|protocol| {
            Ok(protocol.sql().optional(
                "SELECT command FROM line_command WHERE command=?1",
                &[crate::hosted::cloud::sql::Bind::Text(command)],
                |row| Ok(row.text(0)?.to_owned()),
            )?)
        })
        .unwrap()
        .is_some()
}

/// A new line's first prompt waits for a free runner channel. A follow-up
/// the user queues during that wait runs after the prompt, and a steer sent
/// the moment the line leaves the wait and records the prompt's turn
/// reaches the runtime: it joins that turn, or, when the turn ended first,
/// the runtime refuses it and the tree hears so. The line never loses track
/// of it and never wedges retrying it.
#[test]
fn a_steer_as_a_new_line_leaves_its_channel_wait_reaches_the_runtime() {
    use crate::hosted::sessions::projector::SubmissionKind;
    local(async {
        let gate = GateHandle::new();
        let line = SessionLine::new(json!([
            {"gate": gate.script(), "output": {"text": "first"}},
            {"output": {"text": "steered"}},
            {"output": {"text": "followed"}},
            {"output": {"text": "spare"}}
        ]));
        line.fixture.place();
        let environment = ExecutionEnvironment::host(
            ExecutionEnvironmentScope::Run(
                RunId::from_str("00000000-0000-0000-0000-000000000018").unwrap(),
            ),
            &line.fixture.root,
            ".",
            ExecutionEnvironmentConfig::default(),
        )
        .unwrap();
        let sessions = plakous::tools::runner::line_sessions(
            &environment,
            &plakous::tools::runner::job_capacity(8),
        )
        .unwrap();
        let direct = Arc::new(InProcess {
            environment,
            sessions,
        });
        let pool = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let actor = line.activate(line.on_runner(&direct, Some(&pool)));
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        // Every channel of the runner is in use: the new line waits.
        line.fixture.runner.busy.set(true);
        line.send(
            &actor,
            "cmd-1",
            Expectations::default(),
            root_command("cmd-1", "hello", SubmissionKind::RootStart, None),
        );
        actor.drive().await;
        let state = actor.state().unwrap().unwrap();
        assert!(!state.created, "{state:?}");
        assert!(state.turn.as_ref().is_some_and(|turn| turn.turn.is_none()));
        let now = actor.host().now.get();
        assert_eq!(drive_at(&actor), Some(now + line::RUNNER_BUSY_RETRY_MS));
        // The user queues a follow-up while the prompt waits.
        line.send(
            &actor,
            "cmd-2",
            Expectations::default(),
            root_command(
                "cmd-2",
                "then this",
                SubmissionKind::RootStart,
                Some("queue"),
            ),
        );
        assert!(accepted_command(&actor, "cmd-2"));

        // A channel frees and the paced drive starts the prompt; the user
        // steers it as soon as its turn is recorded.
        line.fixture.runner.busy.set(false);
        actor.host().now.set(now + line::RUNNER_BUSY_RETRY_MS);
        let steer = async {
            let turn = loop {
                let recorded = actor
                    .state()
                    .unwrap()
                    .and_then(|state| state.turn)
                    .filter(|turn| turn.command == "cmd-1")
                    .and_then(|turn| turn.turn);
                if let Some(turn) = recorded {
                    break turn;
                }
                tokio::task::yield_now().await;
            };
            line.send(
                &actor,
                "steer-1",
                Expectations::default(),
                root_command(
                    "steer-1",
                    "pivot",
                    SubmissionKind::SendNowSteer,
                    Some(&turn),
                ),
            );
            assert!(accepted_command(&actor, "steer-1"), "the steer was refused");
            gate.release();
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures_util::future::join(actor.drive(), steer),
        )
        .await
        .expect("the prompt and its steer settle");
        tokio::time::timeout(std::time::Duration::from_secs(30), actor.drive())
            .await
            .expect("the follow-up settles");
        let state = actor.state().unwrap().unwrap();
        assert!(
            state.turn.is_none(),
            "{state:?}: {:?}",
            actor.host().reports
        );
        assert_eq!(failures(&actor), None, "{:?}", actor.host().reports);
        // The steer joined the prompt's turn (a third model call), or the
        // runtime refused it because that turn had ended, and the tree
        // hears that refusal from the feed. Either way it never comes back
        // as a turn under an id the runtime already holds.
        let calls = line.script.cursor.load(std::sync::atomic::Ordering::SeqCst) - 1;
        let refused = actor
            .transaction(|protocol| protocol.pending(TREE, 64))
            .unwrap()
            .iter()
            .any(|frame| {
                frame.body.to_string().contains(
                    r#"{"command_rejected":{"command_id":"steer-1","error":"wrong_phase","kind":"steer"}}"#,
                )
            });
        assert!(
            calls == 3 || (calls == 2 && refused),
            "{calls} model calls, refused: {refused}: {:?}",
            actor.host().reports
        );
        drop(actor);
        pool.shutdown_background();
    });
}

/// A line binds only to the machine its node was placed on: once the
/// deployment pairs the line's runner name with another machine, the line
/// refuses the route rather than run its tools there.
#[test]
fn a_runner_name_repaired_to_another_machine_is_refused_its_line() {
    use crate::hosted::cloud::tree::LineControl;

    local(async {
        for (placed_on, admitted) in [(MACHINE, true), ("another-machine", false)] {
            let line = SessionLine::new(json!([]));
            let actor = line.activate(line.current());
            let mut control = create(OPERATION);
            let LineControl::Create { node, runner, .. } = &mut control else {
                unreachable!()
            };
            node.placement.runner_id = Some(placed_on.to_owned());
            *runner = Some("fake".to_owned());
            let body = serde_json::to_value(control).unwrap();
            line.send(&actor, "create", Expectations::default(), body);
            let placement = actor
                .transaction(|protocol| journal::placement(protocol))
                .unwrap()
                .unwrap();
            assert_eq!(placement.machine.as_deref(), Some(placed_on));
            let connected = actor.runner_link().await;
            assert_eq!(
                connected.is_ok(),
                admitted,
                "{placed_on}: {:?}",
                connected.err()
            );
        }
    });
}

/// The bodies of the line's pending messages to its tree whose ID starts
/// with `prefix`.
fn sent(actor: &LineActor<Host>, prefix: &str) -> Vec<String> {
    actor
        .transaction(|protocol| protocol.pending(TREE, 1024))
        .unwrap()
        .into_iter()
        .filter(|frame| frame.msg_id.starts_with(prefix))
        .map(|frame| frame.body.to_string())
        .collect()
}

/// A manual compaction whose summary fails tells the tree its diagnostic
/// once, under the compaction's operation.
#[test]
fn a_failed_manual_compaction_tells_the_tree_why() {
    local(async {
        let line = SessionLine::scripted(json!({
            "fold": "fail",
            "steps": [{"output": {"text": "one"}}, {"output": {"text": "two"}},
                {"output": {"text": "three"}}]
        }));
        line.fixture.place();
        let actor = line.activate(line.current());
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        for (command, text) in [("cmd-1", "one"), ("cmd-2", "two"), ("cmd-3", "three")] {
            line.submit(&actor, command, text);
            actor.drive().await;
        }
        actor.request_compaction("compact:a").unwrap();
        actor.drive().await;
        assert_eq!(
            actor.compactions().unwrap(),
            vec![("compact:a".to_owned(), Some("failed".to_owned()))],
            "{:?}",
            actor.host().reports
        );
        let notices = sent(&actor, "line-compaction-failed:compact:a");
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].contains("compaction failed: ")
                && notices[0].contains("scripted fold failure"),
            "{notices:?}"
        );
    });
}

/// A turn's own compaction whose summary fails tells the tree its
/// diagnostic, under the compaction's workflow.
#[test]
fn a_failed_turn_compaction_tells_the_tree_why() {
    local(async {
        let round = json!({"output": {"tool": {"name": "loopback_effect", "arguments": {}}},
            "finish": "tool_calls", "usage": {}});
        let mut steps = vec![round; 6];
        steps.push(json!({"output": {"text": "done"}, "usage": {}}));
        let line = SessionLine::scripted(json!({
            "maximum_projected_input": 40_000,
            "scheduled_compaction": true,
            "content_sensitive_projection": true,
            "tool_result_bytes": 20_000,
            "fold": "fail",
            "steps": steps
        }));
        line.fixture.place();
        let actor = line.activate(line.current());
        let body = serde_json::to_value(create(OPERATION)).unwrap();
        line.send(&actor, "create", Expectations::default(), body);
        line.submit(&actor, "cmd-1", "grow");
        actor.drive().await;
        let notices = sent(&actor, "line-compaction-failed:");
        assert!(!notices.is_empty(), "{:?}", actor.host().reports);
        assert!(
            notices
                .iter()
                .all(|notice| notice.contains("compaction failed: ")),
            "{notices:?}"
        );
    });
}

#[test]
fn deferred_configuration_returns_the_discovery_channel() {
    local(async {
        let line = SessionLine::new(steps(&[]));
        line.fixture.place();
        let actor = line.activate(Box::new(|tools| {
            assert!(tools.runner.is_some());
            Err(ConfigureFailure::Transient("offline".into()))
        }));
        line.send(
            &actor,
            "create",
            Expectations::default(),
            serde_json::to_value(create(OPERATION)).unwrap(),
        );
        actor.drive().await;
        assert!(actor.link.borrow().is_none());
        assert!(drive_at(&actor).is_some());
    });
}

#[test]
fn reopening_for_stop_does_not_erase_operation_backoff() {
    local(async {
        let line = shell_line(steps(&[])).await;
        let actor = line.activate(line.current());
        actor
            .transaction(|p| line::back_off(p, "busy", 100))
            .unwrap();
        actor.open_session_for_stop().await;
        assert!(actor.session_owner().is_some());
        assert_eq!(failures(&actor), Some(1));
    });
}

/// The line's agent with the process tools over the line's runner.
fn process_tools(line: &SessionLine) -> Build {
    let script = Rc::clone(&line.script);
    Box::new(move |tools: RunnerTools| {
        let runner = tools.runner.expect("runner tools");
        let process = Arc::new(plakous::tools::ProcessSessionTools::posix_sh().unwrap());
        let mut tools = process.registrations().unwrap();
        tools.sort_by_key(|tool| tool.definition().name().as_str().to_owned());
        let backend = RunnerBackend::new(runner.descriptor, runner.link).unwrap();
        Ok(plakous::agent::select_runner_backend(
            script.builder_with(
                Path::new(&runner.placement.root),
                Arc::clone(&script.plan),
                tools,
            ),
            Arc::new(backend.validated()),
        )
        .job_host(Arc::new(plakous::tools::LocalJobHost::new())))
    })
}

/// How the line's one turn ended, and what its call number `call` has stored
/// for the model, if anything.
async fn turn_end(
    actor: &LineActor<Host>,
    call: usize,
) -> (plakous::sessions::feed::FeedTurnOutcome, Option<String>) {
    use crate::hosted::cloud::call_detail::CanonicalRead;
    use plakous::sessions::feed::{FeedCursor, FeedFact, FeedPage, FeedPageRequest, FeedRecord};

    let session = actor.state().unwrap().unwrap().head.session_id();
    let request = FeedPageRequest::after(FeedCursor::start(session));
    let Ok(FeedPage::Records { records, .. }) = actor.sessions().feed_page(request).await else {
        panic!("the feed is not readable")
    };
    let (mut calls, mut end) = (Vec::<CallId>::new(), None);
    for fact in records.iter().flat_map(FeedRecord::facts) {
        match fact {
            FeedFact::HistoryAppended { tool_results, .. } => calls.extend(tool_results),
            FeedFact::TurnTerminal { outcome, .. } => end = Some(*outcome),
            _ => {}
        }
    }
    let mut stored = None;
    if let Some(call) = calls.get(call) {
        let read = line::ops::read_call_detail(actor, &call.to_string()).await;
        let CanonicalRead::Found { output, .. } = read.unwrap() else {
            panic!("the call's result is not readable")
        };
        stored = Some(output);
    }
    (end.expect("the turn ended"), stored)
}

/// The user stops a command that runs, or the wait for output after input
/// that was delivered. The model reads that its call was cancelled, not that
/// nothing ran, and the turn ends with nothing to recover. When instead the
/// reply of a poll already sent is lost with its channel, that failure stands:
/// the turn needs recovery.
#[test]
fn a_command_stopped_while_it_runs_is_reported_cancelled() {
    use plakous::sessions::feed::FeedTurnOutcome;

    let call = |name: &str, arguments: Value| {
        json!({"output": {"tool": {"name": name, "arguments": arguments}},
            "finish": "tool_calls"})
    };
    let start = |command: &str, yield_time_ms: u64| {
        call(
            "process_session_start",
            json!({"command": command, "workdir": ".", "login": false, "tty": false,
                "keep_stdin_open": true, "yield_time_ms": yield_time_ms, "max_output_bytes": 8192}),
        )
    };
    let write = json!({"session_id": 1, "input": "typed\n", "disposition": "keep_open",
        "yield_time_ms": 30_000});
    let started = vec![start("echo typed > proof; exec sleep 60", 60_000)];
    let written = vec![
        start("exec cat > proof", 250),
        call("process_session_write", write),
    ];
    for (steps, lose_poll_after) in [
        (started.clone(), None),
        (written.clone(), None),
        (started, Some(RunnerVerb::ProcessStart)),
        (written, Some(RunnerVerb::ProcessWrite)),
    ] {
        local(async move {
            let stopped = steps.len() - 1;
            let line = SessionLine::new(Value::from(steps));
            line.fixture.place();
            let runner = &line.fixture.runner;
            runner.lose_poll_after.set(lose_poll_after);
            let actor = line.activate(process_tools(&line));
            let body = serde_json::to_value(create(OPERATION)).unwrap();
            line.send(&actor, "create", Expectations::default(), body);
            line.submit(&actor, "cmd-1", "run it");
            let proof = line.fixture.root.join("proof");
            let stop = async {
                while actor.running.borrow().is_none()
                    || runner.lose_poll_after.get().is_some()
                    || !std::fs::read_to_string(&proof).is_ok_and(|text| text == "typed\n")
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let control = actor.running.borrow().as_ref().unwrap().1.clone();
                control.request_cancel().await.unwrap();
            };
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                futures_util::future::join(actor.drive(), stop),
            )
            .await
            .expect("the command runs and its stopped turn settles");
            let (end, stored) = turn_end(&actor, stopped).await;
            if lose_poll_after.is_none() {
                assert!(matches!(end, FeedTurnOutcome::Cancelled { .. }), "{end:?}");
                assert_eq!(
                    stored.as_deref(),
                    Some("tool invocation failed: execution environment operation was cancelled")
                );
            } else {
                assert!(
                    matches!(end, FeedTurnOutcome::RecoveryRequired),
                    "{end:?}: {stored:?}"
                );
                assert_eq!(stored, None);
            }
        });
    }
}
