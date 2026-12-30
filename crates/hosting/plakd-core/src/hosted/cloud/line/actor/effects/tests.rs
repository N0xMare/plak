//! The line's runner calls against the real runner service, as the native
//! backend and process sessions make them: the class mapping, every cut
//! around a keyed call, a successor's newer-owner adoption, a restarted
//! runner, a lost acknowledgement, per-connection request IDs and the
//! foreground cleanup of a settled call.

#![expect(
    clippy::redundant_closure,
    reason = "a function path cannot name the transaction's higher-ranked lifetime"
)]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use futures_channel::{mpsc, oneshot};
use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use plakd_runner::{RunnerIdentity, RunnerOptions, RunnerService};
use plakous::agent::AgentBuilder;
use plakous::model::{
    AttemptId, BranchId, CallId, CancellationToken, Digest, DigestDomain, LineId, RunId,
};
use plakous::runner::protocol::frame::decode;
use plakous::runner::protocol::{HostFrame, LineOwner, VersionTriple};
use plakous::sessions::{AgentSessions, OpenedSession, SessionBackend};
use plakous::tools::runner::{
    RunnerBackend, RunnerCall, RunnerCallFuture, RunnerClass, RunnerExtension, RunnerFailure,
    RunnerLink, RunnerSessions, RunnerVerb, ServeFailure, ServeFuture, runner_descriptor,
    runner_environment_validated,
};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
    JoinedProcessCommand, JoinedProcessStartRequest, JoinedProcessTerminalMode,
    LiteralProcessIntent, LiteralProcessRequest, OperationClass, OperationContext, RunnerId,
    ToolExecutorId,
};
use rusqlite::Connection;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::super::{
    ConfigureFailure, HostError, LineActor, LineCut, LineHost, LocalFuture, SeedFailure, SetupTimes,
};
use crate::hosted::cloud::line::link::{LineRunnerLink, RunnerTools, wire_owner};
use crate::hosted::cloud::line::{self, LineBinding, runner as journal, sources};
use crate::hosted::cloud::runner::{
    RunnerBusy, RunnerChannel, RunnerHost, RunnerPin, RunnerRoute, hex,
};
use crate::hosted::cloud::sql::{Database as _, NativeDatabase, Sql as _};
use crate::hosted::cloud::tree::{HistorySeed, LineDeltas};
use crate::hosted::cloud::{Delivery, Envelope};

const MACHINE: &str = "fixture-machine";

fn version() -> VersionTriple {
    VersionTriple::current("w18-test", "debug")
}

fn service(root: &Path) -> RunnerService {
    service_with(root, true)
}

/// The runner service, answering instruction reads when `instructions`.
fn service_with(root: &Path, instructions: bool) -> RunnerService {
    service_options(root, instructions, None)
}

/// The runner service, recording accepted owners in `floors` when given.
fn service_options(root: &Path, instructions: bool, floors: Option<&Path>) -> RunnerService {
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
            extension: instructions.then(|| Arc::new(Instructions) as Arc<dyn RunnerExtension>),
            floors: floors.map(|path| Arc::new(plakd_runner::FileOwnerFloors::open(path).unwrap())),
            ..RunnerOptions::default()
        },
    )
    .unwrap()
}

/// Answers instruction reads from this process's filesystem, in the wire
/// the runner's own extension speaks.
struct Instructions;

impl RunnerExtension for Instructions {
    fn serve(&self, verb: RunnerVerb, payload: serde_json::Value) -> ServeFuture {
        let answer = (verb == RunnerVerb::ReadInstructions)
            .then(|| instruction_answer(&payload))
            .flatten();
        Box::pin(std::future::ready(answer.ok_or(ServeFailure::Unsupported)))
    }
}

fn instruction_answer(question: &serde_json::Value) -> Option<serde_json::Value> {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

    use plakous::prompts::instructions::{
        DirectoryAnswer, InstructionChainEntry, InstructionSourceReader as _,
        LocalInstructionSourceReader, SourceFile, SourceResolution,
    };
    use serde_json::json;

    let bytes = |value: &serde_json::Value| plakous::tools::runner::unhex(value.as_str()?).ok();
    let file = |file: &SourceFile| match file {
        SourceFile::Bytes(content) => json!({ "answer": "bytes", "bytes": hex(content) }),
        SourceFile::Missing => json!({ "answer": "missing" }),
        SourceFile::NotRegular => json!({ "answer": "not_regular" }),
        _ => json!({ "answer": "unreadable" }),
    };
    let reader = LocalInstructionSourceReader;
    let path = PathBuf::from(std::ffi::OsString::from_vec(bytes(question.get("path")?)?));
    Some(match question.get("op")?.as_str()? {
        "canonicalize" => match reader.canonicalize(&path).ok()? {
            SourceResolution::Resolved(resolved) => {
                json!({ "answer": "resolved", "path": hex(resolved.as_os_str().as_bytes()) })
            }
            SourceResolution::NotFound => json!({ "answer": "not_found" }),
            SourceResolution::Unresolvable => json!({ "answer": "unresolvable" }),
        },
        "anchored_directory" => match reader.anchored_directory(&path).ok()? {
            DirectoryAnswer::Directory => json!({ "answer": "directory" }),
            _ => json!({ "answer": "not_directory" }),
        },
        "read_instruction_chain" => {
            let components = question
                .get("components")?
                .as_array()?
                .iter()
                .map(|component| bytes(component).map(std::ffi::OsString::from_vec))
                .collect::<Option<Vec<_>>>()?;
            let limit = usize::try_from(question.get("limit")?.as_u64()?).ok()?;
            let entries: Vec<_> = reader
                .read_instruction_chain(&path, &components, limit)
                .ok()?
                .iter()
                .map(|entry| match entry {
                    InstructionChainEntry::File(found) => {
                        json!({ "answer": "file", "file": file(found) })
                    }
                    InstructionChainEntry::Unopened(_) => json!({
                        "answer": "unopened", "refusal": { "answer": "unreadable" }
                    }),
                })
                .collect();
            json!({ "entries": entries })
        }
        "is_directory" => json!({ "directory": reader.is_directory(&path).ok()? }),
        "entry_kind" => json!({ "kind": reader.entry_kind(&path).ok()?.map(|kind| match kind {
            plakous::prompts::instructions::SourceEntryKind::Link => "link",
            plakous::prompts::instructions::SourceEntryKind::Directory => "directory",
            plakous::prompts::instructions::SourceEntryKind::Other => "other",
        }) }),
        "directory_entries" => json!({
            "entries": reader.directory_entries(&path).ok()?.map(|entries| {
                entries.iter().map(|entry| hex(entry.as_bytes())).collect::<Vec<_>>()
            })
        }),
        "read_file" => {
            let max_len = question.get("max_len")?.as_u64()?;
            let limit = usize::try_from(question.get("limit")?.as_u64()?).ok()?;
            file(&reader.read_file(&path, max_len, limit).ok()?)
        }
        _ => return None,
    })
}

