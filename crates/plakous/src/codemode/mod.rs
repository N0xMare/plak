//! In-process Code Mode engines: JavaScript and TypeScript on djs, Python on
//! micro-monty.
//!
//! Both engines are pure Rust and build for `wasm32-unknown-unknown`. They
//! read no clock, randomness or environment of their own: the host supplies
//! a [`Settings::clock`] and a random seed, and nothing here touches threads,
//! processes or `std::time::Instant`.
//!
//! A cell is driven by its host. [`Cell::run`] runs one fuel slice and reports
//! a [`Status`]; requests the cell made (tool calls, timers) are taken with
//! [`Cell::take_requests`] and answered with [`Cell::resolve`], in any order.
//! A cell that waits on requests can be suspended to bytes with
//! [`Cell::suspend`], dropped, restored in another process or another target
//! with [`Cell::restore`], and given the results there: the durable form a
//! Durable Object keeps across slow tool calls. [`run_to_completion`] answers
//! every request at once for hosts whose tools finish synchronously.
//!
//! A [`CellSession`] keeps cells by cell id in an embedder's [`CellStore`],
//! so a cell outlives the tool call that started it: `exec` starts one and
//! `wait` observes it in yield windows, and each nested call runs under its
//! own derived call id ([`nested_call_id`]). [`code_mode_registrations`]
//! packages the session as the `exec` and `wait` tools, and [`presentation`]
//! holds their text.

#![forbid(unsafe_code)]

mod executor;
mod javascript;
pub mod presentation;
mod python;
mod runtime;
mod session;
mod suspend;
mod value;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

pub use executor::{
    CellStore, CellStoreError, MemoryCellStore, NestedCall, NestedCallEvent, NestedCallFuture,
    NestedCallObserver, NestedCallPhase, NestedCallSite, NestedTool, cell_value, returns_of,
};
pub use javascript::{JavaScriptCell, JavaScriptSetup, JavaScriptTool, JavaScriptToolKind};
pub use python::{PythonBinding, PythonBootstrap, PythonInput, PythonSession};
pub use runtime::{
    CodeMode, CodeModeCells, CodeModeTools, EXEC_TOOL_NAME, WAIT_TOOL_NAME, code_mode_pack,
    code_mode_registrations,
};
pub use session::{
    CellSession, CellSessionError, CellSessionOptions, CellState, Observation, is_session_key,
    nested_call_id,
};
pub use suspend::SuspendedCell;
pub use value::{CellValue, MAX_CELL_VALUE_DEPTH, json_depth};

const MAX_ARGUMENT_BYTES: usize = 1024 * 1024;
const MAX_OUTSTANDING_CALLS: usize = 16;

/// The engine a cell runs on.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Language {
    /// djs: JavaScript, with TypeScript erased while parsing.
    JavaScript,
    /// micro-monty: a Python 3.14 subset.
    Python,
}

impl Language {
    /// The engine and its exact pinned revision, as engine contracts record it.
    #[must_use]
    pub const fn engine(self) -> &'static str {
        match self {
            Self::JavaScript => "djs",
            Self::Python => "micro-monty",
        }
    }

    /// The exact upstream source revision this build links.
    #[must_use]
    pub const fn revision(self) -> &'static str {
        match self {
            Self::JavaScript => "21eda41a0258f8a9501971e0ecf0936f5e5fecdc",
            Self::Python => "87327a6eab7e99d0912b1bdfa0441bb9af6953ff",
        }
    }
}

/// Resource bounds of one cell (JavaScript) or one session (Python).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Interpreter heap bytes. Exhaustion stops a JavaScript cell and raises
    /// `MemoryError` in Python.
    pub memory_bytes: u64,
    /// Fuel per cell (engine instruction cost units); `None` is unbounded.
    /// An exhausted budget stops the cell with [`StopReason::Fuel`].
    pub fuel: Option<u64>,
    /// Fuel per [`Cell::run`]: how often the host gets control back.
    pub slice_fuel: u64,
    /// Python frame depth (`RecursionError` beyond). JavaScript bounds its
    /// value stack instead and raises `RangeError`.
    pub recursion_depth: u32,
    /// Text output bytes per cell, across every [`Cell::take_output`] and
    /// suspension. Output past it stops the cell with a resource-limit
    /// error at once, so a printing loop cannot buffer or spin past it.
    /// `image(...)` output has its own bound, the tool result's.
    pub output_bytes: u64,
}

