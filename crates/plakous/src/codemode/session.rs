//! A cell session: Code Mode cells keyed by cell id, which outlive the tool
//! call that started them.
//!
//! [`CellSession::exec`] starts a cell and runs it for a yield window;
//! [`CellSession::wait`] runs it for another window, or terminates it. Each
//! returns the output produced since the last observation, and the cell's
//! end once it ended. Every presentation drives this one session: `exec`/`wait`,
//! `exec_js`/`wait_js` and `exec_py`/`wait_py` observe a cell in windows.
//!
//! # Durability
//!
//! A cell that waits on nested calls is written to the [`CellStore`] under
//! `cell:<id>` before any of those calls is sent: its snapshot, its
//! undelivered output and how much output was delivered. Before each nested
//! call is sent, `sent:<id>:<ordinal>` marks it sent; its answer is written
//! under `answer:<id>:<ordinal>` as it arrives. Each nested call runs under a
//! call id derived from the call that started the cell, the cell id and the
//! cell's own request ordinal ([`nested_call_id`]), in a context with the
//! starting call's run, turn and attempt, so a target sees the same key
//! however often the call is sent.
//!
//! A cell restored after a reset sends a request that was never sent. One
//! that was sent but never answered is sent again only when its tool is
//! [replay-safe](NestedTool::replay_safe), and then in a
//! [lookup-only](ToolContext::lookup_only) context: its target answers from
//! what it recorded under the call's id, and one that may have dropped that
//! record runs nothing for an id it holds none of. Any other tool's call answers the cell that its outcome is
//! unknown, so no effect runs twice. Work a cell
//! computed after its last snapshot is redone from that snapshot and the
//! stored answers.
//!
//! A cell that is computing when its window ends stays in this session's
//! memory and goes on at the next `wait`; its record then says it was
//! computing, so a `wait` after a reset reports it lost. A nested call still
//! running when a window ends stays in memory too and is awaited again by
//! the next `wait`. JavaScript `store` values and Python globals of finished
//! cells are kept under `state:*` when [`CellSessionOptions::retain_state`]
//! is set, up to [`CellSessionOptions::max_state_bytes`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, RunId, ToolCorrelation, ToolInputContract, TurnId,
};
use plakous_tools::{
    EffectAuthorizationGrantSource, FrozenToolRegistry, ProgressSink, RegisteredToolId,
    ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId, ToolFuture,
    ToolInvocation, ToolInvocationRequest, ToolPolicy, ToolPolicyDecision, ToolPreempt,
    ToolRegistration, ToolRegistryBuilder, ToolRuntimeError, ToolRuntimeErrorKind,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::executor::{
    CellStore, NestedCall, NestedCallEvent, NestedCallObserver, NestedCallPhase, NestedCallSite,
    NestedTool,
};
use super::{
    Cell, CellValue, Completion, JavaScriptCell, JavaScriptSetup, JavaScriptTool,
    JavaScriptToolKind, Language, Limits, OutputItem, PythonBootstrap, PythonSession, Request,
    Settings, Status, SuspendedCell,
};

const INDEX: &str = "index";
const SENT: &[u8] = b"sent";
/// A sent call whose answer was dropped because its driving call was
/// cancelled.
const CANCELLED: &[u8] = b"cancelled";
const JAVASCRIPT_STATE: &str = "state:javascript";
const PYTHON_STATE: &str = "state:python";
const RECORD_MAGIC: &[u8; 8] = b"PLKCSES\0";

/// Bounds and behaviour of one [`CellSession`].
#[derive(Clone, Debug)]
pub struct CellSessionOptions {
    /// Engine bounds of each JavaScript cell. Its heap bound is the
    /// deployment's to choose; a presentation that names it states this value.
    pub javascript: Limits,
    /// Engine bounds of each Python session.
    pub python: Limits,
    /// Most wall-clock time one cell spends running slices, waits excluded.
    pub max_running: Duration,
    /// Most times one cell waits on nested calls.
    pub max_suspensions: u32,
    /// Most cells open at once.
    pub max_cells: usize,
    /// Keep JavaScript `store` values and Python globals of finished cells
    /// for later cells; at most one Python cell is then open at a time.
    pub retain_state: bool,
    /// Most bytes of retained JavaScript `store` values, and of exported
    /// Python globals. A finished cell whose state is larger keeps its
    /// result; its output says the state was not kept.
    pub max_state_bytes: u64,
}

impl Default for CellSessionOptions {
    /// The hosted default in a 128 MiB isolate shared with the session: a
    /// 16 MiB heap per JavaScript cell and 32 MiB per Python session, a
    /// bounded fuel budget in short slices, 30 s of running per cell.
    fn default() -> Self {
        let javascript = Limits {
            memory_bytes: 16 * 1024 * 1024,
            fuel: Some(20_000_000),
            slice_fuel: 50_000,
            recursion_depth: 400,
            output_bytes: 256 * 1024,
        };
        Self {
            javascript,
            python: Limits {
                memory_bytes: 32 * 1024 * 1024,
                ..javascript
            },
            max_running: Duration::from_secs(30),
            max_suspensions: 64,
            max_cells: 4,
            retain_state: true,
            max_state_bytes: 1024 * 1024,
        }
    }
}

/// Where a cell stands after an observation.
#[derive(Clone, Debug, PartialEq)]
pub enum CellState {
    /// It runs on; observe it with [`CellSession::wait`].
    Running,
    /// It ended; the session forgot it.
    Done(Completion),
    /// [`CellSession::wait`] terminated it.
    Terminated,
    /// It was computing between observations when its activation ended, so
    /// nothing of it is left.
    Lost,
}

/// What one `exec` or `wait` saw of a cell.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    /// The cell's id.
    pub cell: String,
    /// The cell's engine.
    pub language: Language,
    /// Where the cell stands.
    pub state: CellState,
    /// Output produced since the last observation, in order.
    pub output: Vec<OutputItem>,
}

/// Why a session could not start or observe a cell.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CellSessionError {
    /// No open cell has this id.
    #[error("no open cell {0}")]
    UnknownCell(String),
    /// The session refused to open a cell; nothing ran.
    #[error("{0}")]
    Refused(String),
    /// The calling tool call was cancelled; the cell stays open.
    #[error("{0}")]
    Cancelled(String),
    /// A sent call's answer could not be kept; the cell stays open.
    #[error("{0}")]
    OutcomeUnknown(String),
    /// The cell failed on a bound, its engine or the store; it is forgotten.
    #[error("{0}")]
    Failed(String),
}

fn failed(error: impl std::fmt::Display) -> CellSessionError {
    CellSessionError::Failed(error.to_string())
}

