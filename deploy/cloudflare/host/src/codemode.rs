//! In-process Code Mode on a line: `code_js` runs a JavaScript or TypeScript
//! cell on djs and `code_py` a Python cell on micro-monty, inside the
//! object's Wasm. A cell calls the line's MCP and topology tools as nested
//! tools. Whenever it waits on them, its suspended bytes are written to the
//! object's SQLite and the cell is dropped; once the calls answer, the cell
//! is restored from those stored bytes and resumes. Between fuel slices the
//! cell yields to the object's event loop, so a stop reaches it.
//!
//! The runner's shell tool is not nested: each of its calls is a durably
//! claimed effect of the session, which a nested call has no claim for.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use js_sys::Function;
use plakd_core::hosted::cloud::line::topology::{self, TopologyPort};
use plakd_core::hosted::cloud::sql::{Bind, Database as _, Sql as _};
use plakous::codemode::{
    Cell, CellValue, Completion, JavaScriptCell, JavaScriptSetup, JavaScriptTool,
    JavaScriptToolKind, Language, Limits, OutputItem, PythonBinding, PythonBootstrap, PythonInput,
    PythonSession, Request, Settings, Status, SuspendedCell,
};
use plakous::mcp::{McpClient, McpToolRecord};
use plakous::model::{
    Clock, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract,
};
use plakous::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolOutcomeKind, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::{Map, Value, json};

use crate::database::DoDatabase;

/// The bounds of one cell in a 128 MiB isolate shared with the session:
/// a 16 MiB interpreter heap, a bounded fuel budget in short slices that
/// return control to the object, and output no larger than its result.
const LIMITS: Limits = Limits {
    memory_bytes: 16 * 1024 * 1024,
    fuel: Some(20_000_000),
    slice_fuel: 50_000,
    recursion_depth: 400,
    output_bytes: MAX_RESULT_BYTES as u64,
};
/// Most wall-clock time one cell spends running slices, waits excluded.
const MAX_RUNNING: Duration = Duration::from_secs(30);
/// Most nested tools one cell is offered (the Python binding bound).
const MAX_NESTED: usize = 64;
/// Most suspensions of one cell.
const MAX_SUSPENSIONS: u32 = 64;
/// Most result text one cell returns.
const MAX_RESULT_BYTES: usize = 256 * 1024;
/// Snapshot bytes per SQLite row, below the object's row bound.
const PART_BYTES: usize = 1024 * 1024;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS line_code_cells(call TEXT NOT NULL, \
    part INTEGER NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(call, part)) STRICT";

/// Suspended cells in the object's SQLite, by tool call.
#[derive(Clone)]
pub(crate) struct CellJournal(Arc<DoDatabase>);

impl CellJournal {
    pub(crate) fn new(sql: Function) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self(Arc::new(DoDatabase::new(sql)?)))
    }

    fn save(&self, call: &str, bytes: &[u8]) -> Result<(), String> {
        self.0
            .transaction(|tx| {
                tx.run(TABLE, &[])?;
                tx.run(
                    "DELETE FROM line_code_cells WHERE call=?1",
                    &[Bind::Text(call)],
                )?;
                for (part, chunk) in (0_i64..).zip(bytes.chunks(PART_BYTES)) {
                    tx.run(
                        "INSERT INTO line_code_cells VALUES(?1,?2,?3)",
                        &[Bind::Text(call), Bind::I64(part), Bind::Blob(chunk)],
                    )?;
                }
                Ok(())
            })
            .map_err(|error: plakd_core::hosted::cloud::sql::Error| {
                format!("the suspended cell could not be stored: {error}")
            })
    }

    fn load(&self, call: &str) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        self.0
            .transaction(|tx| {
                tx.visit(
                    "SELECT bytes FROM line_code_cells WHERE call=?1 ORDER BY part",
                    &[Bind::Text(call)],
                    |row| {
                        bytes.extend_from_slice(row.blob(0)?);
                        Ok(())
                    },
                )
            })
            .map_err(|error: plakd_core::hosted::cloud::sql::Error| {
                format!("the suspended cell could not be read: {error}")
            })?;
        if bytes.is_empty() {
            return Err("the suspended cell is missing from storage".to_owned());
        }
        Ok(bytes)
    }

    fn remove(&self, call: &str) {
        let _ = self.0.transaction(|tx| {
            tx.run(TABLE, &[])?;
            tx.run(
                "DELETE FROM line_code_cells WHERE call=?1",
                &[Bind::Text(call)],
            )
            .map(drop)
        });
    }
}

