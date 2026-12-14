//! Python cells on micro-monty.
//!
//! A [`PythonSession`] is one interpreter whose globals persist across its
//! cells. Tools are reached two ways:
//!
//! - `call_tool(name, input)`, a synchronous builtin: the cell stops at the
//!   call until the host answers it;
//! - the bootstrap's `async def` wrappers (`await read_file(...)`,
//!   `asyncio.gather(...)`): each call is a host future, and the cell waits
//!   only once every task waits.
//!
//! The `image(...)` builtin adds an image to the cell's output by the
//! JavaScript helper's rules and bounds.
//!
//! Either stop can be suspended to bytes and restored elsewhere. The session
//! reads no clock, randomness or deadline of its own, so it runs the same on
//! `wasm32-unknown-unknown`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use micro_monty::{
    Code, Engine, EngineConfig, HostArgs, HostError, HostErrorKind, HostException, HostModule,
    HostSignature, HostValue, Limits as MontyLimits, ParkReason, Progress, Resume, Session,
    SessionSettings, StatePolicy, Stream, TextCut, Unconverted, head_tail,
};
use serde_json::Value;

use super::suspend::{Header, OpenRequest};
use super::{
    CellValue, Completion, Error, Language, Limits, MAX_CELL_VALUE_DEPTH, OutputItem, Request,
    Settings, Status, StopReason, SuspendedCell, byte_size, json_depth,
};

/// Room the host keeps for its status line and separators, within both the
/// output bound and the result bound.
const HEADER_BYTES: usize = 64;
/// Leave room for the host's status line and a truncation notice.
const MAX_RESULT_BYTES: usize = 1_048_576 - HEADER_BYTES;
const RESULT_NOTICE: &str = "\n[Python result truncated at 1 MiB]";
const EXCEPTION_REPORT_BYTES: usize = 32 * 1024;
const MAX_ARGUMENT_BYTES: usize = 1024 * 1024;
const ARGUMENT_TOO_LARGE: &str = "Python tool argument exceeds 1 MiB";
const MAX_OUTSTANDING_CALLS: usize = 16;
const MAX_BINDINGS: usize = 64;
const MAX_BOOTSTRAP_BYTES: usize = 65_536;
const CALL_TOOL: &str = "call_tool";
/// The builtin that shows the model an image, as JavaScript's `image(...)`.
const IMAGE: &str = "image";
const IMAGE_DOC: &str = "image(value, detail=None)\n\nAppends a data URL image to the cell's output: a data URL string, a dict with image_url and optional detail, or an MCP image block. detail is auto, low, high (the default) or original.";
const IMAGE_DETAILS: [&str; 4] = ["auto", "low", "high", "original"];
const IMAGE_HELPER_EXPECTS: &str = "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block";
const INVALID_IMAGE_OUTPUT: &str =
    "Tool call failed: invalid image output. Pass a base64 data URI instead";
const REMOTE_IMAGE_OUTPUT: &str = "Tool call failed: remote image URLs are not supported in tool outputs. Pass a base64 data URI instead";
const IMAGE_DETAIL_TYPE: &str = "image detail must be a string when provided";
const IMAGE_DETAIL_VALUE: &str = "image detail must be one of: auto, low, high, original";
const REFUSED_HOST_CALLS: &[(&str, &str)] = &[
    (
        "Path.scan",
        "filesystem access is not available in cells; use the nested tools",
    ),
    ("os.urandom", "os.urandom is not available in cells"),
    ("time.sleep", "time.sleep is not available in cells"),
    ("asyncio.sleep", "asyncio.sleep is not available in cells"),
];
const PRELUDE_FILE: &str = "plak-python-prelude.py";
const PRELUDE: &str = include_str!("prelude.py");

/// How a bound Python tool takes its one argument.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PythonInput {
    /// A structured tool receives a dictionary (or keywords).
    Dictionary,
    /// A freeform tool receives its exact UTF-8 input string.
    String,
}

/// One private host function the bootstrap's wrappers call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PythonBinding {
    /// The private Python function name.
    pub function: String,
    /// The exposed tool name the host dispatches.
    pub tool: String,
    /// The argument shape.
    pub input: PythonInput,
}

/// The Python a session runs before its first cell, and its host functions.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PythonBootstrap {
    /// Generated wrapper source.
    pub source: String,
    /// The private host functions the source calls.
    pub bindings: Vec<PythonBinding>,
}

/// A cell's printed output, bounded across every take and suspension by
/// [`Limits::output_bytes`]. A print past the bound keeps the prefix that
/// fits and a notice, and sets `truncated`, which parks the interpreter at
/// its next check so the host stops the cell: a printing loop never spins
/// on output it cannot keep.
struct OutputBuffer {
    items: Vec<OutputItem>,
    bytes: usize,
    /// Printed bytes a cell keeps, the notice included.
    cap: usize,
    notice: String,
    truncated: Arc<AtomicBool>,
    /// The images the cell showed, taken or not, and what they cost.
    images: u64,
    image_bytes: u64,
}

impl OutputBuffer {
    fn new(limits: &Limits) -> Self {
        Self {
            items: Vec::new(),
            bytes: 0,
            cap: usize::try_from(limits.output_bytes)
                .unwrap_or(usize::MAX)
                .saturating_sub(HEADER_BYTES),
            notice: format!(
                "\n[Python output truncated at {}]\n",
                byte_size(limits.output_bytes)
            ),
            truncated: Arc::new(AtomicBool::new(false)),
            images: 0,
            image_bytes: 0,
        }
    }