impl Limits {
    /// The product JavaScript bounds: a 64 MiB heap, 8 MiB of output and no
    /// fuel cap.
    pub const JAVASCRIPT: Self = Self {
        memory_bytes: 64 * 1024 * 1024,
        fuel: None,
        slice_fuel: 200_000,
        recursion_depth: 1000,
        output_bytes: 8 * 1024 * 1024,
    };

    /// The product Python bounds: a 256 MiB heap, 1 MiB of printed output
    /// and no fuel cap.
    pub const PYTHON: Self = Self {
        memory_bytes: 256 * 1024 * 1024,
        fuel: None,
        slice_fuel: 100_000,
        recursion_depth: 1000,
        output_bytes: 1024 * 1024,
    };
}

/// Most images one cell shows the model with `image(...)`: the most one
/// request keeps resident (`plakous_model::ResidentImageBudget`).
const MAX_CELL_IMAGES: u64 = 20;

/// What one image costs in a tool result beyond its data URL: the part's
/// JSON envelope, which is at most 90 bytes for a png, jpeg, gif or webp.
const IMAGE_PART_ENVELOPE: u64 = 96;

/// Room a cell's result keeps beside its images for its status line and an
/// omission note.
const RESULT_HEAD_ROOM: u64 = 256;

/// Most bytes a cell's `image(...)` output takes, each image's data URL and
/// [`IMAGE_PART_ENVELOPE`], counted apart from [`Limits::output_bytes`]: the
/// agent runtime's bound on one tool result, less [`RESULT_HEAD_ROOM`]. One
/// largest normalized tool-result image fits; a second does not.
const MAX_CELL_IMAGE_BYTES: u64 = plakous_tools::MAX_TOOL_OUTCOME_BYTES as u64 - RESULT_HEAD_ROOM;

/// What the image at `url` costs against [`MAX_CELL_IMAGE_BYTES`].
fn image_cost(url: &str) -> u64 {
    u64::try_from(url.len())
        .unwrap_or(u64::MAX)
        .saturating_add(IMAGE_PART_ENVELOPE)
}

/// The images one cell showed, taken or not, and what they cost, against
/// [`MAX_CELL_IMAGES`] and [`MAX_CELL_IMAGE_BYTES`].
#[derive(Clone, Copy, Debug, Default)]
struct ImageBudget {
    images: u64,
    bytes: u64,
}

impl ImageBudget {
    /// Counts the image at `url`, or refuses it once either bound is passed.
    fn admit(&mut self, url: &str) -> Result<(), Completion> {
        self.images += 1;
        self.bytes = self.bytes.saturating_add(image_cost(url));
        if self.images > MAX_CELL_IMAGES || self.bytes > MAX_CELL_IMAGE_BYTES {
            return Err(Completion::image_limit(self.images));
        }
        Ok(())
    }
}

/// `bytes` as people read a bound: whole MiB or KiB where exact.
fn byte_size(bytes: u64) -> String {
    match bytes {
        0 => "0 bytes".to_owned(),
        _ if bytes.is_multiple_of(1024 * 1024) => format!("{} MiB", bytes >> 20),
        _ if bytes.is_multiple_of(1024) => format!("{} KiB", bytes >> 10),
        _ => format!("{bytes} bytes"),
    }
}

/// The wall clock a cell reads, in milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// What a host gives a cell besides its source: bounds, clock and seed.
#[derive(Clone)]
pub struct Settings {
    /// Resource bounds.
    pub limits: Limits,
    /// What `Date.now()`, `time.time()` and `datetime.now()` read. Without
    /// one the clock reads the epoch.
    pub clock: Option<Clock>,
    /// The seed of JavaScript's `Math.random`. Python's `random` needs an
    /// explicit seed from the cell itself.
    pub random_seed: u64,
}