/// Whether a frame passes.
type Filter = Box<dyn FnMut(&HostFrame) -> bool>;

/// The runner end the tests reach: the real service, replaceable to model a
/// runner restart, with a switch that loses frames before the runner.
struct Runner {
    service: RefCell<RunnerService>,
    /// Refuses every channel, as a runner whose channels are all in use.
    busy: Cell<bool>,
    /// Fails every channel, as a relay that cannot reach the runner.
    down: Cell<bool>,
    blackhole: Cell<bool>,
    sever: Cell<bool>,
    /// Loses the reply of the first poll sent after this verb: its channel
    /// delivers nothing more and closes when the poll is cancelled.
    lose_poll_after: Cell<Option<RunnerVerb>>,
    /// Sees each frame before the runner does, and says whether it arrives.
    passes: RefCell<Option<Filter>>,
    /// The runner's next answer comes 900 ms late.
    late: Cell<bool>,
    nonce: Cell<u64>,
    channels: RefCell<Vec<Rc<Channel>>>,
    /// Holds the next channel open until the test answers it, as a slow
    /// relay to the runner.
    hold: RefCell<Option<oneshot::Receiver<()>>>,
    /// Channel opens asked for, held or not.
    opens: Cell<u32>,
}

struct Channel {
    writes: mpsc::UnboundedSender<Vec<u8>>,
    reads: RefCell<mpsc::UnboundedReceiver<Vec<u8>>>,
    runner: Rc<Runner>,
    intent: Cell<bool>,
    closed: Cell<bool>,
    /// Delivers nothing more: [`Runner::lose_poll_after`].
    stalled: Cell<bool>,
}

impl Channel {
    /// Follows [`Runner::lose_poll_after`] and [`Runner::passes`] through
    /// the frames sent. False when this one is lost.
    fn passes(&self, bytes: &[u8]) -> bool {
        let Some(frame) = bytes.get(4..).and_then(|body| decode(body).ok()) else {
            return true;
        };
        let passes = match &mut *self.runner.passes.borrow_mut() {
            Some(passes) => passes(&frame),
            None => true,
        };
        match (frame, self.runner.lose_poll_after.get()) {
            (HostFrame::Request(request), Some(verb))
                if request.operation.verb == verb.as_str() =>
            {
                let poll = RunnerVerb::ProcessPoll;
                self.stalled.set(verb == poll);
                self.runner
                    .lose_poll_after
                    .set((verb != poll).then_some(poll));
            }
            (HostFrame::Cancel { .. }, _) if self.stalled.get() => self.close(),
            _ => {}
        }
        passes
    }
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
        let passes = self.passes(&bytes);
        if passes && !self.runner.blackhole.get() && !bytes.is_empty() {
            self.writes.unbounded_send(bytes).map_err(|_| "closed")?;
        }
        Ok(())
    }

    fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>> {
        Box::pin(std::future::poll_fn(move |context| {
            if self.closed.get() {
                return Poll::Ready(None);
            }
            if self.stalled.get() {
                return Poll::Pending;
            }
            self.reads.borrow_mut().poll_next_unpin(context)
        }))
    }

    fn close(&self) {
        self.closed.set(true);
        // A normal close follows frames already sent. Only the relay's
        // blackhole and sever switches model loss before the runner.
        self.writes.close_channel();
    }
}

struct Opener(Rc<Runner>);

