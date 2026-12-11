//! A cell session: Code Mode cells keyed by cell id, which outlive the tool
//! call that started them.
//!
//! [`CellSession::exec`] starts a cell and runs it for a yield window;
//! [`CellSession::wait`] runs it for another window, or terminates it. Each
//! returns the output produced since the last observation, and the cell's
//! end once it ended. Every presentation drives this one session: `code_js`
//! and `code_py` run a cell to its end in one call, and `exec`/`wait`,
//! `exec_js`/`wait_js` and `exec_py`/`wait_py` observe it in windows.
//!
//! # Durability
//!
//! A cell that waits on nested calls is written to the [`CellStore`] under
//! `cell:<id>` before any of those calls is sent: its snapshot, its
//! undelivered output and how much output was delivered. Each answer is
//! written under `answer:<id>:<ordinal>` as it arrives. Each nested call runs
//! under a call id derived from the call that started the cell, the cell id
//! and the cell's own request ordinal ([`nested_call_id`]), so a cell
//! restored after a reset sends a request that was never answered again
//! under the same id, and a target that journals by call id answers it from
//! its record. Work a cell computed after its last snapshot is redone.
//!
//! A cell that is computing when its window ends stays in this session's
//! memory and goes on at the next `wait`; its record then says it was
//! computing, so a `wait` after a reset reports it lost. JavaScript `store`
//! values and Python globals of finished cells are kept under `state:*`
//! when [`CellSessionOptions::retain_state`] is set.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use plakous_model::{CallId, Clock};
use plakous_tools::{ProgressSink, ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::executor::{CellStore, NestedCallSite, NestedTool};
use super::{
    Cell, CellValue, Completion, JavaScriptCell, JavaScriptSetup, JavaScriptTool,
    JavaScriptToolKind, Language, Limits, OutputItem, PythonBinding, PythonBootstrap, PythonInput,
    PythonSession, Request, Settings, Status, SuspendedCell,
};

const INDEX: &str = "index";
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
    /// It was computing when its activation ended, so nothing of it is left.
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
    /// The turn and call that started the cell, which its nested call ids
    /// derive from.
    origin_turn: String,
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

fn cell_key(cell: &str) -> String {
    format!("cell:{cell}")
}

fn answer_key(cell: &str, ordinal: u64) -> String {
    format!("answer:{cell}:{ordinal}")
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
    options: CellSessionOptions,
    live: Mutex<HashMap<String, Live>>,
    /// Cells an `exec` or `wait` is driving now.
    driving: Mutex<HashSet<String>>,
}

/// Marks a cell driven for as long as it lives.
struct Driving<'a> {
    session: &'a CellSession,
    cell: String,
}

impl Drop for Driving<'_> {
    fn drop(&mut self) {
        self.session.driving().remove(&self.cell);
    }
}

impl CellSession {
    /// A session whose cells call `nested`, keep their records in `store`
    /// and read wall time from `clock`.
    #[must_use]
    pub fn new(
        store: Arc<dyn CellStore>,
        clock: Arc<dyn Clock>,
        nested: Vec<NestedTool>,
        options: CellSessionOptions,
    ) -> Self {
        Self {
            store,
            clock,
            nested: nested.into(),
            options,
            live: Mutex::new(HashMap::new()),
            driving: Mutex::new(HashSet::new()),
        }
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
        let cell = self.open(language)?;
        self.start(&cell, language, source, window, context).await
    }

    /// Runs cell `cell` until it ends or `window` passes, or terminates it.
    ///
    /// # Errors
    ///
    /// [`CellSessionError::UnknownCell`] for no open cell `cell`;
    /// [`CellSessionError::Cancelled`] when `context` is cancelled, which
    /// leaves the cell open; [`CellSessionError::Failed`] when the cell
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
                None => return Err(CellSessionError::UnknownCell(cell.to_owned())),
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

    /// Forgets cell `cell` and its stored answers. Best effort.
    pub fn forget(&self, cell: &str) {
        self.live().remove(cell);
        if let Ok(Some((_, Some(snapshot)))) = self.record(cell) {
            for request in snapshot.pending_requests() {
                self.store.remove(&answer_key(cell, request.call()));
            }
        }
        self.store.remove(&cell_key(cell));
        let _ = self.update_index(|index| index.open.retain(|(open, _)| open != cell));
    }