impl Settings {
    /// `limits` with the system clock on native targets and the epoch on
    /// `wasm32`, where the host supplies its own clock.
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            clock: system_clock(),
            random_seed: 0,
        }
    }

    fn now_ms(&self) -> f64 {
        self.clock.as_ref().map_or(0.0, |clock| clock())
    }
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Settings")
            .field("limits", &self.limits)
            .field("clock", &self.clock.is_some())
            .field("random_seed", &self.random_seed)
            .finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the wasm32 build has no system clock, so both builds return an option"
)]
fn system_clock() -> Option<Clock> {
    Some(Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
    }))
}

#[cfg(target_arch = "wasm32")]
fn system_clock() -> Option<Clock> {
    None
}

/// One request a cell made of its host.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// `call_tool(name, input)`: answer with [`Cell::resolve`].
    Tool {
        /// The cell's id for the call, unique within the cell.
        call: u64,
        /// The exposed tool name.
        tool: String,
        /// The tool input as JSON.
        input: Value,
    },
    /// `setTimeout(callback, delay)`: resolve it with any value once
    /// `delay_ms` passed. A cell does not wait for its timers to finish.
    Timer {
        /// The cell's id for the timer.
        call: u64,
        /// The requested delay.
        delay_ms: u64,
    },
}

impl Request {
    /// The request's id.
    #[must_use]
    pub const fn call(&self) -> u64 {
        match self {
            Self::Tool { call, .. } | Self::Timer { call, .. } => *call,
        }
    }
}

/// One unit of cell output, in production order.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputItem {
    /// Text: `print`, `text(...)`.
    Text {
        /// Exact text.
        text: String,
    },
    /// An image as a data URL.
    Image {
        /// The data URL.
        url: String,
        /// The detail hint.
        detail: Option<String>,
    },
    /// Audio as a data URL.
    Audio {
        /// The data URL.
        url: String,
    },
    /// `notify(...)`: text the host shows at once.
    Notify {
        /// Notification text.
        text: String,
    },
}

/// Why a cell stopped short of its own end.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum StopReason {
    /// Its fuel budget ran out.
    Fuel,
    /// Its heap reached the memory limit (JavaScript; Python raises
    /// `MemoryError` instead).
    Memory,
    /// The host cancelled it.
    Cancelled,
}

/// How a cell ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Completion {
    /// The displayed value of a final Python expression.
    pub value: Option<String>,
    /// Model-visible error text when the cell failed.
    pub error: Option<String>,
    /// Set when a resource bound or the host ended the cell.
    pub stop: Option<StopReason>,
    /// JavaScript `store(...)` writes made by the cell.
    pub stored: BTreeMap<String, Value>,
}

impl Completion {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }

    /// The cell's output passed [`Limits::output_bytes`].
    fn output_limit(limits: &Limits) -> Self {
        Self::failed(format!(
            "resource limit: cell output exceeds {}",
            byte_size(limits.output_bytes)
        ))
    }

    /// The cell's `image(...)` output passed its own bound.
    fn image_limit(images: u64) -> Self {
        Self::failed(if images > MAX_CELL_IMAGES {
            format!("resource limit: cell shows more than {MAX_CELL_IMAGES} images")
        } else {
            format!(
                "resource limit: cell images exceed the {} tool result",
                byte_size(plakous_tools::MAX_TOOL_OUTCOME_BYTES as u64)
            )
        })
    }

    fn stopped(reason: StopReason) -> Self {
        Self {
            error: Some(match reason {
                StopReason::Fuel => "cell stopped: fuel budget exhausted".into(),
                StopReason::Memory => "cell stopped: memory limit reached".into(),
                StopReason::Cancelled => "cell stopped: cancelled".into(),
            }),
            stop: Some(reason),
            ..Self::default()
        }
    }
}

/// What [`Cell::run`] ran to.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// The fuel slice ended; run again.
    Running,
    /// Every task waits on open requests: answer at least one, then run.
    Waiting,
    /// JavaScript `yield_control()`: the cell is parked until
    /// [`JavaScriptCell::resume_yield`].
    Yielded,
    /// The cell ended.
    Done(Completion),
}