/// The call id a cell's nested call runs under: derived from the call that
/// started the cell, the cell id and the cell's request ordinal, so the same
/// request carries the same id after any restore.
///
/// # Errors
///
/// None in practice: the derived UUID is never nil.
pub fn nested_call_id(
    origin: CallId,
    cell: &str,
    ordinal: u64,
) -> Result<CallId, plakous_model::IdentityError> {
    let digest = plakous_model::sha256_bytes(&[
        b"plakous.code-mode.nested-call.v1\0",
        origin.to_string().as_bytes(),
        b"\0",
        cell.as_bytes(),
        b"\0",
        &ordinal.to_be_bytes(),
    ]);
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // An RFC 9562 version 8 (custom) UUID.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        let _ = write!(text, "{byte:02x}");
    }
    CallId::from_str(&text)
}

/// A cell's stored record, beside its snapshot.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Record {
    python: bool,
    /// The run, turn, attempt and call that started the cell: the identity
    /// its nested calls run under, and what their call ids derive from.
    origin_run: String,
    origin_turn: String,
    origin_attempt: String,
    origin_call: String,
    seed: u64,
    /// The snapshot stored with the record is current: the cell waits on
    /// its open requests. Otherwise it was computing.
    waiting: bool,
    /// Output not yet delivered.
    output: Vec<OutputItem>,
    /// Output items delivered so far.
    delivered: u64,
    running_us: u64,
    suspensions: u32,
    /// Request ordinals whose `answer:` or `sent:` rows may exist.
    rows: Vec<u64>,
}

impl Record {
    const fn language(&self) -> Language {
        if self.python {
            Language::Python
        } else {
            Language::JavaScript
        }
    }
}

fn encode(record: &Record, snapshot: Option<&SuspendedCell>) -> Result<Vec<u8>, CellSessionError> {
    let header = serde_json::to_vec(record).map_err(failed)?;
    let length = u32::try_from(header.len()).map_err(failed)?;
    let mut bytes = Vec::with_capacity(12 + header.len());
    bytes.extend_from_slice(RECORD_MAGIC);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&header);
    if let Some(snapshot) = snapshot {
        bytes.extend_from_slice(&snapshot.to_bytes());
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<(Record, Option<SuspendedCell>), CellSessionError> {
    let refused = || CellSessionError::Failed("the stored cell is unreadable".into());
    let rest = bytes
        .strip_prefix(RECORD_MAGIC.as_slice())
        .ok_or_else(refused)?;
    let (length, rest) = rest.split_first_chunk::<4>().ok_or_else(refused)?;
    let length = usize::try_from(u32::from_le_bytes(*length)).map_err(|_| refused())?;
    if rest.len() < length {
        return Err(refused());
    }
    let (header, snapshot) = rest.split_at(length);
    let record = serde_json::from_slice(header).map_err(|_| refused())?;
    let snapshot = (!snapshot.is_empty())
        .then(|| SuspendedCell::from_bytes(snapshot))
        .transpose()
        .map_err(failed)?;
    Ok((record, snapshot))
}

/// The open cells and the next cell id.
#[derive(Debug, Default, Deserialize, Serialize)]
struct Index {
    next: u64,
    /// Open cells and whether each is Python.
    open: Vec<(String, bool)>,
}

/// Whether `key` is one a [`CellSession`] writes in its [`CellStore`]: its
/// index, cell records, nested answers, sent marks and retained state. A
/// host sweeping the store leaves these to the session.
#[must_use]
pub fn is_session_key(key: &str) -> bool {
    key == INDEX
        || ["cell:", "answer:", "sent:", "state:"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

fn cell_key(cell: &str) -> String {
    format!("cell:{cell}")
}

fn answer_key(cell: &str, ordinal: u64) -> String {
    format!("answer:{cell}:{ordinal}")
}

fn sent_key(cell: &str, ordinal: u64) -> String {
    format!("sent:{cell}:{ordinal}")
}

/// The tool-call ordinals a snapshot waits on.
fn tool_ordinals(snapshot: &SuspendedCell) -> Vec<u64> {
    snapshot
        .pending_requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::Tool { call, .. } => Some(call),
            Request::Timer { .. } => None,
        })
        .collect()
}

/// A nested call sent and not yet answered, kept in memory across a window.
struct Flight {
    started: bool,
    ordinal: u64,
    /// The nested call's own cancellation.
    cancel: CancellationToken,
    future: Pin<Box<dyn Future<Output = Result<CellValue, String>> + Send>>,
    /// The target and site, told once the answer is stored.
    target: Arc<dyn NestedCall>,
    site: NestedCallSite,
    /// The call as an observer is told of it.
    event: NestedCallEvent,
}

impl Flight {
    /// Cancels the call and polls it once more, so a target that watches
    /// its cancellation sees it before the call is dropped.
    fn cancel(mut self) {
        self.cancel.cancel();
        if !self.started {
            return;
        }
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let _ = self.future.as_mut().poll(&mut context);
    }
}

/// What became of one nested request this observation.
enum Dispatch {
    /// The cell's answer, without a call: refused, denied or unknown.
    Answer {
        answer: Result<CellValue, String>,
        event: NestedCallEvent,
        sent: bool,
    },
    /// The call is on its way.
    Flight(Flight),
}

enum Raced {
    Answer(Result<CellValue, String>),
    Cancelled,
    Window,
}

/// Awaits `flight` until it answers, `context` is cancelled, or `remaining`
/// passes or a steer or notice ends it early, whichever is first; the
/// flight is polled first.
async fn race(flight: &mut Flight, context: &ToolContext, remaining: Option<Duration>) -> Raced {
    let mut cancelled = std::pin::pin!(context.cancellation().cancelled());
    let windowed = remaining.is_some();
    let mut timer = remaining.map(timer);
    let mut preempt = context.preempt().clone();
    let mut preempted = std::pin::pin!(async move {
        // A closed watch never preempts.
        if preempt
            .wait_for(|preempt| preempts(*preempt))
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    });
    std::future::poll_fn(|context| {
        if cancelled.as_mut().poll(context).is_ready() {
            return Poll::Ready(Raced::Cancelled);
        }
        flight.started = true;
        if let Poll::Ready(answer) = flight.future.as_mut().poll(context) {
            return Poll::Ready(Raced::Answer(answer));
        }
        if let Some(timer) = timer.as_mut()
            && timer.as_mut().poll(context).is_ready()
        {
            return Poll::Ready(Raced::Window);
        }
        if windowed && preempted.as_mut().poll(context).is_ready() {
            return Poll::Ready(Raced::Window);
        }
        Poll::Pending
    })
    .await
}

/// A timer on the host's runtime: the scoped runtime on `wasm32`, Tokio
/// elsewhere.
fn timer(duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    #[cfg(target_arch = "wasm32")]
    return Box::pin(plakous_model::local_runtime::sleep(duration));
    #[cfg(not(target_arch = "wasm32"))]
    Box::pin(tokio::time::sleep(duration))
}

/// The executor of the session's admission registry, which only prepares
/// nested invocations for the policy; targets run them.
struct Unrun;

impl ToolExecutor for Unrun {
    fn execute(self: Arc<Self>, _invocation: ToolInvocation, _context: ToolContext) -> ToolFuture {
        Box::pin(async {
            Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                "a nested tool runs through its target",
            ))
        })
    }
}

