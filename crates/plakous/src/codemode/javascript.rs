//! JavaScript and TypeScript cells on djs.
//!
//! A cell is a fresh VM copied from djs's base image, with frozen builtins.
//! The bootstrap script installs the Code Mode API as globals; the cell's
//! source is compiled as a TypeScript async function body with one
//! parameter, `input`. Tool calls and timers are async host functions, so a
//! cell waiting on them is idle and can be written as a logical snapshot.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use djs_core::compiler::CompileOptions;
use djs_core::heap::Handle;
use djs_core::interp::{Intrinsic, intrinsic};
use djs_core::value::Value as Raw;
use djs_core::vm::snapshot::{BaseInfo, HostNames, HostValues, SnapshotOptions};
use djs_core::vm::{Status as VmStatus, Vm, VmOptions};
use serde_json::Value;

use super::suspend::{Header, OpenRequest};
use super::{
    CellValue, Completion, Error, ImageBudget, Language, MAX_ARGUMENT_BYTES, MAX_OUTSTANDING_CALLS,
    OutputItem, Request, Settings, Status, StopReason, SuspendedCell,
};

const BOOTSTRAP: &str = include_str!("bootstrap.js");
const BOOTSTRAP_FILE: &str = "plakous-bootstrap.js";
const CELL_FILE: &str = "cell.ts";

const TOOL: u32 = 1;
const CONTENT: u32 = 2;
const NOTIFY: u32 = 3;
const YIELD: u32 = 4;
const TIMER: u32 = 5;
const STORED: u32 = 6;

/// The host functions, by id, as snapshots name them, and whether async.
const HOST_FUNCTIONS: [(u32, &str, bool); 6] = [
    (TOOL, "plakous.tool", true),
    (CONTENT, "plakous.content", false),
    (NOTIFY, "plakous.notify", false),
    (YIELD, "plakous.yield", false),
    (TIMER, "plakous.timer", true),
    (STORED, "plakous.stored", false),
];

/// How a tool takes its input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JavaScriptToolKind {
    /// A JSON object; a call without one passes `{}`.
    Function,
    /// One raw string.
    Freeform,
    /// `tools.search(query)`: a string becomes `{query}`.
    Search,
    /// `tools.call(name, args)`: becomes `{name, arguments}`, the object as
    /// JSON text.
    Call,
}

/// One tool a cell may call as `tools.<name>(input)`.
#[derive(Clone, Debug, PartialEq)]
pub struct JavaScriptTool {
    /// The member name on `tools`.
    pub name: String,
    /// The exposed tool name the host dispatches.
    pub tool: String,
    /// How the tool takes its input.
    pub kind: JavaScriptToolKind,
    /// Model-visible description (`ALL_TOOLS`).
    pub description: String,
    /// The input schema (`toolSchema`).
    pub input_schema: Value,
}

/// What a JavaScript cell starts with besides its source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JavaScriptSetup {
    /// The tools the cell may call.
    pub tools: Vec<JavaScriptTool>,
    /// Values earlier cells stored, which `load` reads.
    pub stored: BTreeMap<String, Value>,
    /// The cell body's `input` parameter.
    pub input: Value,
}

struct Open {
    engine: u32,
    tool: Option<String>,
    input: Value,
    delay_ms: u64,
}

/// One djs cell.
pub struct JavaScriptCell {
    vm: Vm,
    settings: Settings,
    entry: Option<Handle>,
    open: BTreeMap<u64, Open>,
    requests: Vec<Request>,
    output: Vec<OutputItem>,
    /// Every text output byte the cell produced, taken or not.
    output_bytes: u64,
    images: ImageBudget,
    next_call: u64,
    fuel_used: u64,
    yielded: Option<u32>,
    /// The `store` writes of a cell that failed.
    stored: BTreeMap<String, Value>,
    /// The cell's end, held while tool calls it made are still open.
    settling: Option<Completion>,
    done: Option<Completion>,
    /// The last run left the VM idle with nothing answered since.
    idle: bool,
}

fn vm_options(settings: &Settings) -> VmOptions {
    VmOptions {
        memory_limit: usize::try_from(settings.limits.memory_bytes).unwrap_or(usize::MAX),
        random_seed: settings.random_seed,
        frozen_builtins: true,
        ..VmOptions::default()
    }
}