/// A host's misuse of a cell, or an engine that cannot continue.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Error {
    /// The answer names no open request of the cell.
    #[error("no open request {0}")]
    UnknownRequest(u64),
    /// The cell cannot do that in its current state.
    #[error("{0}")]
    Busy(&'static str),
    /// A suspended cell's bytes are not a cell this build can restore.
    #[error("suspended cell refused: {0}")]
    Snapshot(String),
    /// The engine failed; the cell or session cannot be used further.
    #[error("{0}")]
    Engine(String),
}

/// A cell of either engine.
pub enum Cell {
    /// A djs cell.
    JavaScript(Box<JavaScriptCell>),
    /// A micro-monty session with a running or finished cell.
    Python(Box<PythonSession>),
}

impl Cell {
    /// The cell's engine.
    #[must_use]
    pub const fn language(&self) -> Language {
        match self {
            Self::JavaScript(_) => Language::JavaScript,
            Self::Python(_) => Language::Python,
        }
    }

    /// Runs one fuel slice.
    pub fn run(&mut self) -> Status {
        match self {
            Self::JavaScript(cell) => cell.run(),
            Self::Python(session) => session.run(),
        }
    }

    /// Requests made since the last call, oldest first.
    pub fn take_requests(&mut self) -> Vec<Request> {
        match self {
            Self::JavaScript(cell) => cell.take_requests(),
            Self::Python(session) => session.take_requests(),
        }
    }

    /// Output produced since the last call.
    pub fn take_output(&mut self) -> Vec<OutputItem> {
        match self {
            Self::JavaScript(cell) => cell.take_output(),
            Self::Python(session) => session.take_output(),
        }
    }

    /// Answers one open request.
    ///
    /// # Errors
    /// [`Error::UnknownRequest`] for an id that is not open; the cell is
    /// unchanged.
    pub fn resolve(&mut self, call: u64, outcome: Result<CellValue, String>) -> Result<(), Error> {
        match self {
            Self::JavaScript(javascript) => javascript.resolve(call, outcome),
            Self::Python(python) => python.resolve(call, outcome),
        }
    }

    /// The cell, waiting on its open requests, as bytes.
    ///
    /// # Errors
    /// [`Error::Busy`] unless the last [`Self::run`] returned
    /// [`Status::Waiting`] and no answer was given since.
    pub fn suspend(&mut self) -> Result<SuspendedCell, Error> {
        match self {
            Self::JavaScript(cell) => cell.suspend(),
            Self::Python(session) => session.suspend(),
        }
    }

    /// A cell from [`Self::suspend`]'s bytes, waiting on the same requests.
    ///
    /// # Errors
    /// [`Error::Snapshot`] for bytes of another engine build or corrupt bytes.
    pub fn restore(suspended: &SuspendedCell, settings: &Settings) -> Result<Self, Error> {
        match suspended.language() {
            Language::JavaScript => JavaScriptCell::restore(suspended, settings)
                .map(|cell| Self::JavaScript(Box::new(cell))),
            Language::Python => PythonSession::restore(suspended, settings)
                .map(|session| Self::Python(Box::new(session))),
        }
    }
}

/// Runs `cell` to its end, answering each tool call with `host` as it is
/// made and every timer at once. Output is appended to `output`.
pub fn run_to_completion(
    cell: &mut Cell,
    output: &mut Vec<OutputItem>,
    mut host: impl FnMut(&str, &Value) -> Result<CellValue, String>,
) -> Completion {
    loop {
        let status = cell.run();
        output.extend(cell.take_output());
        let mut answered = false;
        for request in cell.take_requests() {
            let outcome = match &request {
                Request::Tool { tool, input, .. } => host(tool, input),
                Request::Timer { .. } => Ok(CellValue::Null),
            };
            answered |= cell.resolve(request.call(), outcome).is_ok();
        }
        match status {
            Status::Done(completion) => return completion,
            Status::Yielded => {
                if let Cell::JavaScript(cell) = cell {
                    cell.resume_yield();
                }
            }
            Status::Waiting if !answered => {
                return Completion::failed("cell waits on requests nobody answers");
            }
            Status::Running | Status::Waiting => {}
        }
    }
}