/// A cell kept in memory between observations: it was computing.
struct Live {
    cell: Cell,
    record: Record,
}

/// One observation's progress through a cell.
struct Drive {
    record: Record,
    /// The cell, when it is in memory.
    cell: Option<Cell>,
    /// The stored snapshot it waits at, when it is not in memory.
    snapshot: Option<SuspendedCell>,
    /// Ordinals answered into the live cell since its stored snapshot.
    consumed: Vec<u64>,
    /// Something ran or answered since the observation began.
    progressed: bool,
    /// When the window ends, on the session clock.
    deadline: Option<Duration>,
}

enum Slices {
    Done(Completion),
    Expired,
    Waiting,
}

/// Code Mode cells over an embedder's nested tools and [`CellStore`].
pub struct CellSession {
    store: Arc<dyn CellStore>,
    clock: Arc<dyn Clock>,
    nested: Arc<[NestedTool]>,
    /// The nested tools' definitions, which prepare each nested call for
    /// `policy` as a direct call is prepared.
    admission: FrozenToolRegistry,
    policy: Arc<dyn ToolPolicy>,
    options: CellSessionOptions,
    /// The Python a session runs before each cell's source, in place of
    /// one plain wrapper per nested tool.
    python_bootstrap: Option<PythonBootstrap>,
    observer: Option<Arc<dyn NestedCallObserver>>,
    live: Mutex<HashMap<String, Live>>,
    /// Nested calls in flight, by cell.
    flights: Mutex<HashMap<String, Flight>>,
    /// Cells an `exec` or `wait` is driving now.
    driving: Mutex<HashSet<String>>,
    /// Held across each read-modify-write of the index.
    index_lock: Mutex<()>,
    javascript_lock: Mutex<()>,
    /// The index was reconciled with the stored cell records since this
    /// activation began.
    reconciled: AtomicBool,
}

/// Marks a cell driven for as long as it lives.
pub(super) struct Driving<'a> {
    session: &'a CellSession,
    cell: String,
}

impl Driving<'_> {
    /// The driven cell's id.
    #[cfg(test)]
    pub(super) fn cell(&self) -> &str {
        &self.cell
    }
}

impl Drop for Driving<'_> {
    fn drop(&mut self) {
        self.session.driving().remove(&self.cell);
    }
}

impl CellSession {
    /// A session whose cells call `nested`, each call admitted by `policy`
    /// under the nested tool's own definition, keep their records in `store`
    /// and read wall time from `clock`.
    ///
    /// # Errors
    ///
    /// Returns a registration error when the nested tools do not form a
    /// valid registry: a duplicate name, or more tools or schema bytes than
    /// a default registry admits.
    pub fn new(
        store: Arc<dyn CellStore>,
        clock: Arc<dyn Clock>,
        nested: Vec<NestedTool>,
        policy: Arc<dyn ToolPolicy>,
        options: CellSessionOptions,
    ) -> Result<Self, ToolRuntimeError> {
        let mut admission = ToolRegistryBuilder::default();
        for tool in &nested {
            let name = tool.name();
            admission.register(ToolRegistration::new(
                RegisteredToolId::new(format!("plakous.code-mode.nested.{name}.v1"))?,
                ToolExecutorId::new(format!("plakous.code-mode.nested.{name}.executor.v1"))?,
                ToolExecutorBindingIdentity::new(1, &[name.as_bytes()])?,
                tool.definition.clone(),
                Arc::new(Unrun),
            ))?;
        }
        Ok(Self {
            store,
            clock,
            nested: nested.into(),
            admission: admission.freeze(),
            policy,
            options,
            python_bootstrap: None,
            observer: None,
            live: Mutex::new(HashMap::new()),
            flights: Mutex::new(HashMap::new()),
            driving: Mutex::new(HashSet::new()),
            index_lock: Mutex::new(()),
            javascript_lock: Mutex::new(()),
            reconciled: AtomicBool::new(false),
        })
    }

    /// Runs `bootstrap` before each Python cell in place of the plain
    /// wrappers, such as a presentation's typed wrappers over the same
    /// nested tools; its bindings name those tools.
    #[must_use]
    pub fn with_python_bootstrap(mut self, bootstrap: PythonBootstrap) -> Self {
        self.python_bootstrap = Some(bootstrap);
        self
    }

    /// Tells `observer` of each nested call its cells make.
    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn NestedCallObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// The tools its cells may call.
    #[must_use]
    pub fn nested(&self) -> &[NestedTool] {
        &self.nested
    }

    /// Its bounds.
    #[must_use]
    pub const fn options(&self) -> &CellSessionOptions {
        &self.options
    }

    /// Starts a cell of `source` under the calling tool `context` and runs
    /// it until it ends or `window` passes (`None`: until it ends).
    ///
    /// # Errors
    ///
    /// [`CellSessionError::Refused`] when no cell may open; otherwise as
    /// [`Self::wait`].
    pub async fn exec(
        &self,
        language: Language,
        source: &str,
        window: Option<Duration>,
        context: &ToolContext,
    ) -> Result<Observation, CellSessionError> {
        let driving = self.open(language)?;
        self.start(driving, language, source, window, context).await
    }