impl RunnerHost for Opener {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        self.0.opens.set(self.0.opens.get() + 1);
        let hold = self.0.hold.borrow_mut().take();
        Box::pin(async move {
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            if self.0.busy.get() {
                return Err(Box::new(RunnerBusy(
                    "the runner has no free channel (1 of 1 in use)".into(),
                )) as HostError);
            }
            if self.0.down.get() {
                return Err("the relay cannot reach the runner".into());
            }
            let (host, runner) = tokio::io::duplex(64 * 1024);
            let service = self.0.service.borrow().clone();
            tokio::task::spawn_local(async move {
                service.serve_connection(runner).await;
            });
            let (mut read, mut write) = tokio::io::split(host);
            let (writes, mut queued) = mpsc::unbounded::<Vec<u8>>();
            let (delivered, reads) = mpsc::unbounded();
            tokio::task::spawn_local(async move {
                while let Some(bytes) = queued.next().await {
                    if write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                let _ = write.shutdown().await;
            });
            let late = Rc::clone(&self.0);
            tokio::task::spawn_local(async move {
                let mut buffer = vec![0; 64 * 1024];
                while let Ok(read) = read.read(&mut buffer).await {
                    if late.late.take() {
                        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                    }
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
                stalled: Cell::new(false),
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
    now: Cell<i64>,
    /// Builds the line's agent from its runner tools; without one there is
    /// no model.
    build: Option<Build>,
}

/// Builds a line's agent from the runner tools its actor offers.
type Build = Box<dyn Fn(RunnerTools) -> Result<AgentBuilder, ConfigureFailure>>;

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
        self.now.get()
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
        tools: RunnerTools,
        _: bool,
        _: &'a SetupTimes,
    ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
        let built = match &self.build {
            Some(build) => build(tools),
            None => Err(ConfigureFailure::Refused("no model in runner tests".into())),
        };
        Box::pin(async { built })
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
    /// The line object's ID.
    id: String,
}

/// A link that keeps each call the backend makes and never answers it: the
/// tests take the calls the native backend and process sessions build, then
/// dispatch them on the line.
#[derive(Default)]
struct Capture(Mutex<Vec<RunnerCall>>);

impl RunnerLink for Capture {
    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        self.0.lock().unwrap().push(call);
        Box::pin(std::future::pending())
    }
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self::unplaced("line:test");
        fixture.place();
        fixture
    }

    /// A line object `id` whose node named no runner yet.
    fn unplaced(id: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let database = Rc::new(NativeDatabase::hosted(
            Connection::open_in_memory().unwrap(),
        ));
        database
            .transaction(|tx| line::admit(tx, id.to_owned(), 0).map(drop))
            .unwrap();
        Self {
            id: id.to_owned(),
            runner: Rc::new(Runner {
                service: RefCell::new(service(&path)),
                busy: Cell::new(false),
                down: Cell::new(false),
                blackhole: Cell::new(false),
                sever: Cell::new(false),
                lose_poll_after: Cell::new(None),
                passes: RefCell::new(None),
                late: Cell::new(false),
                nonce: Cell::new(0),
                channels: RefCell::new(Vec::new()),
                hold: RefCell::new(None),
                opens: Cell::new(0),
            }),
            root: path,
            _root: root,
            database,
        }
    }

    /// Places the line on the fixture's runner, at its workspace.
    fn place(&self) {
        let root = self.root.to_str().unwrap();
        self.database
            .transaction(|tx| {
                tx.run(
                    "INSERT INTO line_runner VALUES(1,'fake',?1,?1)",
                    &[crate::hosted::cloud::sql::Bind::Text(root)],
                )?;
                Ok::<_, crate::hosted::cloud::Error>(())
            })
            .unwrap();
    }

    /// A fresh activation: a new generation, so a new host instance.
    fn activate(&self) -> (LineActor<Host>, oneshot::Receiver<()>) {
        let sessions = AgentSessions::new(SessionBackend::memory().unwrap()).unwrap();
        self.activate_with(sessions, None)
    }

    /// A fresh activation over `sessions`, whose agent `build` builds.
    fn activate_with(
        &self,
        sessions: AgentSessions,
        build: Option<Build>,
    ) -> (LineActor<Host>, oneshot::Receiver<()>) {
        let object = self
            .database
            .transaction(|tx| line::admit(tx, self.id.clone(), 0))
            .unwrap();
        let (hit, signal) = oneshot::channel();
        let host = Host {
            database: Rc::clone(&self.database),
            runner: Rc::clone(&self.runner),
            armed: RefCell::new(HashSet::new()),
            hit: RefCell::new(Some(hit)),
            reports: RefCell::new(Vec::new()),
            now: Cell::new(1_000),
            build,
        };
        (LineActor::new(host, object, sessions), signal)
    }

    /// The runner's descriptor, as its hello presents it.
    fn descriptor(&self) -> serde_json::Value {
        let environment = ExecutionEnvironment::host(
            ExecutionEnvironmentScope::Run(
                RunId::from_str("00000000-0000-0000-0000-000000000018").unwrap(),
            ),
            &self.root,
            ".",
            ExecutionEnvironmentConfig::default(),
        )
        .unwrap();
        runner_descriptor(&environment, RunnerId::new("fake").unwrap()).unwrap()
    }

    /// The line's environment on the runner, sending through `link`, as the
    /// hosted line builds it.
    fn environment(&self, link: Arc<dyn RunnerLink>) -> ExecutionEnvironment {
        let backend = Arc::new(RunnerBackend::new(self.descriptor(), link).unwrap());
        runner_environment_validated(
            ExecutionEnvironmentScope::Run(
                RunId::from_str("00000000-0000-0000-0000-000000000018").unwrap(),
            ),
            &self.root,
            &self.root,
            ExecutionEnvironmentConfig::default(),
            backend,
        )
        .unwrap()
    }

    /// The one call `start` makes through a capturing link.
    fn capture<T, F: Future<Output = T>>(
        &self,
        start: impl FnOnce(ExecutionEnvironment) -> F,
    ) -> RunnerCall {
        let capture = Arc::new(Capture::default());
        let environment = self.environment(Arc::clone(&capture) as Arc<dyn RunnerLink>);
        let pending = start(environment);
        assert!(futures_util::FutureExt::now_or_never(pending).is_none());
        let mut calls = capture.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        calls.pop().unwrap()
    }

    /// Tool call `call`'s process execution, which counts its runs in the
    /// workspace.
    fn call(&self, fence: u64, call: &str) -> RunnerCall {
        let call = call_id(call);
        self.capture(|environment| async move {
            environment
                .execute_literal_process(
                    LiteralProcessRequest::new(
                        "/bin/sh",
                        [
                            "-c".to_owned(),
                            "echo ran >> count; wc -l < count".to_owned(),
                        ],
                        ".",
                        Vec::new(),
                        LiteralProcessIntent::new(true, true),
                    )
                    .unwrap(),
                    context(fence, &call),
                )
                .await
        })
    }

    /// Tool call `call`'s process execution, dispatched under the claim
    /// evidence `claim` of the session operation sending it.
    fn claimed_call(&self, fence: u64, call: &str, claim: Digest) -> RunnerCall {
        let call = call_id(call);
        self.capture(|environment| async move {
            environment
                .execute_literal_process(
                    LiteralProcessRequest::new(
                        "/bin/sh",
                        [
                            "-c".to_owned(),
                            "echo ran >> count; wc -l < count".to_owned(),
                        ],
                        ".",
                        Vec::new(),
                        LiteralProcessIntent::new(true, true),
                    )
                    .unwrap(),
                    plakous::tools::runner::with_operation_claim(context(fence, &call), claim),
                )
                .await
        })
    }

    /// Tool call `call`'s process execution, sent again under its key by a
    /// caller that may only look it up.
    fn lookup_call(&self, fence: u64, call: &str) -> RunnerCall {
        let call = call_id(call);
        self.capture(|environment| async move {
            environment
                .execute_literal_process(
                    LiteralProcessRequest::new(
                        "/bin/sh",
                        [
                            "-c".to_owned(),
                            "echo ran >> count; wc -l < count".to_owned(),
                        ],
                        ".",
                        Vec::new(),
                        LiteralProcessIntent::new(true, true),
                    )
                    .unwrap(),
                    plakous::tools::runner::with_operation_lookup_only(context(fence, &call)),
                )
                .await
        })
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

const ATTEMPT: &str = "00000000-0000-7000-8000-0000000000a1";

/// A model tool call's operation context: its owner and its key.
fn context(fence: u64, call: &str) -> OperationContext {
    OperationContext::new(CancellationToken::new())
        .with_owner(tools_owner(fence))
        .with_class(OperationClass::EffectCall {
            call_id: CallId::from_str(call).unwrap(),
            attempt_id: AttemptId::from_str(ATTEMPT).unwrap(),
        })
}

fn journal_calls(actor: &LineActor<Host>) -> Vec<journal::CallRecord> {
    actor
        .transaction(|protocol| journal::calls(protocol))
        .unwrap()
}

fn tools_owner(fence: u64) -> plakous::tools::LineOwner {
    plakous::tools::LineOwner::new(
        LineId::from_str("00000000-0000-4000-8000-000000000001").unwrap(),
        1,
        BranchId::from_str("00000000-0000-4000-8000-000000000002").unwrap(),
        fence,
    )
}

fn owner(fence: u64) -> LineOwner {
    wire_owner(&tools_owner(fence))
}

fn text(outcome: &Result<serde_json::Value, RunnerFailure>) -> String {
    format!("{outcome:?}")
}

/// Whether a failure proves the call never ran.
fn no_effect(outcome: &Result<serde_json::Value, RunnerFailure>) -> bool {
    matches!(
        outcome,
        Err(RunnerFailure::NotSent(_)
            | RunnerFailure::Unavailable(_)
            | RunnerFailure::StaleOwner
            | RunnerFailure::NotHolder)
    )
}

/// The process's standard output a runner answer carries.
fn stdout(outcome: &Result<serde_json::Value, RunnerFailure>) -> String {
    let hex = outcome.as_ref().unwrap()["stdout"].as_str().unwrap();
    String::from_utf8(plakous::tools::runner::unhex(hex).unwrap()).unwrap()
}

/// Runs `call` until it finishes or the armed cut resets the activation.
async fn run_until_cut(
    actor: &LineActor<Host>,
    cut: &'static str,
    signal: oneshot::Receiver<()>,
    call: &RunnerCall,
) {
    actor.host().armed.borrow_mut().insert(cut);
    let dispatch = Box::pin(actor.dispatch(call));
    match select(dispatch, signal).await {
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

/// Runs `work` while the actor serves its runner link's queue.
async fn served<T>(actor: &LineActor<Host>, work: impl Future<Output = T>) -> T {
    match select(pin!(work), pin!(actor.serve_tools())).await {
        Either::Left((value, _)) => value,
        Either::Right(((), _)) => unreachable!("the tool service never ends"),
    }
}

/// The actor's runner link, served by the actor's queue.
fn link(actor: &LineActor<Host>) -> Arc<LineRunnerLink> {
    actor.line_link()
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
        let call = fixture.call(1, "call-1");
        let first = actor.dispatch(&call).await;
        assert_eq!(stdout(&first).trim(), "1", "{}", text(&first));
        let again = actor.dispatch(&call).await;
        assert_eq!(text(&again), text(&first));
        assert_eq!(fixture.runs(), 1);
        let calls = journal_calls(&actor);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].verb, "process.execute");
        assert!(calls.iter().all(|call| call.acked && call.consumed));
    });
}

#[test]
fn reads_and_observations_are_fenced_but_never_journaled() {
    local(async {
        let fixture = Fixture::new();
        std::fs::write(fixture.root.join("notes.txt"), "hello").unwrap();
        let (actor, _) = fixture.activate();
        let read = fixture.capture(|environment| async move {
            environment
                .read_workspace(
                    plakous::tools::WorkspaceReadSliceRequest::start("notes.txt", 64).unwrap(),
                    context(1, &call_id("call-1")),
                )
                .await
        });
        assert!(matches!(read.class(), RunnerClass::Effect { .. }));
        let answer = actor.dispatch(&read).await;
        assert!(answer.is_ok(), "{}", text(&answer));
        // Sent again freely: a read has no key to replay.
        assert!(actor.dispatch(&read).await.is_ok());
        assert_eq!(journal_calls(&actor), Vec::new());
        // The read still carried its owner: the line was adopted for it.
        assert_eq!(actor.runner_owner(), Some(owner(1)));
    });
}

#[test]
fn owner_controls_are_journaled_and_tree_steps_refused() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let stop = RunnerCall::recorded_control(
            RunnerVerb::JobsStop,
            serde_json::json!({ "reason": "user", "grace_ms": 2000 }),
            tools_owner(1),
            "user-stop:test".to_owned(),
        );
        let first = actor.dispatch(&stop).await;
        let again = actor.dispatch(&stop).await;
        assert_eq!(text(&again), text(&first));
        let calls = journal_calls(&actor);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(
            (
                calls[0].call.as_str(),
                calls[0].attempt.as_str(),
                calls[0].verb.as_str()
            ),
            (journal::CONTROL, "user-stop:test", "jobs.stop")
        );
        assert!(calls[0].answer.is_some() && calls[0].acked);

        let tree = RunnerCall::tree(
            RunnerVerb::VcsEffect,
            serde_json::json!({}),
            "tree",
            "operation",
        );
        assert!(matches!(
            actor.dispatch(&tree).await,
            Err(RunnerFailure::Unavailable(_))
        ));
        assert_eq!(journal_calls(&actor).len(), 1);
    });
}