/// What snapshots refer to builtins by: made once per process.
fn base_info() -> Result<&'static BaseInfo, Error> {
    static BASE: OnceLock<Result<BaseInfo, String>> = OnceLock::new();
    BASE.get_or_init(|| {
        let opts = VmOptions {
            frozen_builtins: true,
            ..VmOptions::default()
        };
        BaseInfo::new(djs_prelude::BASE, opts)
    })
    .as_ref()
    .map_err(|error| Error::Engine(format!("djs base image: {error}")))
}

fn heap_error(error: impl std::fmt::Debug) -> Error {
    Error::Engine(format!("djs heap: {error:?}"))
}

/// A VM with this host's functions; their handles by id.
fn host_vm(settings: &Settings) -> Result<(Vm, Vec<(u32, Handle)>), Error> {
    let mut vm = djs_prelude::new_vm(vm_options(settings)).map_err(heap_error)?;
    let mut functions = Vec::with_capacity(HOST_FUNCTIONS.len());
    for (id, name, is_async) in HOST_FUNCTIONS {
        let function = if is_async {
            vm.new_async_host_function(id, name)
        } else {
            vm.new_host_function(id, name)
        }
        .map_err(heap_error)?;
        functions.push((id, vm.heap_mut().new_handle(function).map_err(heap_error)?));
    }
    Ok((vm, functions))
}

fn string(vm: &mut Vm, text: &str) -> Result<Raw, Error> {
    vm.heap_mut()
        .alloc_str(text)
        .map(Raw::string)
        .map_err(heap_error)
}

fn read_string(vm: &Vm, value: Raw) -> Option<String> {
    value.as_string().map(|text| vm.heap().str_to_string(text))
}

/// Runs a setup call to its end and returns its value.
fn finish_setup(vm: &mut Vm) -> Result<Raw, Error> {
    match vm.run(u64::MAX) {
        VmStatus::Done(value) => Ok(value),
        VmStatus::Threw(error) => Err(Error::Engine(format!(
            "djs bootstrap failed: {}",
            vm.display(error)
        ))),
        status => Err(Error::Engine(format!("djs bootstrap stopped: {status:?}"))),
    }
}