    /// Runs cell `cell` until it ends or `window` passes, or terminates it.
    /// A nested call in flight when `window`, capped at `context`'s
    /// deadline, passes goes on in memory and the cell stays running.
    ///
    /// # Errors
    ///
    /// [`CellSessionError::UnknownCell`] for no open cell `cell`;
    /// [`CellSessionError::Cancelled`] when `context` is cancelled, which
    /// leaves the cell open; [`CellSessionError::OutcomeUnknown`] when a
    /// sent call's answer could not be kept, also leaving the cell open;
    /// [`CellSessionError::Failed`] when the cell
    /// passed a bound or its engine or store failed, which forgets it.
    pub async fn wait(
        &self,
        cell: &str,
        window: Option<Duration>,
        terminate: bool,
        context: &ToolContext,
    ) -> Result<Observation, CellSessionError> {
        let _driving = self.claim(cell)?;
        let held = self.live().remove(cell);
        let (mut record, live, snapshot) = match held {
            Some(Live { cell, record }) => (record, Some(cell), None),
            None => match self.record(cell)? {
                None => {
                    // A reset between the index and record writes leaves
                    // an entry no `wait` could ever end: drop it.
                    self.forget(cell);
                    return Err(CellSessionError::UnknownCell(cell.to_owned()));
                }
                Some((record, Some(snapshot))) if record.waiting => (record, None, Some(snapshot)),
                Some((record, _)) => {
                    self.forget(cell);
                    return Ok(Observation {
                        cell: cell.to_owned(),
                        language: record.language(),
                        state: CellState::Lost,
                        output: record.output,
                    });
                }
            },
        };
        if terminate {
            if let Some(flight) = self.flights().remove(cell) {
                self.drop_flight(flight);
            }
            if let Some(mut live) = live {
                match &mut live {
                    Cell::JavaScript(javascript) => {
                        javascript.cancel();
                    }
                    Cell::Python(python) => {
                        python.cancel();
                    }
                }
                record.output.extend(live.take_output());
            }
            if record.python && self.options.retain_state {
                // Terminating a Python cell resets its interpreter.
                self.store.remove(PYTHON_STATE);
            }
            self.forget(cell);
            return Ok(Observation {
                cell: cell.to_owned(),
                language: record.language(),
                state: CellState::Terminated,
                output: record.output,
            });
        }
        let drive = Drive {
            record,
            cell: live,
            snapshot,
            consumed: Vec::new(),
            progressed: false,
            deadline: window.map(|window| self.now() + window),
        };
        self.drive(cell, drive, context).await
    }

    /// Forgets cell `cell`, cancelling a nested call it has in flight, and
    /// removes its rows. Best effort.
    pub fn forget(&self, cell: &str) {
        if let Some(flight) = self.flights().remove(cell) {
            self.drop_flight(flight);
        }
        let mut rows = self
            .live()
            .remove(cell)
            .map_or_else(Vec::new, |live| live.record.rows);
        let Ok(record) = self.record(cell) else {
            return;
        };
        if let Some((mut record, _)) = record {
            // A waiting snapshot must never outlive its replay guards.
            if record.waiting {
                record.waiting = false;
                if self.save(cell, &record, None).is_err() {
                    return;
                }
            }
            rows.extend(record.rows);
        }
        rows.sort_unstable();
        rows.dedup();
        self.remove_rows(cell, &rows);
        self.store.remove(&cell_key(cell));
        let _ = self.update_index(|index| index.open.retain(|(open, _)| open != cell));
    }

    /// Opens a cell id for `language`, driven from the moment it is open.
    /// A cell an earlier activation left stays open until a `wait` reports
    /// it.
    pub(super) fn open(&self, language: Language) -> Result<Driving<'_>, CellSessionError> {
        let python = language == Language::Python;
        let exclusive = python && self.options.retain_state;
        let max = self.options.max_cells;
        let mut opened = Err(CellSessionError::Refused(String::new()));
        self.update_index(|index| {
            opened = if index.open.len() >= max {
                let open = index
                    .open
                    .iter()
                    .map(|(cell, _)| cell.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(CellSessionError::Refused(format!(
                    "{max} cells are open ({open}); wait on one or terminate it first"
                )))
            } else if let Some((cell, _)) = index.open.iter().find(|(_, open)| exclusive && *open) {
                Err(CellSessionError::Refused(format!(
                    "Python cell {cell} is still open; wait on it or terminate it first"
                )))
            } else {
                index.next += 1;
                let cell = index.next.to_string();
                index.open.push((cell.clone(), python));
                self.driving().insert(cell.clone());
                Ok(cell)
            };
        })
        .inspect_err(|_| {
            if let Ok(cell) = &opened {
                self.driving().remove(cell);
            }
        })?;
        Ok(Driving {
            session: self,
            cell: opened?,
        })
    }

    /// Starts the cell `driving` opened.
    pub(super) async fn start(
        &self,
        driving: Driving<'_>,
        language: Language,
        source: &str,
        window: Option<Duration>,
        context: &ToolContext,
    ) -> Result<Observation, CellSessionError> {
        let cell = driving.cell.as_str();
        let mut record = Record {
            python: language == Language::Python,
            origin_run: context.run_id().to_string(),
            origin_turn: context.turn_id().to_string(),
            origin_attempt: context.attempt_id().to_string(),
            origin_call: context.call_id().to_string(),
            seed: seed()?,
            waiting: false,
            output: Vec::new(),
            delivered: 0,
            running_us: 0,
            suspensions: 0,
            rows: Vec::new(),
        };
        let deadline = window.map(|window| self.now() + window);
        // Computing until it first waits: a reset before then loses it.
        let begun = self
            .save(cell, &record, None)
            .and_then(|()| self.begin(&record, source));
        let live = match begun {
            Ok((live, notice)) => {
                if let Some(text) = notice {
                    record.output.push(OutputItem::Notify { text });
                }
                live
            }
            Err(error) => {
                self.forget(cell);
                return Err(error);
            }
        };
        let drive = Drive {
            record,
            cell: Some(live),
            snapshot: None,
            consumed: Vec::new(),
            progressed: false,
            deadline,
        };
        self.drive(cell, drive, context).await
    }

    async fn drive(
        &self,
        cell: &str,
        mut drive: Drive,
        context: &ToolContext,
    ) -> Result<Observation, CellSessionError> {
        let language = drive.record.language();
        match self.advance(cell, &mut drive, context).await {
            Ok(Some(completion)) => {
                if let Some(notice) = self.finish(&mut drive, &completion) {
                    drive
                        .record
                        .output
                        .push(OutputItem::Notify { text: notice });
                }
                self.forget(cell);
                Ok(Observation {
                    cell: cell.to_owned(),
                    language,
                    state: CellState::Done(completion),
                    output: drive.record.output,
                })
            }
            Ok(None) => {
                let output = match self.hold(cell, drive, true) {
                    Ok(output) => output,
                    Err(error) => {
                        self.forget(cell);
                        return Err(error);
                    }
                };
                Ok(Observation {
                    cell: cell.to_owned(),
                    language,
                    state: CellState::Running,
                    output,
                })
            }
            // A waiting snapshot was stored before dispatch. Rewriting it
            // during a store outage risks forgetting the sent evidence.
            Err(error @ (CellSessionError::Cancelled(_) | CellSessionError::OutcomeUnknown(_))) => {
                if drive.snapshot.is_none() && self.hold(cell, drive, false).is_err() {
                    self.forget(cell);
                }
                Err(error)
            }
            Err(error) => {
                self.forget(cell);
                Err(error)
            }
        }
    }