#[test]
fn a_settled_call_stops_its_unpromoted_foreground_process() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let line_link = link(&actor);
        let environment = fixture.environment(Arc::clone(&line_link) as Arc<dyn RunnerLink>);
        let sessions = RunnerSessions::from_link(
            Arc::clone(&line_link) as Arc<dyn RunnerLink>,
            &environment,
            tools_owner(1),
        );
        let call = call_id("call-5");
        let command =
            JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), "sleep 30".to_owned()])
                .unwrap();
        let request = JoinedProcessStartRequest::new(
            command,
            ".",
            Vec::new(),
            false,
            JoinedProcessTerminalMode::Pipes,
        )
        .unwrap();
        served(&actor, sessions.start(request, context(1, &call)))
            .await
            .unwrap();
        let held = actor.runner_link().await.unwrap();
        let running = actor.transfer(&held, &owner(1)).await.unwrap();
        let call_key = format!("{call}:{ATTEMPT}");
        assert_eq!(
            running
                .iter()
                .map(|process| &process.call_key)
                .collect::<Vec<_>>(),
            [&call_key]
        );

        // Another call started nothing: its settle sends nothing.
        let channels = fixture.runner.channels.borrow().len();
        actor
            .foreground_cleanup(tools_owner(1), &format!("{}:{ATTEMPT}", call_id("call-6")))
            .await
            .unwrap();
        assert_eq!(fixture.runner.channels.borrow().len(), channels);

        actor
            .foreground_cleanup(tools_owner(1), &call_key)
            .await
            .unwrap();
        let held = actor.runner_link().await.unwrap();
        assert_eq!(actor.transfer(&held, &owner(1)).await.unwrap(), Vec::new());
        let stops: Vec<_> = journal_calls(&actor)
            .into_iter()
            .filter(|record| record.verb == "process.foreground_stop")
            .collect();
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].call, journal::CONTROL);
        assert_eq!(
            stops[0].attempt,
            format!("foreground-cleanup:{}:{call_key}", owner(1).line)
        );
        // A second settle of the same call sends nothing new.
        actor
            .foreground_cleanup(tools_owner(1), &call_key)
            .await
            .unwrap();
        assert_eq!(
            journal_calls(&actor)
                .iter()
                .filter(|record| record.verb == "process.foreground_stop")
                .count(),
            1
        );
    });
}

