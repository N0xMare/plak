//! `code_js` and `code_py`: durable Code Mode tools over the in-process
//! engines.
//!
//! A cell calls the embedder's nested tools. Whenever it waits on them, its
//! suspended bytes go to a [`CellStore`] and the cell is dropped; once the
//! calls answer, the cell is restored from those bytes and resumes. Between
//! fuel slices the cell yields to the host's event loop, so a stop reaches
//! it. Any store works: a Durable Object's SQLite, a database row or
//! [`MemoryCellStore`].

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plakous_model::{
    Clock, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract,
};
use plakous_tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::{Map, Value, json};

use super::{
    Cell, CellValue, Completion, JavaScriptCell, JavaScriptSetup, JavaScriptTool,
    JavaScriptToolKind, Language, Limits, OutputItem, PythonBinding, PythonBootstrap, PythonInput,
    PythonSession, Request, Settings, Status, SuspendedCell,
};

/// Why a [`CellStore`] could not keep or return a suspended cell.
pub type CellStoreError = Box<dyn std::error::Error + Send + Sync>;

/// Where suspended cells wait for their nested calls, by tool call key.
///
/// A key is written when its cell suspends, read when it resumes, and removed
/// however the call ends, a dropped call too.
pub trait CellStore: Send + Sync {
    /// Replaces the bytes stored under `key`.
    ///
    /// # Errors
    ///
    /// Returns the store's failure; the call then fails.
    fn save(&self, key: &str, bytes: &[u8]) -> Result<(), CellStoreError>;

    /// The bytes stored under `key`, or `None` when nothing is.
    ///
    /// # Errors
    ///
    /// Returns the store's failure; the call then fails.
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, CellStoreError>;

    /// Forgets `key`. Best effort: a store that cannot should sweep it later.
    fn remove(&self, key: &str);
}

/// Suspended cells in process memory, for hosts without durable storage.
#[derive(Debug, Default)]
pub struct MemoryCellStore(Mutex<HashMap<String, Vec<u8>>>);

impl MemoryCellStore {
    fn cells(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<u8>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl CellStore for MemoryCellStore {
    fn save(&self, key: &str, bytes: &[u8]) -> Result<(), CellStoreError> {
        self.cells().insert(key.to_owned(), bytes.to_vec());
        Ok(())
    }

    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, CellStoreError> {
        Ok(self.cells().get(key).cloned())
    }

    fn remove(&self, key: &str) {
        self.cells().remove(key);
    }
}

/// Where in its call a cell made one nested call: the outer turn and a call
/// id unique within it (the outer call id, a slash and the nested ordinal).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NestedCallSite {
    /// The outer call's turn id.
    pub turn: String,
    /// `<outer call id>/<ordinal>`, from 1.
    pub call: String,
}

/// The future of one nested call: JSON or text for the cell, or the error
/// the cell sees.
pub type NestedCallFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CellValue, String>> + Send + 'a>>;

/// Runs one nested tool for a cell.
pub trait NestedCall: Send + Sync {
    /// Calls the tool with the cell's `input`, under the outer call's context.
    fn call<'a>(
        &'a self,
        input: Value,
        site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a>;
}

/// One tool a cell may call.
pub struct NestedTool {
    name: String,
    description: String,
    schema: Value,
    target: Arc<dyn NestedCall>,
}

impl NestedTool {
    /// A tool named `name`, described to the cell by `description` and its
    /// JSON input `schema`, run by `target`.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        schema: Value,
        target: Arc<dyn NestedCall>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            schema,
            target,
        }
    }

    /// A tool presented as `definition`; a free-text input is a string.
    #[must_use]
    pub fn from_definition(definition: &ToolDefinition, target: Arc<dyn NestedCall>) -> Self {
        let schema = match definition.input() {
            ToolInputContract::Structured(schema) => schema.wire_document(),
            _ => json!({ "type": "string" }),
        };
        Self::new(
            definition.name().as_str(),
            definition.description(),
            schema,
            target,
        )
    }

    /// A frozen MCP tool, called on `client` with the checks of the MCP pack's
    /// own tool: its definition is current, cancellation reaches it, and its
    /// result is bounded.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn mcp(client: &Arc<crate::mcp::McpClient>, record: &crate::mcp::McpToolRecord) -> Self {
        Self::new(
            record.exposed_name().as_str(),
            record.description(),
            record.input_schema().wire_document(),
            Arc::new(McpNested {
                client: Arc::clone(client),
                record: record.clone(),
            }),
        )
    }

    /// The member and function name a cell calls this tool by.
    fn member(&self) -> String {
        self.name.replace('-', "_")
    }
}