    /// Runs the cell until it ends (`Some`) or its window passes (`None`),
    /// through the store at every wait.
    async fn advance(
        &self,
        cell: &str,
        drive: &mut Drive,
        context: &ToolContext,
    ) -> Result<Option<Completion>, CellSessionError> {
        loop {
            if let Some(mut live) = drive.cell.take() {
                let slices = self.run_slices(&mut live, drive, context).await;
                match slices {
                    Ok(Slices::Waiting) => {}
                    Ok(Slices::Done(completion)) => {
                        drive.cell = Some(live);
                        return Ok(Some(completion));
                    }
                    Ok(Slices::Expired) => {
                        drive.cell = Some(live);
                        return Ok(None);
                    }
                    Err(error) => {
                        drive.cell = Some(live);
                        return Err(error);
                    }
                }
                let suspended = live.suspend().map_err(failed)?;
                drop(live);
                if !suspended
                    .pending_requests()
                    .iter()
                    .any(|request| matches!(request, Request::Tool { .. }))
                {
                    return Err(failed("the cell waits on requests nobody answers"));
                }
                drive.record.suspensions += 1;
                if drive.record.suspensions > self.options.max_suspensions {
                    return Err(failed(format!(
                        "the cell waited more than {} times",
                        self.options.max_suspensions
                    )));
                }
                drive.record.waiting = true;
                let pending = tool_ordinals(&suspended);
                let mut rows = std::mem::take(&mut drive.record.rows);
                rows.append(&mut drive.consumed);
                rows.extend(&pending);
                rows.sort_unstable();
                rows.dedup();
                drive.record.rows.clone_from(&rows);
                // Stored before any of its requests is sent, listing every
                // row it may leave, so a reset before the removals below
                // leaves none that `forget` does not find.
                self.save(cell, &drive.record, Some(&suspended))?;
                rows.retain(|ordinal| !pending.contains(ordinal));
                self.remove_rows(cell, &rows);
                drive.record.rows = pending;
                drive.snapshot = Some(suspended);
            }
            let Some(snapshot) = drive.snapshot.as_ref() else {
                return Err(failed("the cell is neither running nor stored"));
            };
            let mut answers = Vec::new();
            for request in snapshot.pending_requests() {
                let (ordinal, tool, input) = match request {
                    Request::Timer { call, .. } => {
                        answers.push((call, Ok(CellValue::Null)));
                        continue;
                    }
                    Request::Tool { call, tool, input } => (call, tool, input),
                };
                if let Some(answer) = self.answer(cell, ordinal)? {
                    // A restored cell reads it again: its observer may not
                    // have been told before the host stopped.
                    let event = self.event(&drive.record, cell, ordinal, &tool)?;
                    self.report(&event, NestedCallPhase::Answered(answer.clone()));
                    answers.push((ordinal, answer));
                    continue;
                }
                if self.expired(drive, context) {
                    return Ok(None);
                }
                context.check_cancelled().map_err(cancelled)?;
                let held = self.flights().remove(cell);
                let mut flight = match held {
                    Some(flight) if flight.ordinal == ordinal => flight,
                    stale => {
                        if let Some(stale) = stale {
                            self.drop_flight(stale);
                        }
                        let event = self.event(&drive.record, cell, ordinal, &tool)?;
                        self.report(&event, NestedCallPhase::Sent(input.clone()));
                        match self
                            .dispatch(&drive.record, cell, ordinal, &tool, input, context, event)
                            .await?
                        {
                            Dispatch::Flight(flight) => flight,
                            Dispatch::Answer {
                                answer,
                                event,
                                sent,
                            } => {
                                self.journal(&event, ordinal, &answer, sent)?;
                                drive.progressed = true;
                                answers.push((ordinal, answer));
                                continue;
                            }
                        }
                    }
                };
                match race(&mut flight, context, self.remaining(drive, context)).await {
                    Raced::Answer(answer) => {
                        // A call that returned because its caller was
                        // cancelled has no answer to keep: it stays sent.
                        if let Err(error) = context.check_cancelled() {
                            self.report(&flight.event, NestedCallPhase::Dropped);
                            return Err(self.mark_cancelled(cell, ordinal, error));
                        }
                        self.journal(&flight.event, ordinal, &answer, true)?;
                        flight.target.stored(&flight.site);
                        drive.progressed = true;
                        answers.push((ordinal, answer));
                    }
                    Raced::Cancelled => {
                        self.drop_flight(flight);
                        return Err(self.mark_cancelled(
                            cell,
                            ordinal,
                            "the calling tool call was cancelled",
                        ));
                    }
                    Raced::Window => {
                        self.flights().insert(cell.to_owned(), flight);
                        return Ok(None);
                    }
                }
            }
            if self.expired(drive, context) {
                return Ok(None);
            }
            let settings = self.settings(&drive.record);
            let mut live = Cell::restore(snapshot, &settings).map_err(failed)?;
            for (ordinal, answer) in answers {
                live.resolve(ordinal, answer).map_err(failed)?;
                drive.consumed.push(ordinal);
            }
            drive.snapshot = None;
            drive.cell = Some(live);
        }
    }

    /// Runs `cell` in fuel slices until it ends, waits only on tool calls,
    /// or its window passes. Between slices it yields to the host's event
    /// loop, so neither a stop nor the host's other events wait on it.
    async fn run_slices(
        &self,
        cell: &mut Cell,
        drive: &mut Drive,
        context: &ToolContext,
    ) -> Result<Slices, CellSessionError> {
        loop {
            let started = self.now();
            let status = cell.run();
            let spent = self.now().saturating_sub(started);
            drive.record.running_us = drive
                .record
                .running_us
                .saturating_add(u64::try_from(spent.as_micros()).unwrap_or(u64::MAX));
            if Duration::from_micros(drive.record.running_us) > self.options.max_running {
                return Err(failed(format!(
                    "cell stopped: it ran longer than {} s",
                    self.options.max_running.as_secs()
                )));
            }
            drive.record.output.extend(cell.take_output());
            drive.progressed = true;
            let mut answered = false;
            for request in cell.take_requests() {
                if let Request::Timer { call, .. } = request {
                    answered |= cell.resolve(call, Ok(CellValue::Null)).is_ok();
                }
            }
            match status {
                Status::Done(completion) => return Ok(Slices::Done(completion)),
                Status::Yielded => {
                    if let Cell::JavaScript(javascript) = cell {
                        javascript.resume_yield();
                    }
                    // `yield_control()` ends the window with the output so far.
                    if drive.deadline.is_some() {
                        return Ok(Slices::Expired);
                    }
                }
                Status::Running => {}
                Status::Waiting if answered => {}
                Status::Waiting => return Ok(Slices::Waiting),
            }
            if self.expired(drive, context) {
                return Ok(Slices::Expired);
            }
            yield_to_host().await;
            context.check_cancelled().map_err(cancelled)?;
        }
    }