/// A newer owner stops the old owner's foreground process. The line logs
/// the stop once and acknowledges it, so a later owner is not told again.
#[test]
fn a_stopped_foreground_report_is_logged_once_and_acknowledged() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let line_link = link(&actor);
        let environment = fixture.environment(Arc::clone(&line_link) as Arc<dyn RunnerLink>);
        let sessions = RunnerSessions::from_link(
            Arc::clone(&line_link) as Arc<dyn RunnerLink>,
            &environment,
            tools_owner(1),
        );
        let command =
            JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), "sleep 30".to_owned()])
                .unwrap();
        let request = JoinedProcessStartRequest::new(
            command,
            ".",
            Vec::new(),
            false,
            JoinedProcessTerminalMode::Pipes,
        )
        .unwrap();
        served(
            &actor,
            sessions.start(request, context(1, &call_id("call-7"))),
        )
        .await
        .unwrap();

        let stopped = |actor: &LineActor<Host>| {
            actor
                .host()
                .reports
                .borrow()
                .iter()
                .filter(|report| report.contains("foreground call(s) stopped"))
                .count()
        };
        let held = actor.runner_link().await.unwrap();
        actor.transfer(&held, &owner(2)).await.unwrap();
        assert_eq!(stopped(&actor), 1);
        let held = actor.runner_link().await.unwrap();
        actor.transfer(&held, &owner(3)).await.unwrap();
        assert_eq!(stopped(&actor), 1, "{:?}", actor.host().reports);
    });
}

#[test]
fn a_reset_after_send_replays_under_the_successors_newer_owner() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let call = fixture.call(1, "call-1");
        run_until_cut(&actor, "runner_sent", signal, &call).await;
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
        let call = fixture.call(2, "call-1");
        let retained = successor.dispatch(&call).await;
        assert_eq!(stdout(&retained).trim(), "1", "{}", text(&retained));
        assert_eq!(fixture.runs(), 1, "never run again");
    });
}

#[test]
fn a_retried_call_after_reset_replays_rather_than_running() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let call = fixture.call(1, "call-1");
        run_until_cut(&actor, "runner_sent", signal, &call).await;
        drop(actor);
        settle(&fixture, 1).await;
        let (successor, _) = fixture.activate();
        let call = fixture.call(2, "call-1");
        let retained = successor.dispatch(&call).await;
        assert_eq!(stdout(&retained).trim(), "1", "{}", text(&retained));
        assert_eq!(fixture.runs(), 1);
    });
}

/// A Code Mode cell sends a nested call again under its key after a
/// reset, from a later session operation: the call still runs once, and
/// its journal row now carries the later operation's claim, the one
/// recovery must offer.
#[test]
fn a_call_sent_again_carries_the_claim_of_the_operation_sending_it() {
    local(async {
        let first = Digest::sha256(DigestDomain::Snapshot, 1, &[b"exec-claim"]).unwrap();
        let later = Digest::sha256(DigestDomain::Snapshot, 1, &[b"wait-claim"]).unwrap();
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let call = fixture.claimed_call(1, "call-1", first);
        run_until_cut(&actor, "runner_sent", signal, &call).await;
        assert_eq!(journal_calls(&actor)[0].claim, Some(first));
        drop(actor);
        settle(&fixture, 1).await;
        let (successor, _) = fixture.activate();
        let call = fixture.claimed_call(2, "call-1", later);
        let retained = successor.dispatch(&call).await;
        assert_eq!(stdout(&retained).trim(), "1", "{}", text(&retained));
        assert_eq!(fixture.runs(), 1);
        let calls = journal_calls(&successor);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].claim, Some(later));
    });
}

/// A call sent again by a caller that may only look it up, as a Code Mode
/// cell resends a nested call after a reset: a recorded key answers with its
/// record, and a key whose record the journal pruned is not sent at all.
#[test]
fn a_lookup_only_call_runs_nothing_for_a_key_with_no_record() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let first = actor.dispatch(&fixture.call(1, "call-1")).await;
        let looked_up = actor.dispatch(&fixture.lookup_call(1, "call-1")).await;
        assert_eq!(text(&looked_up), text(&first));
        let pruned = actor.dispatch(&fixture.lookup_call(1, "call-2")).await;
        assert!(
            matches!(&pruned, Err(RunnerFailure::OutcomeUnknown(detail))
                if detail.contains("no longer holds its record")),
            "{}",
            text(&pruned)
        );
        assert_eq!(fixture.runs(), 1);
        assert_eq!(journal_calls(&actor).len(), 1);
    });
}

#[test]
fn a_call_lost_before_the_runner_is_tombstoned_by_its_replay() {
    local(async {
        let fixture = Fixture::new();
        // Claimed and sent, but the frame never reached the runner.
        let (actor, signal) = fixture.activate();
        let call = fixture.call(1, "call-2");
        let link = actor.runner_link().await.unwrap();
        actor.adopt(&link, &owner(1)).await.unwrap();
        fixture.runner.blackhole.set(true);
        run_until_cut(&actor, "runner_sent", signal, &call).await;
        drop(actor);
        fixture.runner.blackhole.set(false);
        settle(&fixture, 0).await;
        let (successor, _) = fixture.activate();
        successor.reconcile_runner(&owner(2)).await;
        let calls = journal_calls(&successor);
        let record = calls
            .iter()
            .find(|record| record.call == call_id("call-2"))
            .unwrap();
        assert!(
            matches!(
                record.answer,
                Some(plakous::runner::protocol::RunnerFrame::NotSeen { .. })
            ),
            "{record:?}"
        );
        let call = fixture.call(2, "call-2");
        let outcome = successor.dispatch(&call).await;
        assert!(no_effect(&outcome), "{}", text(&outcome));
        assert_eq!(fixture.runs(), 0);
    });
}

#[test]
fn a_reset_after_the_answer_acknowledges_from_the_successor() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let call = fixture.call(1, "call-1");
        run_until_cut(&actor, "runner_answered", signal, &call).await;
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
        let call = fixture.call(1, "call-1");
        run_until_cut(&actor, "runner_sent", signal, &call).await;
        drop(actor);
        settle(&fixture, 1).await;
        *fixture.runner.service.borrow_mut() = service(&fixture.root);
        let (successor, _) = fixture.activate();
        successor.reconcile_runner(&owner(2)).await;
        let unsettled = successor
            .transaction(|protocol| journal::unsettled(protocol))
            .unwrap();
        assert_eq!(unsettled, Vec::new(), "unknown and acknowledged");
        let call = fixture.call(2, "call-1");
        let outcome = successor.dispatch(&call).await;
        assert!(
            matches!(outcome, Err(RunnerFailure::OutcomeUnknown(_))),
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
        holder.dispatch(&fixture.call(2, "call-1")).await.unwrap();
        // Another activation on the older owner cannot adopt the line; its
        // unowned channel must not stay open until the relay times it out.
        let (stale, _) = fixture.activate();
        let outcome = stale.dispatch(&fixture.call(1, "call-2")).await;
        assert!(no_effect(&outcome), "{}", text(&outcome));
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
        actor.dispatch(&fixture.call(1, "call-1")).await.unwrap();
        let held = Rc::clone(&actor.link.borrow().as_ref().unwrap().0);
        actor.drop_link(&held);
        actor.dispatch(&fixture.call(1, "call-2")).await.unwrap();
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

#[test]
fn an_unknown_outcome_stays_unconsumed_until_recovery_finalizes_it() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let call = fixture.call(1, "call-1");
        let link = actor.runner_link().await.unwrap();
        actor.adopt(&link, &owner(1)).await.unwrap();
        // The relay loses the request and every replay channel.
        fixture.runner.sever.set(true);
        let outcome = actor.dispatch(&call).await;
        assert!(
            matches!(outcome, Err(RunnerFailure::OutcomeUnknown(_))),
            "{}",
            text(&outcome)
        );
        let record = journal_calls(&actor).pop().unwrap();
        assert!(record.answer.is_none() && !record.consumed, "{record:?}");
        fixture.runner.sever.set(false);
        actor
            .transaction(|protocol| journal::consume_all(protocol))
            .unwrap();
        assert!(journal_calls(&actor).pop().unwrap().consumed);
    });
}