#[cfg(feature = "mcp")]
struct McpNested {
    client: Arc<crate::mcp::McpClient>,
    record: crate::mcp::McpToolRecord,
}

#[cfg(feature = "mcp")]
impl NestedCall for McpNested {
    fn call<'a>(
        &'a self,
        input: Value,
        _site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            let Value::Object(arguments) = input else {
                return Err(format!(
                    "{} takes an object",
                    self.record.exposed_name().as_str()
                ));
            };
            let result = match self
                .client
                .call_frozen(&self.record, arguments, context.cancellation())
                .await
                .map_err(|error| error.to_string())?
            {
                Ok(result) => result,
                Err(outcome) => return Err(outcome.joined_text()),
            };
            if result.is_error {
                return Err(result.text());
            }
            Ok(result
                .json()
                .map_or_else(|| CellValue::Str(result.text()), CellValue::from))
        })
    }
}

/// Bounds and identity of the `code_js` and `code_py` tools.
#[derive(Clone, Debug)]
pub struct CodeModeToolOptions {
    /// Engine bounds of one cell.
    pub limits: Limits,
    /// Most wall-clock time one cell spends running slices, waits excluded.
    pub max_running: Duration,
    /// Most nested tools one cell is offered.
    pub max_nested: usize,
    /// Most suspensions of one cell.
    pub max_suspensions: u32,
    /// Most result text one cell returns.
    pub max_result_bytes: usize,
    /// Dotted prefix of the tools' registered, executor and definition ids,
    /// such as `plakous.code-mode`: `<prefix>.code_js.v1` and so on. It is
    /// part of the registry identity a session records.
    pub id_prefix: String,
}

impl Default for CodeModeToolOptions {
    /// The bounds of one cell in a 128 MiB isolate shared with the session:
    /// a 16 MiB interpreter heap, a bounded fuel budget in short slices that
    /// return control to the host, and output no larger than its result.
    fn default() -> Self {
        const MAX_RESULT_BYTES: usize = 256 * 1024;
        Self {
            limits: Limits {
                memory_bytes: 16 * 1024 * 1024,
                fuel: Some(20_000_000),
                slice_fuel: 50_000,
                recursion_depth: 400,
                output_bytes: MAX_RESULT_BYTES as u64,
            },
            max_running: Duration::from_secs(30),
            max_nested: 64,
            max_suspensions: 64,
            max_result_bytes: MAX_RESULT_BYTES,
            id_prefix: "plakous.code-mode".to_owned(),
        }
    }
}

/// The `code_js` and `code_py` registrations over `nested`, keeping waiting
/// cells in `store` and reading wall time from `clock`. Only the first
/// [`CodeModeToolOptions::max_nested`] nested tools are offered.
///
/// # Errors
///
/// Returns an invalid-definition error for an id prefix or nested tool name
/// that does not form valid tool ids.
pub fn code_mode_registrations(
    store: &Arc<dyn CellStore>,
    clock: &Arc<dyn Clock>,
    mut nested: Vec<NestedTool>,
    options: &CodeModeToolOptions,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    nested.truncate(options.max_nested);
    let nested: Arc<[NestedTool]> = nested.into();
    [Language::JavaScript, Language::Python]
        .into_iter()
        .map(|language| {
            registration(Executor {
                language,
                nested: Arc::clone(&nested),
                store: Arc::clone(store),
                clock: Arc::clone(clock),
                options: options.clone(),
            })
        })
        .collect()
}

/// Removes a cell's stored bytes however its call ends, a dropped one too.
struct StoredCell<'a> {
    store: &'a dyn CellStore,
    key: &'a str,
}

impl Drop for StoredCell<'_> {
    fn drop(&mut self) {
        self.store.remove(self.key);
    }
}

struct Executor {
    language: Language,
    nested: Arc<[NestedTool]>,
    store: Arc<dyn CellStore>,
    clock: Arc<dyn Clock>,
    options: CodeModeToolOptions,
}

fn invalid(error: impl std::fmt::Display) -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::InvalidDefinition,
        format!("code mode tool definition is invalid: {error}"),
    )
}