    /// Sends nested request `ordinal` of `cell`, or answers it without a
    /// call: an unknown tool, a policy denial, or a call that was sent
    /// before a reset to a tool that is not replay-safe.
    async fn dispatch(
        &self,
        record: &Record,
        cell: &str,
        ordinal: u64,
        tool: &str,
        input: Value,
        context: &ToolContext,
        event: NestedCallEvent,
    ) -> Result<Dispatch, CellSessionError> {
        let mark = self
            .store
            .load(&sent_key(cell, ordinal))
            .map_err(|error| failed(format!("the cell could not be read: {error}")))?;
        let sent = mark.is_some();
        let refusal = |message, event| Dispatch::Answer {
            answer: Err(message),
            event,
            sent,
        };
        let Some(nested) = self.nested.iter().find(|nested| nested.name() == tool) else {
            return Ok(refusal(format!("no tool {tool}"), event));
        };
        if sent && !nested.replay_safe {
            let why = if mark.as_deref() == Some(CANCELLED) {
                "the call driving the cell was cancelled while it ran, so its answer was \
                 not kept"
            } else {
                // The process holding the call ended between observations.
                "the host running the cell stopped before it answered, so its answer was \
                 not kept"
            };
            return Ok(refusal(
                format!(
                    "the outcome of this {tool} call is unknown: it was sent, and {why}; it was \
                     not sent again"
                ),
                event,
            ));
        }
        let origin = CallId::from_str(&record.origin_call).map_err(failed)?;
        let id = nested_call_id(origin, cell, ordinal).map_err(failed)?;
        let (mut nested_context, cancel) =
            match self.admit(record, nested, id, &input, context).await? {
                Ok(admitted) => admitted,
                Err(message) => return Ok(refusal(message, event)),
            };
        context.check_cancelled().map_err(cancelled)?;
        if sent {
            // Sent before under this id: its target may only look it up.
            nested_context = plakous_tools::internal::bind_lookup_only(nested_context);
        } else {
            self.store
                .save(&sent_key(cell, ordinal), SENT)
                .map_err(|error| failed(format!("the call could not be marked sent: {error}")))?;
        }
        let site = NestedCallSite {
            turn: record.origin_turn.clone(),
            call: id.to_string(),
        };
        let target = Arc::clone(&nested.target);
        let (called, at) = (Arc::clone(&target), site.clone());
        Ok(Dispatch::Flight(Flight {
            ordinal,
            cancel,
            started: false,
            future: Box::pin(async move { called.call(input, at, &nested_context).await }),
            target,
            site,
            event,
        }))
    }

    /// Admits nested call `call` of `nested` as the agent runtime admits a
    /// direct call: its input prepared under the tool's definition, then
    /// evaluated by the session's policy. `Ok(Err)` is the refusal the cell
    /// sees. An admitted call's context has the starting call's run, turn
    /// and attempt and its own id, grant, cancellation and progress sink,
    /// and takes the deadline, preemption, environment and claim evidence of
    /// the calling call `context`.
    async fn admit(
        &self,
        record: &Record,
        nested: &NestedTool,
        call: CallId,
        input: &Value,
        context: &ToolContext,
    ) -> Result<Result<(ToolContext, CancellationToken), String>, CellSessionError> {
        let run = RunId::from_str(&record.origin_run).map_err(failed)?;
        let turn = TurnId::from_str(&record.origin_turn).map_err(failed)?;
        let attempt = AttemptId::from_str(&record.origin_attempt).map_err(failed)?;
        let tool = nested.name();
        let raw = match (nested.definition.input(), input) {
            (ToolInputContract::Utf8(_), Value::String(text)) => text.clone(),
            _ => serde_json::to_string(input).map_err(failed)?,
        };
        let invocation = match self.admission.prepare(ToolInvocationRequest::new(
            run,
            turn,
            attempt,
            call,
            nested.definition.name().clone(),
            ToolCorrelation::default(),
            raw,
        )) {
            Ok(invocation) => invocation,
            Err(error) => return Ok(Err(format!("{tool}: {error}"))),
        };
        let revision = self.policy.revision();
        let environment = Arc::clone(context.environment());
        let binding = plakous_tools::internal::authorization_binding(
            &invocation,
            environment.descriptor().clone(),
            revision.clone(),
        )
        .map_err(failed)?;
        // A projected tool is admitted as a direct call of its name is:
        // under the canonical definition of each operation it lowers to.
        for definition in &nested.admitted {
            let request = plakous_tools::internal::policy_request(
                invocation.clone(),
                definition.clone(),
                Arc::clone(&environment),
                revision.clone(),
                binding.clone(),
            );
            match self.policy.evaluate(request).await.map_err(failed)? {
                ToolPolicyDecision::Allowed => {}
                ToolPolicyDecision::Denied(denial) => {
                    return Ok(Err(format!("{tool} was denied: {}", denial.reason())));
                }
                ToolPolicyDecision::DecisionRequired(_) => {
                    return Ok(Err(format!(
                        "{tool} needs an operator decision, which a call from a cell cannot \
                         wait for"
                    )));
                }
                _ => return Ok(Err(format!("{tool} was not admitted"))),
            }
        }
        let grant = plakous_tools::internal::authorization_grant(
            binding,
            EffectAuthorizationGrantSource::Policy,
        );
        let cancel = CancellationToken::new();
        let (progress, _receiver) =
            ProgressSink::channel(1, call, Arc::clone(&self.clock)).map_err(failed)?;
        let nested_context = plakous_tools::internal::tool_context(
            run,
            turn,
            attempt,
            cancel.clone(),
            context.deadline(),
            Arc::clone(&self.clock),
            environment,
            grant,
            progress,
        )
        .with_preempt(context.preempt().clone());
        let nested_context = match context.claim_evidence() {
            Some(claim) => plakous_tools::internal::bind_claim_evidence(nested_context, claim),
            None => nested_context,
        };
        Ok(Ok((nested_context, cancel)))
    }

    /// Nested request `ordinal` of `cell`, to `tool`, as an observer is told
    /// of it, without a phase yet.
    fn event(
        &self,
        record: &Record,
        cell: &str,
        ordinal: u64,
        tool: &str,
    ) -> Result<NestedCallEvent, CellSessionError> {
        let origin = CallId::from_str(&record.origin_call).map_err(failed)?;
        let derived = nested_call_id(origin, cell, ordinal).map_err(failed)?;
        let canonical = match self.nested.iter().find(|nested| nested.name() == tool) {
            Some(nested) if nested.admitted.len() == 1 => {
                nested.admitted[0].name().as_str().to_owned()
            }
            _ => tool.to_owned(),
        };
        Ok(NestedCallEvent {
            origin: record.origin_call.clone(),
            cell: cell.to_owned(),
            call: derived.to_string(),
            tool: tool.to_owned(),
            canonical,
            phase: NestedCallPhase::Dropped,
        })
    }