#[test]
fn a_reset_mid_call_delivers_the_retained_answer_to_the_model() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let call = fixture.call(1, "call-1");
        // The object resets after the call is sent, while the runner runs it.
        run_until_cut(&actor, "runner_sent", signal, &call).await;
        drop(actor);
        settle(&fixture, 1).await;

        // Recovery finalizes the interrupted call as unknown.
        let (successor, _) = fixture.activate();
        successor
            .transaction(|protocol| journal::consume_all(protocol))
            .unwrap();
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
            delivered[0].text.contains("process.execute")
                && delivered[0].text.contains("\"exit_code\":0"),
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
                    .optional(
                        concat!("SELECT ", crate::sql_i64!("count(*)"), " FROM line_turn"),
                        &[],
                        |row| row.i64(0),
                    )
                    .map_err(Into::into)
            })
            .unwrap();
        assert_eq!(turns, Some(0));
    });
}

#[test]
fn recovery_offers_every_runner_executor() {
    let executors = super::runner_executors().unwrap();
    let names: Vec<&str> = executors.iter().map(ToolExecutorId::as_str).collect();
    assert!(names.len() > 1, "{names:?}");
    let unique: HashSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "{names:?}");
}

#[test]
fn discovery_reads_the_workspaces_instructions_and_skills_on_the_runner_and_names_those_left_out() {
    local(async {
        let fixture = Fixture::new();
        let root = fixture.root.clone();
        std::fs::write(root.join("AGENTS.md"), "Root rules.").unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/AGENTS.md"), "Sub rules.").unwrap();
        let skill = root.join(".agents/skills/deploy");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: deploy\ndescription: Ships the app.\n---\nRun the release.\n",
        )
        .unwrap();
        // Truncated front matter: left out of the listing, and said why.
        let broken = root.join(".agents/skills/broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("SKILL.md"), "---\nname: broken\n").unwrap();
        let (actor, _) = fixture.activate();
        let line_link = link(&actor);
        let (found, unlisted) = served(
            &actor,
            sources::discover(line_link, &root, &root.join("sub")),
        )
        .await
        .unwrap();
        assert_eq!(unlisted.len(), 1, "{unlisted:?}");
        assert!(
            unlisted[0].starts_with("skill not listed: ")
                && unlisted[0].contains("broken")
                && unlisted[0].contains("front matter is not closed"),
            "{unlisted:?}"
        );
        let contents: Vec<String> = found
            .registered()
            .unwrap()
            .iter()
            .map(|source| source.content().to_owned())
            .collect();
        assert_eq!(contents.len(), 3, "{contents:?}");
        assert!(contents[0].contains("Root rules."), "{contents:?}");
        assert!(contents[1].contains("Sub rules."), "{contents:?}");
        assert!(
            contents[2].contains("deploy")
                && contents[2].contains("Ships the app.")
                && !contents[2].contains("broken"),
            "{contents:?}"
        );
        // The frozen form round-trips, and the reads were never journaled.
        let frozen = serde_json::to_value(&found).unwrap();
        assert_eq!(
            serde_json::from_value::<sources::PromptSources>(frozen).unwrap(),
            found
        );
        assert_eq!(journal_calls(&actor), Vec::new());
    });
}

#[test]
fn a_runner_without_instruction_reads_is_never_frozen_as_instructionless() {
    local(async {
        let fixture = Fixture::new();
        std::fs::write(fixture.root.join("AGENTS.md"), "Root rules.").unwrap();
        *fixture.runner.service.borrow_mut() = service_with(&fixture.root, false);
        let (actor, _) = fixture.activate();
        let line_link = link(&actor);
        let found = served(
            &actor,
            sources::discover(line_link, &fixture.root, &fixture.root),
        )
        .await;
        assert!(found.is_err(), "{found:?}");
    });
}

#[test]
fn a_user_stop_ends_one_promoted_job_as_a_journaled_control() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let line_link = link(&actor);
        let environment = fixture.environment(Arc::clone(&line_link) as Arc<dyn RunnerLink>);
        let sessions = RunnerSessions::from_link(
            Arc::clone(&line_link) as Arc<dyn RunnerLink>,
            &environment,
            tools_owner(1),
        );
        let request = JoinedProcessStartRequest::new(
            JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), "sleep 30".to_owned()])
                .unwrap(),
            ".",
            Vec::new(),
            false,
            JoinedProcessTerminalMode::Pipes,
        )
        .unwrap();
        let id = served(&actor, async {
            let id = sessions
                .start(request, context(1, &call_id("call-7")))
                .await
                .unwrap();
            sessions.promote(id).await.unwrap();
            id
        })
        .await;
        let number = plakous::tools::JoinedProcessSessions::job_number(id);
        let jobs = served(&actor, sessions.jobs()).await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, plakous::tools::JobStatus::Running);

        // A process of another line is refused unsent.
        let foreign = actor.stop_processes(Some("other:p1"), false).await.unwrap();
        assert_eq!(foreign, line::jobs::Stopped::Refused);
        let process = format!("{}:p{number}", owner(1).line);
        let stopped = actor.stop_processes(Some(&process), false).await.unwrap();
        assert_eq!(stopped, line::jobs::Stopped::Accepted);
        let jobs = served(&actor, sessions.jobs()).await.unwrap();
        assert_eq!(
            jobs[0].status,
            plakous::tools::JobStatus::Stopped(plakous::tools::JobStopReason::User),
            "{jobs:?}"
        );
        let stops: Vec<_> = journal_calls(&actor)
            .into_iter()
            .filter(|record| record.verb == "process.stop")
            .collect();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert!(stops[0].attempt.starts_with("user-stop:"), "{stops:?}");
        assert!(stops[0].answer.is_some() && stops[0].acked && stops[0].consumed);

        // Stopping every job of the line is one `jobs.stop`.
        let all = actor.stop_processes(None, false).await.unwrap();
        assert_eq!(all, line::jobs::Stopped::Accepted);
        assert!(
            journal_calls(&actor)
                .iter()
                .any(|record| record.verb == "jobs.stop" && record.acked)
        );
    });
}