/// Removes every stored cell. A cell never outlives its activation, so at
/// admission any row left is an orphan of an eviction or a dropped call.
pub(crate) fn sweep(database: &DoDatabase) -> Result<(), plakd_core::hosted::cloud::sql::Error> {
    database.transaction(|tx| {
        let stored = tx.optional(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name='line_code_cells'",
            &[],
            |_| Ok(()),
        )?;
        if stored.is_some() {
            tx.run("DELETE FROM line_code_cells", &[])?;
        }
        Ok(())
    })
}

/// Removes a cell's stored rows however its call ends, a dropped one too.
struct StoredCell<'a> {
    journal: &'a CellJournal,
    key: &'a str,
}

impl Drop for StoredCell<'_> {
    fn drop(&mut self) {
        self.journal.remove(self.key);
    }
}

enum Target {
    Mcp {
        client: Arc<McpClient>,
        record: McpToolRecord,
    },
    Topology(TopologyPort),
}

/// One line tool a cell may call.
pub(crate) struct NestedTool {
    name: String,
    description: String,
    schema: Value,
    target: Target,
}

impl NestedTool {
    /// A frozen MCP tool, called on `client`.
    pub(crate) fn mcp(client: &Arc<McpClient>, record: &McpToolRecord) -> Self {
        Self {
            name: record.exposed_name().as_str().to_owned(),
            description: record.description().to_owned(),
            schema: record.input_schema().wire_document(),
            target: Target::Mcp {
                client: Arc::clone(client),
                record: record.clone(),
            },
        }
    }

    /// A topology tool the tree granted, called through `port`.
    pub(crate) fn topology(definition: &ToolDefinition, port: &TopologyPort) -> Self {
        let schema = match definition.input() {
            ToolInputContract::Structured(schema) => schema.wire_document(),
            _ => json!({ "type": "string" }),
        };
        Self {
            name: definition.name().as_str().to_owned(),
            description: definition.description().to_owned(),
            schema,
            target: Target::Topology(port.clone()),
        }
    }

    /// The member and function name a cell calls this tool by.
    fn member(&self) -> String {
        self.name.replace('-', "_")
    }

    /// Calls the tool for a cell. Its result is JSON when the tool returned
    /// JSON text, else that text; a failed call is the cell's error. An MCP
    /// call makes the checks of the line's own MCP tool: its definition is
    /// current, cancellation reaches it, and its result is bounded.
    async fn call(
        &self,
        input: Value,
        call: String,
        context: &ToolContext,
    ) -> Result<CellValue, String> {
        match &self.target {
            Target::Mcp { client, record } => {
                let Value::Object(arguments) = input else {
                    return Err(format!("{} takes an object", self.name));
                };
                let result = match client
                    .call_frozen(record, arguments, context.cancellation())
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
            }
            Target::Topology(port) => {
                let outcome = topology::call_nested(port, &self.name, &input, call, context)
                    .await
                    .map_err(|error| error.to_string())?;
                let text = outcome.joined_text();
                if outcome.kind() != ToolOutcomeKind::Success {
                    return Err(text);
                }
                Ok(serde_json::from_str::<Value>(&text)
                    .map_or(CellValue::Str(text), CellValue::from))
            }
        }
    }
}