    /// Empties the buffer for a new cell.
    fn restart(&mut self) {
        self.items.clear();
        self.bytes = 0;
        self.images = 0;
        self.image_bytes = 0;
        self.truncated.store(false, Ordering::Release);
    }

    /// Buffers an `image(...)`, or refuses it once the cell's images pass
    /// their own bound, apart from the printed-output bound.
    fn image(&mut self, url: String, detail: String) -> Result<(), Completion> {
        self.images += 1;
        self.image_bytes = self
            .image_bytes
            .saturating_add(u64::try_from(url.len()).unwrap_or(u64::MAX))
            .saturating_add(super::IMAGE_PART_ENVELOPE);
        if self.images > super::MAX_CELL_IMAGES || self.image_bytes > super::MAX_CELL_IMAGE_BYTES {
            return Err(Completion::image_limit(self.images));
        }
        self.items.push(OutputItem::Image {
            url,
            detail: Some(detail),
        });
        Ok(())
    }

    fn truncated(&self) -> bool {
        self.truncated.load(Ordering::Acquire)
    }

    fn print(&mut self, text: &str) {
        if self.truncated() {
            return;
        }
        let room = self
            .cap
            .saturating_sub(self.notice.len())
            .saturating_sub(self.bytes);
        let end = text.floor_char_boundary(text.len().min(room));
        self.bytes += end;
        let mut out = text[..end].to_owned();
        if end < text.len() {
            out.push_str(&self.notice);
            self.truncated.store(true, Ordering::Release);
        }
        if out.is_empty() {
            return;
        }
        if let Some(OutputItem::Text { text: last }) = self.items.last_mut() {
            last.push_str(&out);
        } else {
            self.items.push(OutputItem::Text { text: out });
        }
    }
}

fn lock(output: &Mutex<OutputBuffer>) -> MutexGuard<'_, OutputBuffer> {
    output.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the session does on its next [`PythonSession::run`].
enum Next {
    /// No cell: the last one's end, if any.
    Idle(Option<Completion>),
    Start(Code),
    Resume(Resume),
    /// Stopped at a synchronous `call_tool`.
    Sync(u64),
    /// Every task waits on these futures.
    Waiting(Vec<u64>),
}

struct OpenCall {
    tool: String,
    input: Value,
    sync: bool,
}

/// A micro-monty interpreter and its running cell.
pub struct PythonSession {
    engine: Engine,
    session: Session,
    settings: Settings,
    output: Arc<Mutex<OutputBuffer>>,
    bootstrap: Option<PythonBootstrap>,
    /// Host function id to binding, once the bootstrap ran.
    bindings: Option<BTreeMap<u32, PythonBinding>>,
    call_tool: Option<u32>,
    image: Option<u32>,
    next: Next,
    open: BTreeMap<u64, OpenCall>,
    answers: BTreeMap<u64, Result<HostValue, HostError>>,
    requests: Vec<Request>,
    ordinal: u64,
    fuel_used: u64,
    idle: bool,
    poisoned: bool,
}

fn session_settings(settings: &Settings, output: &Arc<Mutex<OutputBuffer>>) -> SessionSettings {
    let mut session = SessionSettings::default();
    let sink = Arc::clone(output);
    session.output = Some(Box::new(move |_stream: Stream, text: &str| {
        lock(&sink).print(text);
    }));
    // Read at the interpreter's periodic checks, not per instruction.
    let truncated = Arc::clone(&lock(output).truncated);
    session.park_poll = Some(Box::new(move || truncated.load(Ordering::Acquire)));
    session.wall_clock = settings.clock.clone().map(|clock| {
        let clock: Box<dyn Fn() -> f64 + Send> = Box::new(move || clock() / 1000.0);
        clock
    });
    // Unseeded randomness is refused by the prelude; no OS entropy is read.
    session.entropy = None;
    session.text_cut = TextCut::HeadTail;
    session.int_bits_text = true;
    session
}

fn engine_of(settings: &Settings) -> Engine {
    Engine::new(
        EngineConfig::new().with_limits(
            MontyLimits::new()
                .with_memory(settings.limits.memory_bytes)
                .with_recursion_depth(settings.limits.recursion_depth)
                .with_fuel(None),
        ),
    )
}

fn configure(session: &mut Session) {
    session.set_host_args(HostArgs {
        max_bytes: MAX_ARGUMENT_BYTES as u64,
        max_depth: u32::try_from(MAX_CELL_VALUE_DEPTH).unwrap_or(u32::MAX),
        lenient: true,
    });
    session.set_text_limit((MAX_RESULT_BYTES - RESULT_NOTICE.len()) as u64);
}