fn registration(executor: Executor) -> Result<ToolRegistration, ToolRuntimeError> {
    let names = executor
        .nested
        .iter()
        .map(NestedTool::member)
        .collect::<Vec<_>>()
        .join(", ");
    let (name, description) = match executor.language {
        Language::JavaScript => (
            "code_js",
            format!(
                "Run a JavaScript or TypeScript async function body in an in-process sandbox. \
                 Call tools as `await tools.<name>(input)`, write output with `text(value)`. \
                 Tools: {names}."
            ),
        ),
        Language::Python => (
            "code_py",
            format!(
                "Run Python 3 in an in-process sandbox. Call tools as `await <name>(**input)` \
                 or `call_tool(name, input)`; `print` writes output and a final expression is \
                 returned. Tools: {names}."
            ),
        ),
    };
    let prefix = &executor.options.id_prefix;
    let namespace = format!("{prefix}.v1");
    let definition = ToolDefinition::new(
        ToolName::new(name).map_err(invalid)?,
        namespace.clone(),
        description,
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"code": {"type": "string", "minLength": 1}},
            "required": ["code"],
            "additionalProperties": false
        }))
        .map_err(invalid)?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        // A cell may call mutating tools.
        ToolEffect::Mutating,
    )
    .map_err(invalid)?;
    let mut identity: Vec<&[u8]> = vec![
        namespace.as_bytes(),
        executor.language.engine().as_bytes(),
        executor.language.revision().as_bytes(),
    ];
    for tool in executor.nested.iter() {
        identity.push(tool.name.as_bytes());
    }
    let binding = ToolExecutorBindingIdentity::new(1, &identity)?;
    Ok(ToolRegistration::new(
        RegisteredToolId::new(format!("{prefix}.{name}.v1"))?,
        ToolExecutorId::new(format!("{prefix}.{name}.executor.v1"))?,
        binding,
        definition,
        Arc::new(executor),
    )
    .nested_eligible())
}

/// Where a cell's drive stopped.
enum Stop {
    Done(Completion),
    /// Suspended to storage, waiting on these tool calls.
    Waiting(Vec<(u64, String, Value)>),
}

impl ToolExecutor for Executor {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let code = invocation
                .arguments()
                .value()
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let turn = invocation.turn_id().to_string();
            let key = format!("{turn}:{}", invocation.call_id());
            let mut output = Vec::new();
            let stored = StoredCell {
                store: self.store.as_ref(),
                key: &key,
            };
            let outcome = self.run(&code, &key, &turn, &context, &mut output).await;
            drop(stored);
            match outcome {
                Ok(completion) => present(&output, &completion, self.options.max_result_bytes),
                Err(error) => Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    error,
                )),
            }
        })
    }
}

impl Executor {
    fn settings(&self, seed: u64) -> Settings {
        let clock = Arc::clone(&self.clock);
        Settings {
            limits: self.options.limits,
            clock: Some(Arc::new(move || {
                let now = clock.now();
                Duration::new(now.seconds(), now.nanoseconds()).as_secs_f64() * 1000.0
            })),
            random_seed: seed,
        }
    }

    /// Runs the cell to its end, through storage at every wait.
    async fn run(
        &self,
        code: &str,
        key: &str,
        turn: &str,
        context: &ToolContext,
        output: &mut Vec<OutputItem>,
    ) -> Result<Completion, String> {
        let settings = self.settings(seed()?);
        let mut answers: Vec<(u64, Result<CellValue, String>)> = Vec::new();
        let mut nested_calls = 0_u64;
        let mut running = Duration::ZERO;
        for suspension in 0..=self.options.max_suspensions {
            context
                .check_cancelled()
                .map_err(|error| error.to_string())?;
            // The cell lives only inside this step; it never spans a nested
            // call, only the drive's own yields between slices.
            let cell = if suspension == 0 {
                self.start(code, &settings)?
            } else {
                self.restore(key, &settings, answers.drain(..))?
            };
            let requests = match self.drive(cell, key, context, output, &mut running).await? {
                Stop::Done(completion) => return Ok(completion),
                Stop::Waiting(requests) => requests,
            };
            for (call, tool, input) in requests {
                nested_calls += 1;
                let answer = match self.nested.iter().find(|nested| nested.name == tool) {
                    Some(nested) => {
                        let site = NestedCallSite {
                            turn: turn.to_owned(),
                            call: format!("{}/{nested_calls}", context.call_id()),
                        };
                        nested.target.call(input, site, context).await
                    }
                    None => Err(format!("no tool {tool}")),
                };
                answers.push((call, answer));
            }
        }
        Err(format!(
            "the cell waited more than {} times",
            self.options.max_suspensions
        ))
    }

    /// The stored cell, given its nested calls' answers.
    fn restore(
        &self,
        key: &str,
        settings: &Settings,
        answers: impl Iterator<Item = (u64, Result<CellValue, String>)>,
    ) -> Result<Cell, String> {
        let bytes = self
            .store
            .load(key)
            .map_err(|error| format!("the suspended cell could not be read: {error}"))?
            .filter(|bytes| !bytes.is_empty())
            .ok_or_else(|| "the suspended cell is missing from storage".to_owned())?;
        let mut cell = SuspendedCell::from_bytes(&bytes)
            .and_then(|suspended| Cell::restore(&suspended, settings))
            .map_err(|error| error.to_string())?;
        for (call, answer) in answers {
            cell.resolve(call, answer)
                .map_err(|error| error.to_string())?;
        }
        Ok(cell)
    }