    /// Tells the observer, if any, that `event`'s call reached `phase`.
    fn report(&self, event: &NestedCallEvent, phase: NestedCallPhase) {
        if let Some(observer) = &self.observer {
            observer.observe(NestedCallEvent {
                phase,
                ..event.clone()
            });
        }
    }

    /// Cancels `flight` and reports it dropped.
    fn drop_flight(&self, flight: Flight) {
        self.report(&flight.event, NestedCallPhase::Dropped);
        flight.cancel();
    }

    /// Records that request `ordinal` was sent and its answer dropped by a
    /// cancelled driving call.
    fn mark_cancelled(
        &self,
        cell: &str,
        ordinal: u64,
        reason: impl std::fmt::Display,
    ) -> CellSessionError {
        match self.store.save(&sent_key(cell, ordinal), CANCELLED) {
            Ok(()) => cancelled(reason),
            Err(error) => cancelled(format!(
                "{reason}; the call could not be marked cancelled: {error}"
            )),
        }
    }

    /// Reports an answer only once the cell can recover it.
    fn journal(
        &self,
        event: &NestedCallEvent,
        ordinal: u64,
        answer: &Result<CellValue, String>,
        sent: bool,
    ) -> Result<(), CellSessionError> {
        let failure = |message| {
            self.report(event, NestedCallPhase::Dropped);
            if sent {
                CellSessionError::OutcomeUnknown(message)
            } else {
                CellSessionError::Failed(message)
            }
        };
        let bytes = serde_json::to_vec(answer)
            .map_err(|error| failure(format!("the answer could not be encoded: {error}")))?;
        self.store
            .save(&answer_key(&event.cell, ordinal), &bytes)
            .map_err(|error| failure(format!("the answer could not be stored: {error}")))?;
        self.report(event, NestedCallPhase::Answered(answer.clone()));
        Ok(())
    }

    /// Removes the answer and sent rows of `ordinals`.
    fn remove_rows(&self, cell: &str, ordinals: &[u64]) {
        for &ordinal in ordinals {
            self.store.remove(&answer_key(cell, ordinal));
            self.store.remove(&sent_key(cell, ordinal));
        }
    }

    /// How long a nested call may hold this observation: until its window
    /// ends, no later than the calling call's deadline. `None` without a
    /// window.
    fn remaining(&self, drive: &Drive, context: &ToolContext) -> Option<Duration> {
        let mut deadline = drive.deadline?;
        if let Some(call) = context.deadline() {
            deadline = deadline.min(Duration::new(call.seconds(), call.nanoseconds()));
        }
        Some(deadline.saturating_sub(self.now()))
    }

    /// Keeps a cell whose window passed, or whose call was cancelled:
    /// a computing cell in memory, a waiting one in the store. With
    /// `deliver`, its undelivered output is returned and counted delivered.
    fn hold(
        &self,
        cell: &str,
        mut drive: Drive,
        deliver: bool,
    ) -> Result<Vec<OutputItem>, CellSessionError> {
        let output = if deliver {
            let output = std::mem::take(&mut drive.record.output);
            drive.record.delivered += output.len() as u64;
            output
        } else {
            Vec::new()
        };
        if let Some(live) = drive.cell {
            drive.record.waiting = false;
            drive.record.rows.append(&mut drive.consumed);
            self.save(cell, &drive.record, None)?;
            self.remove_rows(cell, &drive.record.rows);
            drive.record.rows.clear();
            self.live().insert(
                cell.to_owned(),
                Live {
                    cell: live,
                    record: drive.record,
                },
            );
        } else {
            self.save(cell, &drive.record, drive.snapshot.as_ref())?;
        }
        Ok(output)
    }