impl PythonSession {
    /// A session whose first cell runs `bootstrap` first.
    ///
    /// # Errors
    /// [`Error::Engine`] when the interpreter cannot be made, or the
    /// bootstrap exceeds its bounds.
    pub fn new(bootstrap: Option<PythonBootstrap>, settings: Settings) -> Result<Self, Error> {
        if let Some(bootstrap) = &bootstrap
            && (bootstrap.bindings.len() > MAX_BINDINGS
                || bootstrap.source.len() > MAX_BOOTSTRAP_BYTES)
        {
            return Err(Error::Engine(
                "Python tool bootstrap exceeds its bound".into(),
            ));
        }
        let output = Arc::new(Mutex::new(OutputBuffer::new(&settings.limits)));
        let engine = engine_of(&settings);
        let mut session = Session::new_with(&engine, session_settings(&settings, &output))
            .map_err(|error| Error::Engine(error.to_string()))?;
        configure(&mut session);
        Ok(Self {
            engine,
            session,
            settings,
            output,
            bootstrap,
            bindings: None,
            call_tool: None,
            image: None,
            next: Next::Idle(None),
            open: BTreeMap::new(),
            answers: BTreeMap::new(),
            requests: Vec::new(),
            ordinal: 0,
            fuel_used: 0,
            idle: false,
            poisoned: false,
        })
    }