    /// Opens a cell id for `language`, after forgetting open cells an
    /// earlier activation left computing.
    pub(super) fn open(&self, language: Language) -> Result<String, CellSessionError> {
        let stale = {
            let index = self.index()?;
            let live = self.live();
            let driving = self.driving();
            index
                .open
                .into_iter()
                .filter(|(cell, _)| !live.contains_key(cell) && !driving.contains(cell))
                .map(|(cell, _)| cell)
                .collect::<Vec<_>>()
        };
        for cell in stale {
            if !matches!(self.record(&cell), Ok(Some((record, _))) if record.waiting) {
                self.forget(&cell);
            }
        }
        let python = language == Language::Python;
        let exclusive = python && self.options.retain_state;
        let max = self.options.max_cells;
        let mut opened = Err(CellSessionError::Refused(String::new()));
        self.update_index(|index| {
            opened = if index.open.len() >= max {
                Err(CellSessionError::Refused(format!(
                    "{max} cells are open; wait on one or terminate it first"
                )))
            } else if let Some((cell, _)) = index.open.iter().find(|(_, open)| exclusive && *open) {
                Err(CellSessionError::Refused(format!(
                    "Python cell {cell} is still open; wait on it or terminate it first"
                )))
            } else {
                index.next += 1;
                let cell = index.next.to_string();
                index.open.push((cell.clone(), python));
                Ok(cell)
            };
        })?;
        opened
    }