    fn start(&self, code: &str, settings: &Settings) -> Result<Cell, String> {
        let engine = |error: super::Error| error.to_string();
        Ok(match self.language {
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
                    stored: BTreeMap::new(),
                    input: Value::Object(Map::new()),
                };
                Cell::JavaScript(Box::new(
                    JavaScriptCell::start(code, &setup, settings.clone()).map_err(engine)?,
                ))
            }
            Language::Python => {
                let mut source = String::new();
                let mut bindings = Vec::new();
                for (index, tool) in self.nested.iter().enumerate() {
                    let private = format!("_plakous_host_{index}");
                    let _ = writeln!(
                        source,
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
                    Some(PythonBootstrap { source, bindings }),
                    settings.clone(),
                )
                .map_err(engine)?;
                session.start(code).map_err(engine)?;
                Cell::Python(Box::new(session))
            }
        })
    }

    /// Runs `cell` until it ends, or until it waits only on tool calls; then
    /// writes it to storage. Between slices it yields to the host's event
    /// loop and stops once cancelled or past the running bound, so neither a
    /// stop nor the host's other events wait on a busy cell.
    async fn drive(
        &self,
        mut cell: Cell,
        key: &str,
        context: &ToolContext,
        output: &mut Vec<OutputItem>,
        running: &mut Duration,
    ) -> Result<Stop, String> {
        let mut waiting = Vec::new();
        loop {
            let started = self.now();
            let status = cell.run();
            *running += self.now().saturating_sub(started);
            output.extend(cell.take_output());
            let mut answered = false;
            for request in cell.take_requests() {
                match request {
                    Request::Timer { call, .. } => {
                        answered |= cell.resolve(call, Ok(CellValue::Null)).is_ok();
                    }
                    Request::Tool { call, tool, input } => waiting.push((call, tool, input)),
                }
            }
            match status {
                Status::Done(completion) => return Ok(Stop::Done(completion)),
                Status::Yielded => {
                    if let Cell::JavaScript(cell) = &mut cell {
                        cell.resume_yield();
                    }
                }
                Status::Running => {}
                Status::Waiting if answered => {}
                Status::Waiting if waiting.is_empty() => {
                    return Err("the cell waits on requests nobody answers".to_owned());
                }
                Status::Waiting => {
                    let suspended = cell.suspend().map_err(|error| error.to_string())?;
                    self.store
                        .save(key, &suspended.to_bytes())
                        .map_err(|error| {
                            format!("the suspended cell could not be stored: {error}")
                        })?;
                    return Ok(Stop::Waiting(waiting));
                }
            }
            if *running > self.options.max_running {
                return Err(format!(
                    "cell stopped: it ran longer than {} s",
                    self.options.max_running.as_secs()
                ));
            }
            yield_to_host().await;
            context
                .check_cancelled()
                .map_err(|error| error.to_string())?;
        }
    }

    /// The wall clock as time since the epoch.
    fn now(&self) -> Duration {
        let now = self.clock.now();
        Duration::new(now.seconds(), now.nanoseconds())
    }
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
fn seed() -> Result<u64, String> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| "no entropy for the cell".to_owned())?;
    Ok(u64::from_le_bytes(bytes))
}

/// The cell's output and its end as the tool's result.
fn present(
    output: &[OutputItem],
    completion: &Completion,
    max_bytes: usize,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let mut text = String::new();
    for item in output {
        match item {
            OutputItem::Text { text: part } | OutputItem::Notify { text: part } => {
                text.push_str(part);
                if !part.ends_with('\n') {
                    text.push('\n');
                }
            }
            OutputItem::Image { .. } => text.push_str("[image omitted]\n"),
            OutputItem::Audio { .. } => text.push_str("[audio omitted]\n"),
        }
    }
    if let Some(value) = &completion.value {
        let _ = writeln!(text, "{value}");
    }
    if let Some(error) = &completion.error {
        let _ = writeln!(text, "{error}");
    }
    if text.len() > max_bytes {
        let mut cut = max_bytes;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("\n[output truncated]");
    }
    if text.is_empty() {
        text.push_str("(no output)");
    }
    if completion.error.is_some() {
        ToolOutcome::failure_text(text)
    } else {
        ToolOutcome::success_text(text)
    }
}

#[cfg(all(test, unix))]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