    /// Whether a cell is running or stopped.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        !matches!(self.next, Next::Idle(_))
    }

    /// Whether the interpreter can no longer run cells.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned || self.session.is_poisoned()
    }

    /// Makes the session new again, with `bootstrap` for its next cell.
    ///
    /// # Errors
    /// [`Error::Busy`] while a cell runs; [`Error::Engine`] if the reset fails.
    pub fn reset(&mut self, bootstrap: Option<PythonBootstrap>) -> Result<(), Error> {
        if self.is_running() {
            return Err(Error::Busy("reset while a cell runs"));
        }
        self.session
            .reset()
            .map_err(|error| Error::Engine(error.to_string()))?;
        self.bootstrap = bootstrap;
        self.bindings = None;
        self.call_tool = None;
        self.image = None;
        Ok(())
    }

    /// Starts a cell. A source that does not compile is a cell that fails
    /// on its first run.
    ///
    /// # Errors
    /// [`Error::Busy`] while another cell runs.
    pub fn start(&mut self, source: &str) -> Result<(), Error> {
        if self.is_running() {
            return Err(Error::Busy("a cell is already running"));
        }
        lock(&self.output).restart();
        self.open.clear();
        self.answers.clear();
        self.requests.clear();
        self.fuel_used = 0;
        if let Err(message) = self.prepare() {
            self.poisoned = true;
            self.next = Next::Idle(Some(Completion::failed(message)));
            return Ok(());
        }
        self.ordinal += 1;
        let filename = format!("<cell {}>", self.ordinal);
        self.next = match self.session.compile(source, &filename) {
            Ok(code) => Next::Start(code),
            Err(error) => Next::Idle(Some(Completion::failed(bounded_report(error.to_string())))),
        };
        Ok(())
    }

    fn prepare(&mut self) -> Result<(), String> {
        if self.bindings.is_some() {
            return Ok(());
        }
        let PythonBootstrap { source, bindings } = self.bootstrap.clone().unwrap_or_default();
        let mut functions: Vec<_> = bindings
            .iter()
            .map(|binding| HostSignature::any(&binding.function))
            .collect();
        functions.push(HostSignature::any(CALL_TOOL));
        functions.push(HostSignature {
            doc: IMAGE_DOC.into(),
            ..HostSignature::any(IMAGE)
        });
        functions.extend(
            REFUSED_HOST_CALLS
                .iter()
                .map(|&(name, _)| HostSignature::any(name)),
        );
        let module = HostModule {
            functions,
            exceptions: vec![HostException {
                name: "ToolError".into(),
                base: HostErrorKind::RuntimeError,
                doc: "A nested tool failed.".into(),
            }],
            ..HostModule::default()
        };
        let ids = self
            .session
            .define(&module)
            .map_err(|error| format!("Python tool bootstrap failed: {error}"))?;
        let code = self
            .session
            .compile(&format!("{PRELUDE}\n{source}"), PRELUDE_FILE)
            .map_err(|error| format!("Python tool bootstrap failed: {error}"))?;
        match self.session.start(&code) {
            Progress::Complete(_) => {}
            Progress::Error(error) => {
                return Err(format!(
                    "Python tool bootstrap failed: {}",
                    model_traceback(error.traceback)
                ));
            }
            _ => return Err("Python tool bootstrap unexpectedly suspended".into()),
        }
        self.session.setup_done();
        self.call_tool = self.session.host_function_id(CALL_TOOL);
        self.image = self.session.host_function_id(IMAGE);
        self.bindings = Some(
            ids.iter()
                .zip(bindings)
                .map(|(function, binding)| (function.id, binding))
                .collect(),
        );
        Ok(())
    }

    /// Runs one fuel slice of the cell.
    pub fn run(&mut self) -> Status {
        self.idle = false;
        let progress = match std::mem::replace(&mut self.next, Next::Idle(None)) {
            Next::Idle(done) => {
                let done = done.unwrap_or_default();
                self.next = Next::Idle(Some(done.clone()));
                return Status::Done(done);
            }
            Next::Start(code) => {
                let grant = self.grant();
                let Some(grant) = grant else {
                    return self.finish(Completion::stopped(StopReason::Fuel));
                };
                self.session.set_fuel(Some(grant));
                let progress = self.session.start(&code);
                self.charge(grant);
                progress
            }
            Next::Resume(resume) => match self.resume(resume) {
                Ok(progress) => progress,
                Err(status) => return status,
            },
            Next::Sync(call) => {
                let Some(answer) = self.answers.remove(&call) else {
                    self.next = Next::Sync(call);
                    self.idle = true;
                    return Status::Waiting;
                };
                let resume = match answer {
                    Ok(value) => Resume::Value(value),
                    Err(error) => Resume::Error(error),
                };
                match self.resume(resume) {
                    Ok(progress) => progress,
                    Err(status) => return status,
                }
            }
            Next::Waiting(calls) => {
                let Some(batch) = self.batch(&calls) else {
                    self.next = Next::Waiting(calls);
                    self.idle = true;
                    return Status::Waiting;
                };
                match self.resume(batch) {
                    Ok(progress) => progress,
                    Err(status) => return status,
                }
            }
        };
        self.step(progress)
    }

    /// The fuel the next slice may charge, or `None` when the cell's
    /// budget is spent.
    fn grant(&self) -> Option<u64> {
        let slice = self.settings.limits.slice_fuel.max(1);
        match self.settings.limits.fuel {
            None => Some(slice),
            Some(budget) => {
                let left = budget.saturating_sub(self.fuel_used);
                (left > 0).then(|| slice.min(left))
            }
        }
    }

    fn charge(&mut self, grant: u64) {
        let left = self.session.fuel().unwrap_or(0);
        self.fuel_used = self
            .fuel_used
            .saturating_add(grant.saturating_sub(left.min(grant)));
    }

    fn resume(&mut self, resume: Resume) -> Result<Progress, Status> {
        let Some(grant) = self.grant() else {
            return Err(self.finish(Completion::stopped(StopReason::Fuel)));
        };
        self.session.set_fuel(Some(grant));
        let progress = self.session.resume(resume);
        self.charge(grant);
        progress.map_err(|error| {
            self.poisoned = true;
            self.finish(Completion::failed(format!(
                "micro-monty resume refused: {error}"
            )))
        })
    }

    /// A batch of the answers to `calls` the host gave, if any.
    fn batch(&mut self, calls: &[u64]) -> Option<Resume> {
        let batch: Vec<_> = calls
            .iter()
            .filter_map(|call| self.answers.remove(call).map(|answer| (*call, answer)))
            .collect();
        (!batch.is_empty()).then_some(Resume::Batch(batch))
    }

    fn step(&mut self, mut progress: Progress) -> Status {
        loop {
            if self.session.is_poisoned() {
                self.poisoned = true;
                return self.finish(Completion::failed("micro-monty session is poisoned"));
            }
            // Output past its bound stops the cell at the park it caused; a
            // cell that ended first keeps its end and the truncated output.
            if lock(&self.output).truncated()
                && !matches!(progress, Progress::Complete(_) | Progress::Error(_))
            {
                return self.finish(Completion::output_limit(&self.settings.limits));
            }
            progress = match progress {
                Progress::HostCall {
                    call,
                    function,
                    name,
                    args,
                    kwargs,
                } => {
                    let resume = if Some(function) == self.image {
                        match self.show_image(args, kwargs) {
                            Ok(resume) => resume,
                            Err(completion) => return self.finish(completion),
                        }
                    } else if let Some(resume) = self.host_call(call, function, &name, args, kwargs)
                    {
                        resume
                    } else {
                        self.next = Next::Sync(call);
                        self.idle = true;
                        return Status::Waiting;
                    };
                    match self.resume(resume) {
                        Ok(progress) => progress,
                        Err(status) => return status,
                    }
                }
                Progress::Waiting { calls } => {
                    let Some(batch) = self.batch(&calls) else {
                        self.next = Next::Waiting(calls);
                        self.idle = true;
                        return Status::Waiting;
                    };
                    match self.resume(batch) {
                        Ok(progress) => progress,
                        Err(status) => return status,
                    }
                }
                Progress::Parked {
                    reason: ParkReason::Fuel,
                } if self.grant().is_none() => {
                    return self.finish(Completion::stopped(StopReason::Fuel));
                }
                Progress::Parked { .. } => {
                    self.next = Next::Resume(Resume::Continue);
                    return Status::Running;
                }
                Progress::Complete(value) => {
                    let value = value.map_or_else(
                        || "None".into(),
                        |mut completion| {
                            if completion.str_truncated {
                                completion.str.push_str(RESULT_NOTICE);
                            }
                            completion.str
                        },
                    );
                    return self.finish(Completion {
                        value: Some(value),
                        ..Completion::default()
                    });
                }
                Progress::Error(error) => {
                    return self.finish(Completion::failed(model_traceback(error.traceback)));
                }
                _ => {
                    self.poisoned = true;
                    return self.finish(Completion::failed("unexpected interpreter stop"));
                }
            };
        }
    }

    /// Adds an `image(...)` to the cell's output: `None` to the cell, an
    /// exception it can catch, or the end of a cell past its image bound.
    fn show_image(
        &self,
        args: Vec<HostValue>,
        kwargs: Vec<(String, HostValue)>,
    ) -> Result<Resume, Completion> {
        let mut output = lock(&self.output);
        match image(args, kwargs) {
            Ok((url, detail)) => output
                .image(url, detail)
                .map(|()| Resume::Value(HostValue::None)),
            Err(ImageRefusal::Error(error)) => Ok(Resume::Error(error)),
            Err(ImageRefusal::TooLarge) => {
                Err(Completion::image_limit(output.images.saturating_add(1)))
            }
        }
    }

    /// The answer to a host call, or `None` for a synchronous `call_tool`
    /// the cell stops at.
    fn host_call(
        &mut self,
        call: u64,
        function: u32,
        name: &str,
        args: Vec<HostValue>,
        kwargs: Vec<(String, HostValue)>,
    ) -> Option<Resume> {
        if let Some((_, message)) = REFUSED_HOST_CALLS.iter().find(|(op, _)| *op == name) {
            return Some(Resume::Error(HostError::new(
                HostErrorKind::RuntimeError,
                *message,
            )));
        }
        let (tool, input, sync) = if Some(function) == self.call_tool {
            let mut args = args.into_iter();
            let Some(HostValue::Str(tool)) = args.next() else {
                return Some(Resume::Error(HostError::new(
                    HostErrorKind::TypeError,
                    "call_tool expects a tool name string first",
                )));
            };
            let input = match arguments(PythonInput::Dictionary, args.collect(), kwargs) {
                Ok(input) => input,
                Err(error) => return Some(Resume::Error(error)),
            };
            (tool, input, true)
        } else {
            let Some(binding) = self
                .bindings
                .as_ref()
                .and_then(|bindings| bindings.get(&function))
            else {
                return Some(Resume::Error(HostError::new(
                    HostErrorKind::NameError,
                    "unknown Python host function",
                )));
            };
            let input = match arguments(binding.input, args, kwargs) {
                Ok(input) => input,
                Err(error) => return Some(Resume::Error(error)),
            };
            (binding.tool.clone(), input, false)
        };
        if self.open.len() >= MAX_OUTSTANDING_CALLS {
            return Some(Resume::Error(HostError::new(
                HostErrorKind::RuntimeError,
                format!(
                    "local composition exceeds its profile-bound limit of {MAX_OUTSTANDING_CALLS} outstanding nested calls"
                ),
            )));
        }
        self.requests.push(Request::Tool {
            call,
            tool: tool.clone(),
            input: input.clone(),
        });
        self.open.insert(call, OpenCall { tool, input, sync });
        (!sync).then_some(Resume::Future)
    }

    fn finish(&mut self, completion: Completion) -> Status {
        if self.session.phase() != micro_monty::Phase::Idle {
            self.session.cancel();
        }
        self.open.clear();
        self.answers.clear();
        self.next = Next::Idle(Some(completion.clone()));
        Status::Done(completion)
    }

    /// Requests made since the last call, oldest first.
    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// Output produced since the last call.
    pub fn take_output(&mut self) -> Vec<OutputItem> {
        std::mem::take(&mut lock(&self.output).items)
    }

    /// Whether `call` is an open request of the running cell.
    #[must_use]
    pub fn is_open(&self, call: u64) -> bool {
        self.open.contains_key(&call)
    }

    /// Answers one open request. A failure raises `ToolError` in the cell.
    ///
    /// # Errors
    /// [`Error::UnknownRequest`] for an id that is not open.
    pub fn resolve(&mut self, call: u64, outcome: Result<CellValue, String>) -> Result<(), Error> {
        if self.open.remove(&call).is_none() {
            return Err(Error::UnknownRequest(call));
        }
        self.requests.retain(|request| request.call() != call);
        self.idle = false;
        self.answers.insert(call, answer(outcome));
        Ok(())
    }

    /// Ends the running cell; nothing more of it runs. Globals keep what
    /// it assigned.
    pub fn cancel(&mut self) -> Completion {
        if let Next::Idle(done) = &self.next {
            return done.clone().unwrap_or_default();
        }
        let _ = self.finish(Completion::stopped(StopReason::Cancelled));
        Completion::stopped(StopReason::Cancelled)
    }

    /// The session's `__main__` globals that carry across engine builds
    /// (micro-monty's `MMSTATE`), between cells only.
    ///
    /// # Errors
    /// [`Error::Busy`] while a cell runs, or an engine refusal.
    pub fn export_globals(&mut self, max_bytes: u64) -> Result<Vec<u8>, Error> {
        if self.is_running() {
            return Err(Error::Busy("globals export while a cell runs"));
        }
        self.session
            .export_state(StatePolicy::Skip, max_bytes)
            .map(|export| export.bytes)
            .map_err(|error| Error::Snapshot(format!("{error:?}")))
    }

    /// Rebuilds [`Self::export_globals`]'s globals in this idle session.
    ///
    /// # Errors
    /// [`Error::Busy`] while a cell runs, or an engine refusal.
    pub fn import_globals(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if self.is_running() {
            return Err(Error::Busy("globals import while a cell runs"));
        }
        self.session
            .import_state(bytes)
            .map_err(|error| Error::Snapshot(format!("{error:?}")))
    }

    /// The session, stopped at its open requests, as bytes.
    ///
    /// # Errors
    /// [`Error::Busy`] unless the last [`Self::run`] returned
    /// [`Status::Waiting`] with no answer since.
    pub fn suspend(&mut self) -> Result<SuspendedCell, Error> {
        if !self.idle || !matches!(self.next, Next::Sync(_) | Next::Waiting(_)) {
            return Err(Error::Busy(
                "a cell suspends only while it waits on its requests",
            ));
        }
        let snapshot = self
            .session
            .snapshot()
            .map_err(|error| Error::Snapshot(error.to_string()))?;
        let bindings = self
            .bindings
            .iter()
            .flat_map(BTreeMap::values)
            .map(|binding| {
                (
                    binding.function.clone(),
                    binding.tool.clone(),
                    binding.input == PythonInput::String,
                )
            })
            .collect();
        let (output, output_bytes, images, image_bytes) = {
            let buffer = lock(&self.output);
            (
                buffer.items.clone(),
                u64::try_from(buffer.bytes).unwrap_or(u64::MAX),
                buffer.images,
                buffer.image_bytes,
            )
        };
        Ok(SuspendedCell {
            language: Language::Python,
            header: Header {
                requests: self
                    .open
                    .iter()
                    .map(|(call, open)| OpenRequest {
                        call: *call,
                        engine_id: u64::from(open.sync),
                        tool: Some(open.tool.clone()),
                        input: open.input.clone(),
                        delay_ms: 0,
                    })
                    .collect(),
                output,
                next_call: self.ordinal,
                fuel_used: self.fuel_used,
                output_bytes,
                images,
                image_bytes,
                bindings,
                prepared: self.bindings.is_some(),
            },
            snapshot,
        })
    }

    /// A session from [`Self::suspend`], stopped at the same requests.
    /// Requests already taken are not reported again.
    ///
    /// # Errors
    /// [`Error::Snapshot`] for another engine build or corrupt bytes.
    pub fn restore(suspended: &SuspendedCell, settings: &Settings) -> Result<Self, Error> {
        if suspended.language != Language::Python {
            return Err(Error::Snapshot("not a Python cell".into()));
        }
        let output = Arc::new(Mutex::new(OutputBuffer::new(&settings.limits)));
        {
            let mut buffer = lock(&output);
            buffer.items.clone_from(&suspended.header.output);
            buffer.bytes = usize::try_from(suspended.header.output_bytes).unwrap_or(usize::MAX);
            buffer.images = suspended.header.images;
            buffer.image_bytes = suspended.header.image_bytes;
        }
        let engine = engine_of(settings);
        let mut session = engine
            .restore_with(&suspended.snapshot, session_settings(settings, &output))
            .map_err(|error| Error::Snapshot(error.to_string()))?;
        configure(&mut session);
        let next = match session.pending() {
            Some(Progress::HostCall { call, .. }) => Next::Sync(call),
            Some(Progress::Waiting { calls }) => Next::Waiting(calls),
            _ => return Err(Error::Snapshot("the session is not waiting".into())),
        };
        let bindings = suspended
            .header
            .prepared
            .then(|| {
                suspended
                    .header
                    .bindings
                    .iter()
                    .map(|(function, tool, string)| {
                        let id = session.host_function_id(function).ok_or_else(|| {
                            Error::Snapshot(format!("host function {function} is missing"))
                        })?;
                        Ok((
                            id,
                            PythonBinding {
                                function: function.clone(),
                                tool: tool.clone(),
                                input: if *string {
                                    PythonInput::String
                                } else {
                                    PythonInput::Dictionary
                                },
                            },
                        ))
                    })
                    .collect::<Result<BTreeMap<_, _>, Error>>()
            })
            .transpose()?;
        let call_tool = session.host_function_id(CALL_TOOL);
        let image = session.host_function_id(IMAGE);
        let open = suspended
            .header
            .requests
            .iter()
            .map(|request| {
                (
                    request.call,
                    OpenCall {
                        tool: request.tool.clone().unwrap_or_default(),
                        input: request.input.clone(),
                        sync: request.engine_id == 1,
                    },
                )
            })
            .collect();
        Ok(Self {
            engine,
            session,
            settings: settings.clone(),
            output,
            bootstrap: None,
            bindings,
            call_tool,
            image,
            next,
            open,
            answers: BTreeMap::new(),
            requests: Vec::new(),
            ordinal: suspended.header.next_call,
            fuel_used: suspended.header.fuel_used,
            idle: true,
            poisoned: false,
        })
    }

    /// The engine the session's limits come from.
    #[must_use]
    pub const fn engine(&self) -> &Engine {
        &self.engine
    }
}