    /// Starts opened cell `cell`.
    pub(super) async fn start(
        &self,
        cell: &str,
        language: Language,
        source: &str,
        window: Option<Duration>,
        context: &ToolContext,
    ) -> Result<Observation, CellSessionError> {
        let _driving = self.claim(cell)?;
        let record = Record {
            python: language == Language::Python,
            origin_turn: context.turn_id().to_string(),
            origin_call: context.call_id().to_string(),
            seed: seed()?,
            waiting: false,
            output: Vec::new(),
            delivered: 0,
            running_us: 0,
            suspensions: 0,
        };
        let deadline = window.map(|window| self.now() + window);
        // Computing until it first waits: a reset before then loses it.
        let begun = self
            .save(cell, &record, None)
            .and_then(|()| self.begin(&record, source));
        let live = match begun {
            Ok(live) => live,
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
                let finished = self.finish(cell, &mut drive, &completion);
                self.forget(cell);
                finished?;
                Ok(Observation {
                    cell: cell.to_owned(),
                    language,
                    state: CellState::Done(completion),
                    output: drive.record.output,
                })
            }
            Ok(None) => {
                let output = self.hold(cell, drive, true)?;
                Ok(Observation {
                    cell: cell.to_owned(),
                    language,
                    state: CellState::Running,
                    output,
                })
            }
            Err(error @ CellSessionError::Cancelled(_)) => {
                let _ = self.hold(cell, drive, false);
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
                // Stored before any of its requests is sent.
                self.save(cell, &drive.record, Some(&suspended))?;
                for ordinal in drive.consumed.drain(..) {
                    self.store.remove(&answer_key(cell, ordinal));
                }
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
                    answers.push((ordinal, answer));
                    continue;
                }
                if self.expired(drive) {
                    return Ok(None);
                }
                context.check_cancelled().map_err(cancelled)?;
                let answer = self
                    .call_nested(&drive.record, cell, ordinal, &tool, input, context)
                    .await?;
                let bytes = serde_json::to_vec(&answer).map_err(failed)?;
                self.store
                    .save(&answer_key(cell, ordinal), &bytes)
                    .map_err(|error| failed(format!("the answer could not be stored: {error}")))?;
                drive.progressed = true;
                answers.push((ordinal, answer));
            }
            if self.expired(drive) {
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
            if Duration::from_micros(drive.record.running_us) > self.options.max_running {
                return Err(failed(format!(
                    "cell stopped: it ran longer than {} s",
                    self.options.max_running.as_secs()
                )));
            }
            if self.expired(drive) {
                return Ok(Slices::Expired);
            }
            yield_to_host().await;
            context.check_cancelled().map_err(cancelled)?;
        }
    }

    /// Runs one nested call under its own derived id and context.
    async fn call_nested(
        &self,
        record: &Record,
        cell: &str,
        ordinal: u64,
        tool: &str,
        input: Value,
        context: &ToolContext,
    ) -> Result<Result<CellValue, String>, CellSessionError> {
        let Some(nested) = self.nested.iter().find(|nested| nested.name == tool) else {
            return Ok(Err(format!("no tool {tool}")));
        };
        let origin = CallId::from_str(&record.origin_call).map_err(failed)?;
        let id = nested_call_id(origin, cell, ordinal).map_err(failed)?;
        let nested_context = self.nested_context(context, id)?;
        let site = NestedCallSite {
            turn: record.origin_turn.clone(),
            call: id.to_string(),
        };
        Ok(nested.target.call(input, site, &nested_context).await)
    }

    /// The context of nested call `call`: the calling tool call's run, turn,
    /// attempt, cancellation, preemption, deadline, environment, grant and
    /// claim evidence, under its own call id and progress sink.
    fn nested_context(
        &self,
        context: &ToolContext,
        call: CallId,
    ) -> Result<ToolContext, CellSessionError> {
        let (progress, _receiver) =
            ProgressSink::channel(1, call, Arc::clone(&self.clock)).map_err(failed)?;
        let nested = plakous_tools::internal::tool_context(
            context.run_id(),
            context.turn_id(),
            context.attempt_id(),
            context.cancellation().clone(),
            context.deadline(),
            Arc::clone(&self.clock),
            Arc::clone(context.environment()),
            context.authorization_grant().clone(),
            progress,
        )
        .with_preempt(context.preempt().clone());
        Ok(match context.claim_evidence() {
            Some(claim) => plakous_tools::internal::bind_claim_evidence(nested, claim),
            None => nested,
        })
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
            self.save(cell, &drive.record, None)?;
            for ordinal in drive.consumed {
                self.store.remove(&answer_key(cell, ordinal));
            }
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

    /// Keeps a finished cell's retained state and drops its answers.
    fn finish(
        &self,
        cell: &str,
        drive: &mut Drive,
        completion: &Completion,
    ) -> Result<(), CellSessionError> {
        for ordinal in drive.consumed.drain(..) {
            self.store.remove(&answer_key(cell, ordinal));
        }
        if !self.options.retain_state {
            return Ok(());
        }
        match drive.cell.as_mut() {
            Some(Cell::JavaScript(_)) if !completion.stored.is_empty() => {
                let mut stored = self.stored_values()?;
                stored.extend(completion.stored.clone());
                let bytes = serde_json::to_vec(&stored).map_err(failed)?;
                self.store.save(JAVASCRIPT_STATE, &bytes).map_err(failed)
            }
            Some(Cell::Python(session)) if !session.is_poisoned() => {
                let bytes = session
                    .export_globals(self.options.python.memory_bytes)
                    .map_err(failed)?;
                self.store.save(PYTHON_STATE, &bytes).map_err(failed)
            }
            _ => Ok(()),
        }
    }

    /// A new cell of `source`, with the session's retained state.
    fn begin(&self, record: &Record, source: &str) -> Result<Cell, CellSessionError> {
        let settings = self.settings(record);
        Ok(match record.language() {
            Language::JavaScript => {
                let setup = JavaScriptSetup {
                    tools: self
                        .nested
                        .iter()
                        .map(|tool| JavaScriptTool {
                            name: tool.member(),
                            tool: tool.name.clone(),
                            kind: JavaScriptToolKind::Function,
                            description: tool.description.clone(),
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
                let mut bootstrap = String::new();
                let mut bindings = Vec::new();
                for (index, tool) in self.nested.iter().enumerate() {
                    let private = format!("_plakous_host_{index}");
                    let _ = writeln!(
                        bootstrap,
                        "async def {}(*args, **kwargs):\n    return await {private}(*args, **kwargs)",
                        tool.member()
                    );
                    bindings.push(PythonBinding {
                        function: private,
                        tool: tool.name.clone(),
                        input: PythonInput::Dictionary,
                    });
                }
                let mut session = PythonSession::new(
                    Some(PythonBootstrap {
                        source: bootstrap,
                        bindings,
                    }),
                    settings,
                )
                .map_err(failed)?;
                if self.options.retain_state
                    && let Some(globals) = self.store.load(PYTHON_STATE).map_err(failed)?
                {
                    session.import_globals(&globals).map_err(failed)?;
                }
                session.start(source).map_err(failed)?;
                Cell::Python(Box::new(session))
            }
        })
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

    fn update_index(&self, change: impl FnOnce(&mut Index)) -> Result<(), CellSessionError> {
        let mut index = self.index()?;
        change(&mut index);
        let bytes = serde_json::to_vec(&index).map_err(failed)?;
        self.store.save(INDEX, &bytes).map_err(failed)
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, Live>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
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

    fn expired(&self, drive: &Drive) -> bool {
        drive.progressed
            && drive
                .deadline
                .is_some_and(|deadline| self.now() >= deadline)
    }

    /// The wall clock as time since the epoch.
    fn now(&self) -> Duration {
        let now = self.clock.now();
        Duration::new(now.seconds(), now.nanoseconds())
    }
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
                std::task::Poll::Ready(())
            } else {
                yielded = true;
                context.waker().wake_by_ref();
                std::task::Poll::Pending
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