struct Executor {
    language: Language,
    nested: Arc<[NestedTool]>,
    journal: CellJournal,
    clock: Arc<dyn Clock>,
}

/// The `code_js` and `code_py` registrations over `nested`.
pub(crate) fn registrations(
    journal: &CellJournal,
    clock: &Arc<dyn Clock>,
    mut nested: Vec<NestedTool>,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    nested.truncate(MAX_NESTED);
    let nested: Arc<[NestedTool]> = nested.into();
    [Language::JavaScript, Language::Python]
        .into_iter()
        .map(|language| {
            registration(Executor {
                language,
                nested: Arc::clone(&nested),
                journal: journal.clone(),
                clock: Arc::clone(clock),
            })
        })
        .collect()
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
    let definition = ToolDefinition::new(
        ToolName::new(name).map_err(invalid)?,
        "plak.hosted.code-mode.v1",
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
        b"plak.hosted.code-mode.v1",
        executor.language.engine().as_bytes(),
        executor.language.revision().as_bytes(),
    ];
    for tool in executor.nested.iter() {
        identity.push(tool.name.as_bytes());
    }
    Ok(ToolRegistration::new(
        RegisteredToolId::new(format!("plak.hosted.code-mode.{name}.v1"))?,
        ToolExecutorId::new(format!("plak.hosted.code-mode.{name}.executor.v1"))?,
        ToolExecutorBindingIdentity::new(1, &identity)?,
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
                journal: &self.journal,
                key: &key,
            };
            let outcome = self.run(&code, &key, &turn, &context, &mut output).await;
            drop(stored);
            match outcome {
                Ok(completion) => present(&output, &completion),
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
            limits: LIMITS,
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
        for suspension in 0..=MAX_SUSPENSIONS {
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
                        let identity = topology::call_identity(
                            turn,
                            &format!("{}/{nested_calls}", context.call_id()),
                        );
                        nested.call(input, identity, context).await
                    }
                    None => Err(format!("no tool {tool}")),
                };
                answers.push((call, answer));
            }
        }
        Err(format!("the cell waited more than {MAX_SUSPENSIONS} times"))
    }

    /// The stored cell, given its nested calls' answers.
    fn restore(
        &self,
        key: &str,
        settings: &Settings,
        answers: impl Iterator<Item = (u64, Result<CellValue, String>)>,
    ) -> Result<Cell, String> {
        let bytes = self.journal.load(key)?;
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
        let engine = |error: plakous::codemode::Error| error.to_string();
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
                    stored: std::collections::BTreeMap::new(),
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
    /// writes it to storage. Between slices it yields to the object's event
    /// loop and stops once cancelled or past [`MAX_RUNNING`], so neither a
    /// stop nor the object's other events wait on a busy cell.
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
                    self.journal.save(key, &suspended.to_bytes())?;
                    return Ok(Stop::Waiting(waiting));
                }
            }
            if *running > MAX_RUNNING {
                return Err(format!(
                    "cell stopped: it ran longer than {} s",
                    MAX_RUNNING.as_secs()
                ));
            }
            crate::runtime::yield_now().await;
            context
                .check_cancelled()
                .map_err(|error| error.to_string())?;
        }
    }

    /// The line's wall clock as time since the epoch.
    fn now(&self) -> Duration {
        let now = self.clock.now();
        Duration::new(now.seconds(), now.nanoseconds())
    }
}

/// A random seed from the platform's `WebCrypto` entropy.
fn seed() -> Result<u64, String> {
    use ring::rand::SecureRandom as _;
    let mut bytes = [0_u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "no entropy for the cell".to_owned())?;
    Ok(u64::from_le_bytes(bytes))
}

/// The cell's output and its end as the tool's result.
fn present(
    output: &[OutputItem],
    completion: &Completion,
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
    if text.len() > MAX_RESULT_BYTES {
        let mut cut = MAX_RESULT_BYTES;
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