impl JavaScriptCell {
    /// A cell that runs `source`, a TypeScript async function body.
    /// A source that does not compile is a cell that fails on its first run.
    ///
    /// # Errors
    /// [`Error::Engine`] when the VM cannot be made, as for a memory limit
    /// below the base image.
    pub fn start(source: &str, setup: &JavaScriptSetup, settings: Settings) -> Result<Self, Error> {
        let (mut vm, functions) = host_vm(&settings)?;
        vm.set_now(settings.now_ms());
        let bootstrap = vm
            .compile(
                BOOTSTRAP.as_bytes(),
                &CompileOptions::script(BOOTSTRAP_FILE),
            )
            .map_err(|error| Error::Engine(format!("djs bootstrap does not compile: {error}")))?;
        let global = Raw::object(vm.global());
        vm.call(bootstrap, global, &[]).map_err(heap_error)?;
        let install = finish_setup(&mut vm)?;
        let install = vm.heap_mut().new_handle(install).map_err(heap_error)?;
        let definitions = serde_json::to_string(
            &setup
                .tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.name,
                        "tool_name": tool.tool,
                        "kind": match tool.kind {
                            JavaScriptToolKind::Function => "function",
                            JavaScriptToolKind::Freeform => "freeform",
                            JavaScriptToolKind::Search => "search",
                            JavaScriptToolKind::Call => "call",
                        },
                        "description": tool.description,
                        "input_schema": tool.input_schema,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .map_err(|error| Error::Engine(error.to_string()))?;
        let stored = serde_json::to_string(&setup.stored)
            .map_err(|error| Error::Engine(error.to_string()))?;
        let mut args = functions
            .iter()
            .map(|(_, handle)| vm.heap().get_handle(*handle))
            .collect::<Vec<_>>();
        args.push(string(&mut vm, &definitions)?);
        args.push(string(&mut vm, &stored)?);
        let install_fn = vm.heap().get_handle(install);
        vm.call(install_fn, Raw::UNDEFINED, &args)
            .map_err(heap_error)?;
        let run_cell = finish_setup(&mut vm)?;
        let run_cell = vm.heap_mut().new_handle(run_cell).map_err(heap_error)?;
        vm.heap_mut().drop_handle(install);
        for (_, handle) in functions {
            vm.heap_mut().drop_handle(handle);
        }
        let mut cell = Self {
            vm,
            settings,
            entry: None,
            open: BTreeMap::new(),
            requests: Vec::new(),
            output: Vec::new(),
            output_bytes: 0,
            images: ImageBudget::default(),
            next_call: 1,
            fuel_used: 0,
            yielded: None,
            stored: BTreeMap::new(),
            settling: None,
            done: None,
            idle: false,
        };
        let options = CompileOptions {
            typescript: true,
            ..CompileOptions::async_body(CELL_FILE, &["input"])
        };
        let body = match cell.vm.compile(source.as_bytes(), &options) {
            Ok(body) => body,
            Err(error) => {
                cell.vm.heap_mut().drop_handle(run_cell);
                cell.done = Some(Completion::failed(format!("SyntaxError: {error}")));
                return Ok(cell);
            }
        };
        let body = cell.vm.heap_mut().new_handle(body).map_err(heap_error)?;
        let input = serde_json::to_string(&setup.input)
            .map_err(|error| Error::Engine(error.to_string()))?;
        let input = string(&mut cell.vm, &input)?;
        let body_fn = cell.vm.heap().get_handle(body);
        let run_cell_fn = cell.vm.heap().get_handle(run_cell);
        cell.vm
            .call(run_cell_fn, Raw::UNDEFINED, &[body_fn, input])
            .map_err(heap_error)?;
        cell.vm.heap_mut().drop_handle(body);
        cell.vm.heap_mut().drop_handle(run_cell);
        Ok(cell)
    }

    /// Runs one fuel slice.
    pub fn run(&mut self) -> Status {
        self.idle = false;
        if let Some(done) = &self.done {
            return Status::Done(done.clone());
        }
        if self.yielded.is_some() {
            return Status::Yielded;
        }
        if self.settling.is_some() {
            return self.settle_open_tools();
        }
        self.vm.set_now(self.settings.now_ms());
        let limits = self.settings.limits;
        loop {
            let left = limits
                .fuel
                .map_or(u64::MAX, |fuel| fuel.saturating_sub(self.fuel_used));
            if left == 0 {
                return self.finish(Completion::stopped(StopReason::Fuel));
            }
            let slice = limits.slice_fuel.clamp(1, left);
            let (status, used) = self.vm.run_metered(slice, left);
            self.fuel_used = self.fuel_used.saturating_add(used);
            if let Err(error) = self.take_new_calls() {
                return self.finish(Completion::failed(error.to_string()));
            }
            match status {
                VmStatus::OutOfFuel => {
                    let spent = limits.fuel.is_some_and(|fuel| self.fuel_used >= fuel);
                    if spent || self.vm.ended_at_budget() {
                        return self.finish(Completion::stopped(StopReason::Fuel));
                    }
                    return Status::Running;
                }
                VmStatus::HostCall { call_id, fn_id } => match self.sync_call(call_id, fn_id) {
                    Ok(true) => {}
                    Ok(false) => return Status::Yielded,
                    Err(completion) => return self.finish(completion),
                },
                VmStatus::HostOutOfMemory => {
                    return self.finish(Completion::stopped(StopReason::Memory));
                }
                VmStatus::Threw(error) => {
                    let completion = self.thrown(error);
                    return self.finish(completion);
                }
                VmStatus::Done(_) => return self.settle(false),
                VmStatus::Idle => return self.settle(true),
            }
        }
    }

    fn thrown(&mut self, error: Raw) -> Completion {
        if error == intrinsic(self.vm.heap(), Intrinsic::OutOfMemoryError) {
            return Completion::stopped(StopReason::Memory);
        }
        let message = self.vm.display(error);
        Completion {
            stored: std::mem::take(&mut self.stored),
            ..Completion::failed(match self.vm.error_stack(error) {
                Some(stack) if !stack.starts_with(&message) => format!("{message}\n{stack}"),
                Some(stack) => stack,
                None => message,
            })
        }
    }

    /// Answers a sync host call: `Ok(false)` for a yield the cell parks on,
    /// `Err` for the end of a cell that cannot go on.
    fn sync_call(&mut self, call_id: u32, fn_id: u32) -> Result<bool, Completion> {
        let failed = |error: Error| Completion::failed(error.to_string());
        let args = self
            .vm
            .host_call(call_id)
            .map_or_else(Vec::new, |info| info.args);
        let text = args
            .first()
            .and_then(|value| read_string(&self.vm, *value))
            .unwrap_or_default();
        match fn_id {
            CONTENT => {
                let item = serde_json::from_str(&text)
                    .map_err(|error| failed(Error::Engine(format!("djs content: {error}"))))?;
                self.push_output(item)?;
            }
            NOTIFY => self.push_output(OutputItem::Notify { text })?,
            STORED => {
                self.stored = serde_json::from_str(&text).map_err(|error| {
                    failed(Error::Engine(format!("djs stored values: {error}")))
                })?;
            }
            YIELD => {
                self.yielded = Some(call_id);
                return Ok(false);
            }
            _ => {
                return Err(failed(Error::Engine(format!(
                    "unknown djs host function {fn_id}"
                ))));
            }
        }
        self.vm
            .resolve_host_call(call_id, Ok(Raw::UNDEFINED))
            .map_err(|error| failed(heap_error(error)))?;
        Ok(true)
    }

    /// Buffers `item`, or refuses it once the cell's output, taken or not,
    /// would pass [`super::Limits::output_bytes`], or its images their own
    /// bound.
    fn push_output(&mut self, item: OutputItem) -> Result<(), Completion> {
        let bytes = match &item {
            OutputItem::Text { text } | OutputItem::Notify { text } => text.len(),
            OutputItem::Audio { url } => url.len(),
            OutputItem::Image { url, .. } => {
                self.images.admit(url)?;
                self.output.push(item);
                return Ok(());
            }
        };
        self.output_bytes = self
            .output_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
        if self.output_bytes > self.settings.limits.output_bytes {
            return Err(Completion::output_limit(&self.settings.limits));
        }
        self.output.push(item);
        Ok(())
    }

    /// Records the async host calls made since the last run.
    fn take_new_calls(&mut self) -> Result<(), Error> {
        for engine in self.vm.new_host_calls() {
            let Some(info) = self.vm.host_call(engine) else {
                continue;
            };
            let call = self.next_call;
            self.next_call += 1;
            let open = match info.fn_id {
                TOOL => {
                    if self
                        .open
                        .values()
                        .filter(|open| open.tool.is_some())
                        .count()
                        >= MAX_OUTSTANDING_CALLS
                    {
                        return Err(Error::Engine(format!(
                            "local composition exceeds its profile-bound limit of {MAX_OUTSTANDING_CALLS} outstanding nested calls"
                        )));
                    }
                    let tool = info
                        .args
                        .first()
                        .and_then(|value| read_string(&self.vm, *value))
                        .unwrap_or_default();
                    let encoded = info
                        .args
                        .get(1)
                        .and_then(|value| read_string(&self.vm, *value))
                        .unwrap_or_default();
                    if encoded.len() > MAX_ARGUMENT_BYTES {
                        return Err(Error::Engine(
                            "JavaScript tool argument exceeds 1 MiB".into(),
                        ));
                    }
                    let input = serde_json::from_str(&encoded).unwrap_or(Value::Null);
                    Open {
                        engine,
                        tool: Some(tool),
                        input,
                        delay_ms: 0,
                    }
                }
                TIMER => Open {
                    engine,
                    tool: None,
                    input: Value::Null,
                    delay_ms: info
                        .args
                        .first()
                        .and_then(|value| value.as_number())
                        .map_or(0, timer_delay_ms),
                },
                other => return Err(Error::Engine(format!("unknown djs host function {other}"))),
            };
            self.requests.push(request_of(call, &open));
            self.open.insert(call, open);
        }
        Ok(())
    }

    /// After the VM ran out of work: the cell's end once its promise settled.
    fn settle(&mut self, idle: bool) -> Status {
        if self.entry.is_none() {
            let entry = match self.vm.outcome() {
                Some(Ok(entry)) => entry,
                Some(Err(error)) => {
                    let completion = self.thrown(error);
                    return self.finish(completion);
                }
                None => return self.finish(Completion::failed("cell never settles")),
            };
            self.vm.mark_promise_handled(entry);
            match self.vm.heap_mut().new_handle(entry) {
                Ok(handle) => self.entry = Some(handle),
                Err(_) => return self.finish(Completion::stopped(StopReason::Memory)),
            }
        }
        let entry = self.entry.map(|entry| self.vm.heap().get_handle(entry));
        let state = entry.and_then(|entry| self.vm.promise_state(entry));
        let completion = match state {
            Some(Some(Ok(result))) => {
                let text = read_string(&self.vm, result).unwrap_or_default();
                match serde_json::from_str(&text) {
                    Ok(stored) => Completion {
                        stored,
                        ..Completion::default()
                    },
                    Err(error) => Completion::failed(format!("cell returned no terminal: {error}")),
                }
            }
            Some(Some(Err(error))) => self.thrown(error),
            Some(None) if idle => {
                self.idle = true;
                return Status::Waiting;
            }
            _ => Completion::failed("cell never settles"),
        };
        // Timers do not keep a cell alive; its tool calls are still answered.
        self.open.retain(|_, open| open.tool.is_some());
        self.requests
            .retain(|request| matches!(request, Request::Tool { .. }));
        self.settling = Some(completion);
        self.settle_open_tools()
    }

    fn settle_open_tools(&mut self) -> Status {
        if self.open.is_empty()
            && let Some(completion) = self.settling.take()
        {
            return self.finish(completion);
        }
        self.idle = true;
        Status::Waiting
    }

    fn finish(&mut self, completion: Completion) -> Status {
        self.vm.abort();
        self.open.clear();
        self.yielded = None;
        self.done = Some(completion.clone());
        Status::Done(completion)
    }

    /// Requests made since the last call, oldest first.
    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// Output produced since the last call.
    pub fn take_output(&mut self) -> Vec<OutputItem> {
        std::mem::take(&mut self.output)
    }

    /// Whether `call` is an open request of the cell.
    #[must_use]
    pub fn is_open(&self, call: u64) -> bool {
        self.open.contains_key(&call)
    }

    /// Whether the cell ended.
    #[must_use]
    pub const fn is_done(&self) -> bool {
        self.done.is_some()
    }

    /// Answers one open request. A tool's failure rejects its promise with
    /// the message; a timer's answer runs its callback.
    ///
    /// # Errors
    /// [`Error::UnknownRequest`] for an id that is not open.
    pub fn resolve(&mut self, call: u64, outcome: Result<CellValue, String>) -> Result<(), Error> {
        let Some(open) = self.open.remove(&call) else {
            return Err(Error::UnknownRequest(call));
        };
        self.requests.retain(|request| request.call() != call);
        self.idle = false;
        if self.settling.is_some() {
            return Ok(());
        }
        let result = match (&open.tool, outcome) {
            (None, _) => Ok(Raw::UNDEFINED),
            (Some(_), Ok(value)) => match Value::try_from(value) {
                Ok(value) => Ok(string(&mut self.vm, &value.to_string())?),
                Err(error) => Err(string(&mut self.vm, &Value::String(error).to_string())?),
            },
            (Some(_), Err(message)) => {
                Err(string(&mut self.vm, &Value::String(message).to_string())?)
            }
        };
        self.vm
            .resolve_host_call(open.engine, result)
            .map_err(heap_error)
    }

    /// Continues a cell parked in `yield_control()`.
    pub fn resume_yield(&mut self) {
        if let Some(call) = self.yielded.take() {
            let _ = self.vm.resolve_host_call(call, Ok(Raw::UNDEFINED));
        }
    }

    /// Rejects a parked `yield_control()` with "yield interrupted".
    pub fn interrupt_yield(&mut self) {
        if let Some(call) = self.yielded.take()
            && let Ok(reason) = string(&mut self.vm, "yield interrupted")
        {
            let _ = self.vm.resolve_host_call(call, Err(reason));
        }
    }

    /// Ends the cell where it is; nothing more of it runs.
    pub fn cancel(&mut self) -> Completion {
        if let Some(done) = &self.done {
            return done.clone();
        }
        self.finish(Completion::stopped(StopReason::Cancelled));
        self.done.clone().unwrap_or_default()
    }

    /// The cell, waiting on its open requests, as bytes.
    ///
    /// # Errors
    /// [`Error::Busy`] unless the last [`Self::run`] returned
    /// [`Status::Waiting`] with no answer since; [`Error::Snapshot`] when djs
    /// refuses the heap.
    pub fn suspend(&mut self) -> Result<SuspendedCell, Error> {
        if !self.idle || self.done.is_some() {
            return Err(Error::Busy(
                "a cell suspends only while it waits on its requests",
            ));
        }
        let entry = self
            .entry
            .map(|entry| self.vm.heap().get_handle(entry))
            .ok_or(Error::Busy("the cell has not started"))?;
        let names = HostNames {
            functions: HOST_FUNCTIONS
                .iter()
                .map(|(id, name, _)| (*id, (*name).to_owned()))
                .collect(),
            values: Vec::new(),
            handles: vec![("entry".to_owned(), entry)],
            data: String::new(),
        };
        let snapshot = self
            .vm
            .snapshot_with(
                base_info()?,
                &SnapshotOptions {
                    sources: true,
                    host: Some(names),
                },
            )
            .map_err(|refusal| Error::Snapshot(refusal.0.join("; ")))?;
        Ok(SuspendedCell {
            language: Language::JavaScript,
            header: Header {
                requests: self
                    .open
                    .iter()
                    .map(|(call, open)| OpenRequest {
                        call: *call,
                        engine_id: u64::from(open.engine),
                        tool: open.tool.clone(),
                        input: open.input.clone(),
                        delay_ms: open.delay_ms,
                    })
                    .collect(),
                output: self.output.clone(),
                next_call: self.next_call,
                fuel_used: self.fuel_used,
                output_bytes: self.output_bytes,
                images: self.images.images,
                image_bytes: self.images.bytes,
                bindings: Vec::new(),
                prepared: true,
            },
            snapshot,
        })
    }

    /// A cell from [`Self::suspend`], waiting on the same requests under the
    /// same ids. Requests already taken are not reported again.
    ///
    /// # Errors
    /// [`Error::Snapshot`] for another engine or build, or corrupt bytes.
    pub fn restore(suspended: &SuspendedCell, settings: &Settings) -> Result<Self, Error> {
        if suspended.language != Language::JavaScript {
            return Err(Error::Snapshot("not a JavaScript cell".into()));
        }
        let (mut vm, functions) = host_vm(settings)?;
        let values = functions
            .iter()
            .zip(HOST_FUNCTIONS)
            .map(|((id, handle), (_, name, _))| (name, *id, vm.heap().get_handle(*handle)))
            .collect::<Vec<_>>();
        let loaded = vm
            .load_snapshot(
                base_info()?,
                &suspended.snapshot,
                &[],
                &HostValues {
                    functions: &values,
                    values: &[],
                },
            )
            .map_err(|refusal| Error::Snapshot(refusal.0.join("; ")))?;
        let entry = loaded
            .handles
            .iter()
            .find(|(name, _)| name == "entry")
            .map(|(_, handle)| *handle)
            .ok_or_else(|| Error::Snapshot("the cell's promise is missing".into()))?;
        let mut requests = suspended.header.requests.clone();
        requests.sort_by_key(|request| request.engine_id);
        if requests.len() != loaded.calls.len() {
            return Err(Error::Snapshot(
                "the snapshot's open calls disagree with its requests".into(),
            ));
        }
        let open = requests
            .into_iter()
            .zip(loaded.calls)
            .map(|(request, engine)| {
                (
                    request.call,
                    Open {
                        engine,
                        tool: request.tool,
                        input: request.input,
                        delay_ms: request.delay_ms,
                    },
                )
            })
            .collect();
        for (_, handle) in functions {
            vm.heap_mut().drop_handle(handle);
        }
        Ok(Self {
            vm,
            settings: settings.clone(),
            entry: Some(entry),
            open,
            requests: Vec::new(),
            output: suspended.header.output.clone(),
            output_bytes: suspended.header.output_bytes,
            images: ImageBudget {
                images: suspended.header.images,
                bytes: suspended.header.image_bytes,
            },
            next_call: suspended.header.next_call,
            fuel_used: suspended.header.fuel_used,
            yielded: None,
            stored: BTreeMap::new(),
            settling: None,
            done: None,
            idle: true,
        })
    }
}

fn request_of(call: u64, open: &Open) -> Request {
    match &open.tool {
        Some(tool) => Request::Tool {
            call,
            tool: tool.clone(),
            input: open.input.clone(),
        },
        None => Request::Timer {
            call,
            delay_ms: open.delay_ms,
        },
    }
}

/// A timer's delay in whole milliseconds: zero for a negative, zero or
/// non-finite delay, and at most 10^15.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the delay is finite and within 0..=1e15, which u64 holds exactly"
)]
fn timer_delay_ms(delay: f64) -> u64 {
    if delay.is_finite() && delay > 0.0 {
        delay.min(1e15) as u64
    } else {
        0
    }
}