/// The renewal a settled turn arms keeps the channel while a job the line
/// watches still runs, so the user's stop reaches the job as the holder.
/// The platform releases an activation that holds no runner owner, and the
/// runner refuses the same owner to its successor. Once no job runs, the
/// renewal lets go.
#[test]
fn a_line_holds_its_runner_owner_while_a_job_runs() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let line_link = link(&actor);
        let environment = fixture.environment(Arc::clone(&line_link) as Arc<dyn RunnerLink>);
        let sessions = RunnerSessions::from_link(
            Arc::clone(&line_link) as Arc<dyn RunnerLink>,
            &environment,
            tools_owner(1),
        );
        let request = JoinedProcessStartRequest::new(
            JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), "sleep 30".to_owned()])
                .unwrap(),
            ".",
            Vec::new(),
            false,
            JoinedProcessTerminalMode::Pipes,
        )
        .unwrap();
        let id = served(&actor, async {
            let id = sessions
                .start(request, context(1, &call_id("call-7")))
                .await
                .unwrap();
            sessions.promote(id).await.unwrap();
            id
        })
        .await;
        // The settled turn watches its running job, then renews.
        actor
            .watch_jobs(vec![plakous::tools::JoinedProcessSessions::job_number(id)])
            .unwrap();
        actor.renew().await;
        let actor = if actor.runner_owner().is_some() {
            actor
        } else {
            drop(actor);
            fixture.activate().0
        };
        assert_eq!(
            actor.stop_processes(None, false).await.unwrap(),
            line::jobs::Stopped::Accepted,
            "{:?}",
            actor.host().reports
        );
        let jobs = served(&actor, sessions.jobs()).await.unwrap();
        assert_eq!(
            jobs[0].status,
            plakous::tools::JobStatus::Stopped(plakous::tools::JobStopReason::User),
            "{jobs:?}"
        );

        // The stop makes the watch due now, not after its 5-second first
        // delay or a later backoff. Its read finds the stopped job's end, no
        // job is left to watch, and the next renewal lets go.
        assert!(actor.take_alarm().unwrap().job_watch);
        actor.job_watch().await.unwrap();
        actor.renew().await;
        assert_eq!(actor.runner_owner(), None);
        assert!(actor.link.borrow().is_none());
    });
}

#[test]
fn a_poll_waits_as_long_as_it_asks_the_runner_to() {
    let poll = |wait: u64| {
        RunnerCall::unkeyed(
            RunnerVerb::ProcessPoll,
            serde_json::json!({ "session": "00", "cursor": 0, "max_bytes": 1,
                "max_records": 1, "wait_ms": wait }),
        )
    };
    let window = crate::hosted::cloud::runner::CONTROL_WINDOW_MS;
    assert_eq!(super::read_window(&poll(900_000)), 900_000 + window);
    assert_eq!(super::read_window(&poll(u64::MAX)), 3_600_000 + window);
    let read = RunnerCall::unkeyed(
        RunnerVerb::ReadWorkspace,
        serde_json::json!({ "wait_ms": 900_000 }),
    );
    assert_eq!(super::read_window(&read), window);
}

#[test]
fn a_waiting_server_takes_the_queue_over_when_the_first_stops() {
    local(async {
        let fixture = Fixture::new();
        std::fs::write(fixture.root.join("notes.txt"), "hello").unwrap();
        let (actor, _) = fixture.activate();
        let line_link = actor.line_link();
        let read = fixture.capture(|environment| async move {
            environment
                .read_workspace(
                    plakous::tools::WorkspaceReadSliceRequest::start("notes.txt", 64).unwrap(),
                    context(1, &call_id("call-1")),
                )
                .await
        });
        let (stop, stopped) = oneshot::channel::<()>();
        let (go, going) = oneshot::channel::<()>();
        // One task serves until its work ends; another waits to serve.
        let first = actor.served(async {
            let _ = stopped.await;
        });
        let second = actor.served(async {
            let _ = going.await;
            line_link.call(read).await
        });
        let steer = async {
            tokio::task::yield_now().await;
            let _ = stop.send(());
            tokio::task::yield_now().await;
            let _ = go.send(());
        };
        let ((), answer, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            futures_util::future::join3(first, second, steer),
        )
        .await
        .expect("the waiting task serves the call the first left behind");
        assert!(answer.is_ok(), "{}", text(&answer));
    });
}

#[test]
fn an_unowned_runner_link_closes_on_idle_or_activation_drop() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let link = actor.runner_link().await.unwrap();
        assert!(actor.runner_owner().is_none());
        actor
            .host()
            .now
            .set(actor.host().now_ms() + super::super::IDLE_RELEASE_MS);
        assert!(actor.take_alarm().unwrap().renew);
        actor.renew().await;
        assert!(link.is_closed());
        drop(actor.runner_link().await.unwrap());
        tokio::task::yield_now().await;
        drop(actor);
        assert!(
            fixture
                .runner
                .channels
                .borrow()
                .iter()
                .all(|channel| channel.closed.get())
        );
    });
}

#[test]
fn a_failed_link_is_dropped_only_while_it_is_still_held() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        let failed = actor.runner_link().await.unwrap();
        actor.drop_link(&failed);
        assert!(failed.is_closed());
        let current = actor.runner_link().await.unwrap();
        // Another task's late failure on the replaced link leaves this one.
        actor.drop_link(&failed);
        assert!(!current.is_closed());
        let held = Rc::clone(&actor.link.borrow().as_ref().unwrap().0);
        assert!(Rc::ptr_eq(&held, &current));
    });
}