    /// Keeps a finished cell's retained state. Returns a notice for its
    /// output when the state was not kept; the cell's result stands.
    fn finish(&self, drive: &mut Drive, completion: &Completion) -> Option<String> {
        if !self.options.retain_state {
            return None;
        }
        let max = self.options.max_state_bytes;
        match drive.cell.as_mut() {
            Some(Cell::JavaScript(_)) if !completion.stored.is_empty() => {
                let _guard = self
                    .javascript_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let kept = self.stored_values().and_then(|mut stored| {
                    stored.extend(completion.stored.clone());
                    serde_json::to_vec(&stored).map_err(failed)
                });
                let bytes = match kept {
                    Ok(bytes) => bytes,
                    Err(error) => return Some(format!("store() values were not kept: {error}")),
                };
                if bytes.len() as u64 > max {
                    return Some(format!(
                        "store() values were not kept: together they exceed {max} bytes; \
                         earlier values stay"
                    ));
                }
                self.store
                    .save(JAVASCRIPT_STATE, &bytes)
                    .err()
                    .map(|error| format!("store() values were not kept: {error}"))
            }
            Some(Cell::Python(session)) if !session.is_poisoned() => {
                let kept = session
                    .export_globals(max)
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| {
                        self.store
                            .save(PYTHON_STATE, &bytes)
                            .map_err(|error| error.to_string())
                    });
                kept.err().map(|error| {
                    // Stale globals would be worse than none.
                    self.store.remove(PYTHON_STATE);
                    format!(
                        "Python globals were not kept ({error}); the next cell starts \
                         without them"
                    )
                })
            }
            _ => None,
        }
    }

    /// A new cell of `source`, with the session's retained state, and a
    /// notice for its output when that state could not be restored.
    fn begin(
        &self,
        record: &Record,
        source: &str,
    ) -> Result<(Cell, Option<String>), CellSessionError> {
        let settings = self.settings(record);
        let mut notice = None;
        let cell = match record.language() {
            Language::JavaScript => {
                let globals = super::presentation::javascript_globals(
                    self.nested.iter().map(NestedTool::name),
                );
                let setup = JavaScriptSetup {
                    tools: self
                        .nested
                        .iter()
                        .zip(globals)
                        .map(|(tool, name)| JavaScriptTool {
                            name,
                            tool: tool.name().to_owned(),
                            kind: match (tool.kind, tool.definition.input()) {
                                (super::executor::NestedKind::Search, _) => {
                                    JavaScriptToolKind::Search
                                }
                                (super::executor::NestedKind::Call, _) => JavaScriptToolKind::Call,
                                (_, ToolInputContract::Utf8(_)) => JavaScriptToolKind::Freeform,
                                _ => JavaScriptToolKind::Function,
                            },
                            description: tool.definition.description().to_owned(),
                            input_schema: tool.schema.clone(),
                        })
                        .collect(),
                    stored: if self.options.retain_state {
                        self.stored_values()?
                    } else {
                        BTreeMap::new()
                    },
                    input: Value::Object(Map::new()),
                };
                Cell::JavaScript(Box::new(
                    JavaScriptCell::start(source, &setup, settings).map_err(failed)?,
                ))
            }
            Language::Python => {
                let bootstrap = match &self.python_bootstrap {
                    Some(custom) => Some(custom.clone()),
                    None => super::presentation::python_bootstrap(
                        &self
                            .nested
                            .iter()
                            .map(NestedTool::catalog)
                            .collect::<Vec<_>>(),
                    )
                    .map_err(failed)?,
                };
                let mut session =
                    PythonSession::new(bootstrap.clone(), settings.clone()).map_err(failed)?;
                if self.options.retain_state
                    && let Some(globals) = self.store.load(PYTHON_STATE).map_err(failed)?
                    && let Err(error) = session.import_globals(&globals)
                {
                    // Globals that cannot be restored would fail every
                    // later cell: drop them and start this one without.
                    self.store.remove(PYTHON_STATE);
                    session = PythonSession::new(bootstrap, settings).map_err(failed)?;
                    notice = Some(format!(
                        "Python globals from earlier cells could not be restored ({error}), so \
                         they were reset; this cell starts without them"
                    ));
                }
                session.start(source).map_err(failed)?;
                Cell::Python(Box::new(session))
            }
        };
        Ok((cell, notice))
    }

    fn settings(&self, record: &Record) -> Settings {
        let clock = Arc::clone(&self.clock);
        Settings {
            limits: if record.python {
                self.options.python
            } else {
                self.options.javascript
            },
            clock: Some(Arc::new(move || {
                let now = clock.now();
                Duration::new(now.seconds(), now.nanoseconds()).as_secs_f64() * 1000.0
            })),
            random_seed: record.seed,
        }
    }

    fn stored_values(&self) -> Result<BTreeMap<String, Value>, CellSessionError> {
        self.store
            .load(JAVASCRIPT_STATE)
            .map_err(failed)?
            .map_or_else(
                || Ok(BTreeMap::new()),
                |bytes| serde_json::from_slice(&bytes).map_err(failed),
            )
    }

    fn answer(
        &self,
        cell: &str,
        ordinal: u64,
    ) -> Result<Option<Result<CellValue, String>>, CellSessionError> {
        self.store
            .load(&answer_key(cell, ordinal))
            .map_err(|error| failed(format!("the answer could not be read: {error}")))?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(failed))
            .transpose()
    }

    fn record(
        &self,
        cell: &str,
    ) -> Result<Option<(Record, Option<SuspendedCell>)>, CellSessionError> {
        self.store
            .load(&cell_key(cell))
            .map_err(|error| failed(format!("the cell could not be read: {error}")))?
            .map(|bytes| decode(&bytes))
            .transpose()
    }

    fn save(
        &self,
        cell: &str,
        record: &Record,
        snapshot: Option<&SuspendedCell>,
    ) -> Result<(), CellSessionError> {
        self.store
            .save(&cell_key(cell), &encode(record, snapshot)?)
            .map_err(|error| failed(format!("the suspended cell could not be stored: {error}")))
    }

    fn index(&self) -> Result<Index, CellSessionError> {
        self.store.load(INDEX).map_err(failed)?.map_or_else(
            || Ok(Index::default()),
            |bytes| serde_json::from_slice(&bytes).map_err(failed),
        )
    }

    /// Changes the index. The first change of an activation also drops the
    /// open cells an earlier one left without a record, which a reset
    /// between the separate index and record writes of an open or a forget
    /// leaves; `next` stays as it was, so no id is taken twice.
    fn update_index(&self, change: impl FnOnce(&mut Index)) -> Result<(), CellSessionError> {
        let _held = self
            .index_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut index = self.index()?;
        let reconcile = !self.reconciled.load(Ordering::Acquire);
        if reconcile {
            index.open.retain(|(cell, _)| {
                self.live().contains_key(cell)
                    || self.driving().contains(cell)
                    || !matches!(self.store.load(&cell_key(cell)), Ok(None))
            });
        }
        change(&mut index);
        let bytes = serde_json::to_vec(&index).map_err(failed)?;
        self.store.save(INDEX, &bytes).map_err(failed)?;
        if reconcile {
            self.reconciled.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, Live>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn flights(&self) -> MutexGuard<'_, HashMap<String, Flight>> {
        self.flights.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn driving(&self) -> MutexGuard<'_, HashSet<String>> {
        self.driving.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks `cell` driven, or refuses when another call drives it.
    fn claim(&self, cell: &str) -> Result<Driving<'_>, CellSessionError> {
        if !self.driving().insert(cell.to_owned()) {
            return Err(CellSessionError::Refused(format!(
                "cell {cell} is already being observed"
            )));
        }
        Ok(Driving {
            session: self,
            cell: cell.to_owned(),
        })
    }

    /// Whether the window passed or a steer or notice ended it early.
    fn expired(&self, drive: &Drive, context: &ToolContext) -> bool {
        drive.progressed
            && drive.deadline.is_some_and(|deadline| {
                self.now() >= deadline || preempts(*context.preempt().borrow())
            })
    }

    /// The wall clock as time since the epoch.
    fn now(&self) -> Duration {
        let now = self.clock.now();
        Duration::new(now.seconds(), now.nanoseconds())
    }
}

/// A steer or notice waiting for the model ends a window early, as it ends
/// the process tools' waits.
const fn preempts(preempt: ToolPreempt) -> bool {
    matches!(preempt, ToolPreempt::Steer | ToolPreempt::Notice(_))
}

fn cancelled(error: impl std::fmt::Display) -> CellSessionError {
    CellSessionError::Cancelled(error.to_string())
}

/// Lets the host's other work run between fuel slices.
async fn yield_to_host() {
    #[cfg(all(target_arch = "wasm32", feature = "wasm-runtime"))]
    crate::runtime::yield_now().await;
    // Elsewhere, wake at once and return pending, so the executor polls its
    // other tasks before this one again.
    #[cfg(not(all(target_arch = "wasm32", feature = "wasm-runtime")))]
    {
        let mut yielded = false;
        std::future::poll_fn(|context| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                context.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }
}

/// A random seed from the platform's entropy.
fn seed() -> Result<u64, CellSessionError> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| failed("no entropy for the cell"))?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(all(test, unix))]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