/// Why `image(...)` refused its arguments.
enum ImageRefusal {
    /// An exception the cell can catch.
    Error(HostError),
    /// The arguments passed the host-call byte bound, so no image they
    /// carry fits the cell's image bound either.
    TooLarge,
}

fn image_error(kind: HostErrorKind, message: impl Into<String>) -> ImageRefusal {
    ImageRefusal::Error(HostError::new(kind, message))
}

fn oversized(value: &HostValue) -> bool {
    match value {
        HostValue::Unconverted(Unconverted::TooLarge { .. }) => true,
        HostValue::List(items) | HostValue::Tuple(items) => items.iter().any(oversized),
        HostValue::Dict(fields) => fields.iter().any(|(_, item)| oversized(item)),
        _ => false,
    }
}

fn field(fields: &[(String, HostValue)], name: &str) -> Option<HostValue> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

/// The data URL and detail of one `image(value, detail=None)` call, by the
/// JavaScript helper's rules: a data URL string, a dict with `image_url`
/// and optional `detail`, or an MCP image block.
fn image(
    args: Vec<HostValue>,
    kwargs: Vec<(String, HostValue)>,
) -> Result<(String, String), ImageRefusal> {
    if args
        .iter()
        .chain(kwargs.iter().map(|(_, value)| value))
        .any(oversized)
    {
        return Err(ImageRefusal::TooLarge);
    }
    let mut args = args.into_iter();
    let mut value = args.next();
    let mut detail = args.next();
    if args.next().is_some() {
        return Err(image_error(
            HostErrorKind::TypeError,
            "image takes at most 2 arguments",
        ));
    }
    for (key, item) in kwargs {
        let slot = match key.as_str() {
            "value" => &mut value,
            "detail" => &mut detail,
            _ => {
                return Err(image_error(
                    HostErrorKind::TypeError,
                    format!("image got an unexpected keyword argument '{key}'"),
                ));
            }
        };
        if slot.is_some() {
            return Err(image_error(
                HostErrorKind::TypeError,
                format!("image got multiple values for argument '{key}'"),
            ));
        }
        *slot = Some(item);
    }
    let expects = || image_error(HostErrorKind::TypeError, IMAGE_HELPER_EXPECTS);
    let (url, embedded) = match value {
        Some(HostValue::Str(url)) => (url, None),
        Some(HostValue::Dict(fields)) if fields.iter().any(|(key, _)| key == "image_url") => {
            match field(&fields, "image_url") {
                Some(HostValue::Str(url)) => (url, field(&fields, "detail")),
                _ => return Err(expects()),
            }
        }
        Some(HostValue::Dict(fields)) => {
            let Some(HostValue::Str(kind)) = field(&fields, "type") else {
                return Err(expects());
            };
            if kind != "image" {
                return Err(image_error(
                    HostErrorKind::TypeError,
                    format!(
                        "image only accepts MCP image blocks, got {}",
                        Value::String(kind)
                    ),
                ));
            }
            let data = match field(&fields, "data") {
                Some(HostValue::Str(data)) if !data.is_empty() => data,
                _ => {
                    return Err(image_error(
                        HostErrorKind::TypeError,
                        "image expected MCP image data",
                    ));
                }
            };
            let mime = ["mimeType", "mime_type"]
                .into_iter()
                .find_map(|name| match field(&fields, name) {
                    Some(HostValue::Str(mime)) if !mime.is_empty() => Some(mime),
                    _ => None,
                })
                .unwrap_or_else(|| "application/octet-stream".to_owned());
            let url = if data
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
            {
                data
            } else {
                format!("data:{mime};base64,{data}")
            };
            let embedded = match field(&fields, "_meta") {
                Some(HostValue::Dict(meta)) => match field(&meta, "codex/imageDetail") {
                    Some(HostValue::Str(detail)) if IMAGE_DETAILS.contains(&detail.as_str()) => {
                        Some(HostValue::Str(detail))
                    }
                    _ => None,
                },
                _ => None,
            };
            (url, embedded)
        }
        _ => return Err(expects()),
    };
    if url.is_empty() {
        return Err(expects());
    }
    let Some((scheme, _)) = url.split_once(':') else {
        return Err(image_error(HostErrorKind::ValueError, INVALID_IMAGE_OUTPUT));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "http" || scheme == "https" {
        return Err(image_error(HostErrorKind::ValueError, REMOTE_IMAGE_OUTPUT));
    }
    if scheme != "data" {
        return Err(image_error(HostErrorKind::ValueError, INVALID_IMAGE_OUTPUT));
    }
    let text = |value: Option<HostValue>| match value {
        None | Some(HostValue::None) => Ok(None),
        Some(HostValue::Str(text)) => Ok(Some(text)),
        Some(_) => Err(image_error(HostErrorKind::TypeError, IMAGE_DETAIL_TYPE)),
    };
    let detail = text(detail)?;
    let embedded = text(embedded)?;
    let selected = detail
        .or(embedded)
        .unwrap_or_else(|| "high".to_owned())
        .to_lowercase();
    if !IMAGE_DETAILS.contains(&selected.as_str()) {
        return Err(image_error(HostErrorKind::ValueError, IMAGE_DETAIL_VALUE));
    }
    Ok((url, selected))
}

fn answer(outcome: Result<CellValue, String>) -> Result<HostValue, HostError> {
    match outcome {
        Ok(value) => result_value(value, 0),
        Err(message) => Err(tool_error(message)),
    }
}

/// A failure the cell observes as `ToolError`, its text bounded.
fn tool_error(message: String) -> HostError {
    const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
    let message = if message.len() > MAX_DIAGNOSTIC_BYTES {
        let end = message.floor_char_boundary(MAX_DIAGNOSTIC_BYTES);
        format!("{}\n[diagnostic truncated]", &message[..end])
    } else {
        message
    };
    HostError {
        class: Some("ToolError".into()),
        ..HostError::new(HostErrorKind::RuntimeError, message)
    }
}

fn result_value(value: CellValue, depth: usize) -> Result<HostValue, HostError> {
    if depth >= MAX_CELL_VALUE_DEPTH
        && matches!(
            value,
            CellValue::List(_) | CellValue::Dict(_) | CellValue::Record { .. }
        )
    {
        return Err(tool_error(format!(
            "nested result nests deeper than {MAX_CELL_VALUE_DEPTH} levels"
        )));
    }
    let fields = |entries: Vec<(String, CellValue)>| {
        entries
            .into_iter()
            .map(|(key, item)| Ok((key, result_value(item, depth + 1)?)))
            .collect::<Result<_, HostError>>()
    };
    Ok(match value {
        CellValue::Null => HostValue::None,
        CellValue::Bool(value) => HostValue::Bool(value),
        CellValue::Int(value) => HostValue::Int(value),
        CellValue::BigInt(value) => HostValue::BigInt(value),
        CellValue::Float(value) => HostValue::Float(value),
        CellValue::Str(value) => HostValue::Str(value),
        CellValue::Bytes(value) => HostValue::Bytes(value),
        CellValue::List(items) => HostValue::List(
            items
                .into_iter()
                .map(|item| result_value(item, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        CellValue::Dict(items) => HostValue::Dict(fields(items)?),
        CellValue::Record {
            name,
            fields: items,
        } => HostValue::Record {
            name,
            fields: fields(items)?,
        },
    })
}

/// The tool input of one call: one dictionary, keywords, or (for a freeform
/// tool) one string.
fn arguments(
    input: PythonInput,
    mut args: Vec<HostValue>,
    kwargs: Vec<(String, HostValue)>,
) -> Result<Value, HostError> {
    let argument = if args.is_empty() {
        HostValue::Dict(kwargs)
    } else if args.len() == 1 && kwargs.is_empty() {
        args.pop().unwrap_or(HostValue::None)
    } else {
        return Err(argument_shape());
    };
    let value = match argument {
        HostValue::Dict(items) if input == PythonInput::String => {
            let one: Option<[(String, HostValue); 1]> = items.try_into().ok();
            match one {
                Some([(key, HostValue::Str(value))]) if key == "arguments" => Value::String(value),
                _ => return Err(argument_shape()),
            }
        }
        HostValue::Dict(items) => argument_json(HostValue::Dict(items))?,
        HostValue::Str(value) if input == PythonInput::String => Value::String(value),
        HostValue::Unconverted(reason) => return Err(argument_error(&reason)),
        _ => return Err(argument_shape()),
    };
    if json_depth(&value) > MAX_CELL_VALUE_DEPTH {
        return Err(argument_error(&Unconverted::TooDeep));
    }
    if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > MAX_ARGUMENT_BYTES) {
        return Err(HostError::new(
            HostErrorKind::ValueError,
            ARGUMENT_TOO_LARGE,
        ));
    }
    Ok(value)
}

fn argument_shape() -> HostError {
    HostError::new(
        HostErrorKind::TypeError,
        "pass tool arguments as keywords or one dictionary",
    )
}

fn argument_error(reason: &Unconverted) -> HostError {
    let message = match reason {
        Unconverted::TooLarge { .. } => ARGUMENT_TOO_LARGE.to_owned(),
        Unconverted::TooDeep => {
            format!("Python tool argument nests deeper than {MAX_CELL_VALUE_DEPTH} levels")
        }
        Unconverted::KeyNotStr => "Python tool argument dict keys must be str".into(),
        _ => "Python tool argument has no JSON form".into(),
    };
    HostError::new(HostErrorKind::ValueError, message)
}

fn argument_json(value: HostValue) -> Result<Value, HostError> {
    Ok(match value {
        HostValue::None => Value::Null,
        HostValue::Bool(value) => Value::Bool(value),
        HostValue::Int(value) => Value::from(value),
        HostValue::BigInt(value) => Value::from(value.parse::<u64>().map_err(|_| {
            HostError::new(
                HostErrorKind::ValueError,
                "Python tool argument integer is outside the JSON integer range",
            )
        })?),
        HostValue::Float(value) if value.is_finite() => Value::from(value),
        HostValue::Str(value) => Value::String(value),
        HostValue::List(items) | HostValue::Tuple(items) => Value::Array(
            items
                .into_iter()
                .map(argument_json)
                .collect::<Result<_, _>>()?,
        ),
        HostValue::Dict(items) => Value::Object(
            items
                .into_iter()
                .map(|(key, item)| Ok((key, argument_json(item)?)))
                .collect::<Result<_, HostError>>()?,
        ),
        HostValue::Unconverted(reason) => return Err(argument_error(&reason)),
        _ => {
            return Err(HostError::new(
                HostErrorKind::ValueError,
                "Python tool argument has no JSON form",
            ));
        }
    })
}

fn bounded_report(report: String) -> String {
    if report.len() <= EXCEPTION_REPORT_BYTES {
        report
    } else {
        head_tail(&report, EXCEPTION_REPORT_BYTES as u64).0
    }
}

fn model_traceback(report: String) -> String {
    if report.contains(PRELUDE_FILE) {
        bounded_report(without_prelude_frames(&report))
    } else {
        bounded_report(report)
    }
}

/// The traceback without the frames of the generated wrappers.
fn without_prelude_frames(report: &str) -> String {
    let mut visible = String::with_capacity(report.len());
    let mut in_frames = false;
    let mut omit_details = false;
    for line in report.split_inclusive('\n') {
        // Exception-group reports wrap the same traceback in a margin.
        let indented = line.trim_start_matches(' ');
        let body = indented
            .strip_prefix("| ")
            .or_else(|| indented.strip_prefix("+ "))
            .unwrap_or(line);
        if matches!(
            body,
            "Traceback (most recent call last):\n"
                | "Exception Group Traceback (most recent call last):\n"
        ) {
            in_frames = true;
            omit_details = false;
        } else if in_frames {
            if let Some(file) = body.strip_prefix("  File \"") {
                omit_details = file
                    .strip_prefix(PRELUDE_FILE)
                    .is_some_and(|rest| rest.starts_with("\", line "));
                if omit_details {
                    continue;
                }
            } else if body.starts_with("    ") {
                if omit_details {
                    continue;
                }
            } else {
                in_frames = body.starts_with("  [Previous line repeated ");
                if in_frames && omit_details {
                    continue;
                }
                omit_details = false;
            }
        }
        visible.push_str(line);
    }
    visible
}