/// A renewal whose channel was replaced while it waited leaves the
/// replacement and its renewal timer alone, whether it failed or succeeded.
#[test]
fn a_renewal_of_a_replaced_link_leaves_the_replacement() {
    for answered in [false, true] {
        local(async {
            let fixture = Fixture::new();
            let (actor, _) = fixture.activate();
            actor.dispatch(&fixture.call(1, "call-1")).await.unwrap();
            watch_one(&actor);
            let stale = Rc::clone(&actor.link.borrow().as_ref().unwrap().0);
            fixture.runner.blackhole.set(!answered);
            let mut renewal = pin!(actor.renew());
            // The renewal is sent and waits for its answer.
            if let Either::Left(_) = select(renewal.as_mut(), pin!(tokio::task::yield_now())).await
            {
                panic!("the renewal did not wait");
            }
            fixture.runner.blackhole.set(false);
            if !answered {
                stale.close();
            }
            // Another caller binds a replacement channel meanwhile.
            *actor.link.borrow_mut() = None;
            actor.owner.borrow_mut().take();
            let replacement = actor.runner_link().await.unwrap();
            let before = renewal_deadline(&actor);
            actor.host().now.set(actor.host().now_ms() + 5_000);
            renewal.await;
            assert!(!replacement.is_closed(), "answered: {answered}");
            let held = Rc::clone(&actor.link.borrow().as_ref().unwrap().0);
            assert!(Rc::ptr_eq(&held, &replacement), "answered: {answered}");
            assert_eq!(renewal_deadline(&actor), before, "answered: {answered}");
        });
    }
}

/// When the owner renewal fires next.
fn renewal_deadline(actor: &LineActor<Host>) -> Option<i64> {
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

/// Watches job 1 of `owner(1)`, which the runner accepted.
fn watch_one(actor: &LineActor<Host>) {
    actor
        .transaction(|protocol| {
            let mut record = journal::host(protocol)?;
            record.accepted = Some(owner(1));
            journal::set_host(protocol, &record)
        })
        .unwrap();
    actor.watch_jobs(vec![1]).unwrap();
}

fn watched(actor: &LineActor<Host>) -> Vec<u32> {
    actor
        .transaction(|protocol| journal::host(protocol))
        .unwrap()
        .watched
}

#[test]
fn the_job_watch_stops_after_a_run_of_failed_runner_reads() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        // The runner accepts the owner the watch reads for.
        actor.dispatch(&fixture.call(1, "call-1")).await.unwrap();
        watch_one(&actor);
        fixture.runner.sever.set(true);
        for _ in 1..line::jobs::WATCH_MAX_FAILURES {
            assert_eq!(
                actor.job_watch().await.unwrap(),
                line::jobs::Watched::Waiting
            );
        }
        assert_eq!(watched(&actor), [1]);
        assert_eq!(actor.job_watch().await.unwrap(), line::jobs::Watched::Idle);
        assert_eq!(watched(&actor), Vec::<u32>::new());

        // A read that succeeds resets the run.
        watch_one(&actor);
        for _ in 1..line::jobs::WATCH_MAX_FAILURES {
            actor.job_watch().await.unwrap();
        }
        fixture.runner.sever.set(false);
        assert_eq!(
            actor.job_watch().await.unwrap(),
            line::jobs::Watched::Waiting
        );
        fixture.runner.sever.set(true);
        assert_eq!(
            actor.job_watch().await.unwrap(),
            line::jobs::Watched::Waiting
        );
        assert_eq!(watched(&actor), [1]);
    });
}

/// Only a runner that holds no owner for the line wakes it
/// (`a_runner_restart_wakes_the_job_watch_at_once`). A terminal read refused
/// for any other reason is a failed read, as an unreachable runner's is.
#[test]
fn a_terminal_read_refused_for_another_reason_is_a_failed_read() {
    local(async {
        let fixture = Fixture::new();
        let floors = fixture.root.join("owners.json");
        *fixture.runner.service.borrow_mut() = service_options(&fixture.root, true, Some(&floors));
        let (actor, _) = fixture.activate();
        actor.dispatch(&fixture.call(1, "call-1")).await.unwrap();
        watch_one(&actor);
        // The runner cannot read its owner floors, so it refuses the read as
        // unsupported, not for the owner.
        std::fs::write(&floors, b"not an owner floor document").unwrap();
        assert_eq!(
            actor.job_watch().await.unwrap(),
            line::jobs::Watched::Waiting
        );
        let record = actor
            .transaction(|protocol| journal::host(protocol))
            .unwrap();
        assert_eq!(
            (record.watched, record.woken, record.watch_failures),
            (vec![1], Vec::new(), 1),
            "{:?}",
            actor.host().reports
        );
    });
}

#[test]
fn the_job_watch_stops_once_its_jobs_outlive_their_runtime_cap() {
    local(async {
        let fixture = Fixture::new();
        let (actor, _) = fixture.activate();
        // The runner accepts the owner the watch reads for.
        actor.dispatch(&fixture.call(1, "call-1")).await.unwrap();
        watch_one(&actor);
        let since = actor.host().now.get();
        actor.host().now.set(since + line::jobs::WATCH_MAX_AGE_MS);
        assert_eq!(
            actor.job_watch().await.unwrap(),
            line::jobs::Watched::Waiting
        );
        assert_eq!(watched(&actor), [1]);
        actor
            .host()
            .now
            .set(since + line::jobs::WATCH_MAX_AGE_MS + 1);
        assert_eq!(actor.job_watch().await.unwrap(), line::jobs::Watched::Idle);
        assert_eq!(watched(&actor), Vec::<u32>::new());
        assert!(
            actor
                .host()
                .reports
                .borrow()
                .iter()
                .any(|report| report.contains("outlived their runtime cap"))
        );
    });
}

#[test]
fn a_control_answered_after_a_reopen_steers_nothing() {
    local(async {
        let fixture = Fixture::new();
        let (actor, signal) = fixture.activate();
        let stop = RunnerCall::recorded_control(
            RunnerVerb::JobsStop,
            serde_json::json!({ "reason": "user", "grace_ms": 2000 }),
            tools_owner(1),
            "user-stop:late".to_owned(),
        );
        // A reopen takes every untaken call while the stop is in flight.
        run_until_cut(&actor, "runner_sent", signal, &stop).await;
        drop(actor);
        let (successor, _) = fixture.activate();
        successor
            .transaction(|protocol| journal::consume_all(protocol))
            .unwrap();
        successor.reconcile_runner(&owner(2)).await;
        let calls = journal_calls(&successor);
        assert!(calls[0].answer.is_some() && calls[0].acked, "{calls:?}");
        let steers = successor
            .transaction(|protocol| line::pending_steers(protocol, "turn"))
            .unwrap();
        assert_eq!(steers, Vec::new());
    });
}

#[test]
fn a_job_number_running_again_can_wake_the_line_again() {
    let fixture = Fixture::new();
    let (actor, _) = fixture.activate();
    actor
        .transaction(|protocol| {
            let mut record = journal::host(protocol)?;
            record.woken = vec![3, 4];
            journal::set_host(protocol, &record)
        })
        .unwrap();
    // A restarted runner numbers a new job 3.
    actor.watch_jobs(vec![3]).unwrap();
    let record = actor
        .transaction(|protocol| journal::host(protocol))
        .unwrap();
    assert_eq!(record.woken, [4]);
    assert_eq!(record.watched, [3]);
}

mod sessions;
mod shell;
