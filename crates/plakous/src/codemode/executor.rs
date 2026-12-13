//! `code_js` and `code_py`: durable Code Mode tools over a [`CellSession`].
//!
//! Each call runs one cell to its end. Whenever the cell waits on nested
//! calls, its suspended bytes go to a [`CellStore`] and the cell is dropped;
//! once the calls answer, the cell is restored from those bytes and resumes.
//! Between fuel slices the cell yields to the host's event loop, so a stop
//! reaches it. Any store works: a Durable Object's SQLite, a database row or
//! [`MemoryCellStore`].

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plakous_model::{
    Clock, ImageDetailHint, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract,
    ToolName, ToolOutputContract, ToolResultPart,
};
use plakous_tools::{
    AlwaysAllowPolicy, FrozenToolRegistry, RegisteredToolId, ToolContext, ToolExecutor,
    ToolExecutorBindingIdentity, ToolExecutorId, ToolFuture, ToolInvocation, ToolOutcome,
    ToolPolicy, ToolProjectionMap, ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
};
use serde_json::{Value, json};

use super::presentation::{CatalogInput, CatalogReturns, CatalogTool};
use super::{
    CellSession, CellSessionOptions, CellState, CellValue, Completion, Language, Limits, OutputItem,
};

/// Why a [`CellStore`] could not keep or return a suspended cell.
pub type CellStoreError = Box<dyn std::error::Error + Send + Sync>;

/// Where a [`CellSession`] keeps its cells, their nested answers and its
/// retained state, by key.
///
/// A cell's key is written before it first runs and whenever it suspends,
/// read when it resumes, and removed once it ends, is terminated or is
/// forgotten.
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

/// Where a cell made one nested call: the turn of the call that started the
/// cell and the nested call's own id ([`super::nested_call_id`]), which is
/// the same however often the call is sent again after a restore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NestedCallSite {
    /// The turn of the call that started the cell.
    pub turn: String,
    /// The nested call's derived call id, as its context's call id.
    pub call: String,
}

/// One nested call of a cell, as a [`NestedCallObserver`] is told of it.
#[derive(Clone, Debug, PartialEq)]
pub struct NestedCallEvent {
    /// The call that started the cell, which its nested calls belong to
    /// however many later calls observe it.
    pub origin: String,
    /// The cell's id.
    pub cell: String,
    /// The nested call's derived id ([`super::nested_call_id`]).
    pub call: String,
    /// The tool, by the name the cell called it.
    pub tool: String,
    /// The registered tool it runs as: for a projected tool the one
    /// canonical tool it lowers to, else `tool`.
    pub canonical: String,
    /// What happened to the call.
    pub phase: NestedCallPhase,
}

/// What happened to a nested call.
#[derive(Clone, Debug, PartialEq)]
pub enum NestedCallPhase {
    /// The session took the request with this input. A call sent again
    /// after a restore, or refused without running, is reported again.
    Sent(Value),
    /// The cell got this answer: the call's, or one the session gave
    /// without running it. Reported again when a restored cell reads a
    /// stored answer.
    Answered(Result<CellValue, String>),
    /// The call was dropped unanswered: the call driving the cell was
    /// cancelled, or the cell ended or was terminated first.
    Dropped,
}

/// Told of each nested call a [`super::CellSession`]'s cells make, as it
/// happens, for a host that shows them. It is told synchronously and must
/// not block; a report may repeat, and one made just before the process
/// stops may be lost.
pub trait NestedCallObserver: Send + Sync {
    /// Takes one report.
    fn observe(&self, event: NestedCallEvent);
}

/// The future of one nested call: JSON or text for the cell, or the error
/// the cell sees.
pub type NestedCallFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CellValue, String>> + Send + 'a>>;

/// Runs one nested tool for a cell.
pub trait NestedCall: Send + Sync {
    /// Calls the tool with the cell's `input` under `context`: the run, turn
    /// and attempt of the call that started the cell and the nested call's
    /// own id, which together stay the same however often the call is sent,
    /// with the deadline, preemption and claim evidence of the call driving
    /// the cell and a cancellation that call's cancellation reaches.
    fn call<'a>(
        &'a self,
        input: Value,
        site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a>;

    /// Told once the session stored the answer of the call made at `site`:
    /// the cell took that reply, and a restored cell reads it from the
    /// store instead of sending the call again. Not told for a call whose
    /// answer was dropped, and lost if the process stops right after the
    /// answer was stored.
    fn stored(&self, _site: &NestedCallSite) {}
}

/// One tool a cell may call.
pub struct NestedTool {
    /// The definition a cell calls it by, which its input is prepared under.
    pub(super) definition: ToolDefinition,
    /// The definitions the session's policy admits its calls under: its own,
    /// or for a projected tool those of the canonical tools it lowers to.
    pub(super) admitted: Vec<ToolDefinition>,
    /// The JSON input schema the cell is shown.
    pub(super) schema: Value,
    pub(super) target: Arc<dyn NestedCall>,
    pub(super) replay_safe: bool,
    pub(super) returns: CatalogReturns,
}

impl NestedTool {
    /// A tool presented as `definition` and run by `target`; a free-text
    /// input is a string. It is not replay-safe, and its result is
    /// undeclared: JSON text reaches the cell as a value, other text as a
    /// string.
    #[must_use]
    pub fn from_definition(definition: &ToolDefinition, target: Arc<dyn NestedCall>) -> Self {
        let schema = match definition.input() {
            ToolInputContract::Structured(schema) => schema.wire_document(),
            _ => json!({ "type": "string" }),
        };
        Self {
            definition: definition.clone(),
            admitted: vec![definition.clone()],
            schema,
            target,
            replay_safe: false,
            returns: CatalogReturns::Unknown,
        }
    }

    /// The tool a presentation exposes as `exposed` in `projection`, run by
    /// the canonical tool of `registry` it lowers to, with its result raised
    /// as a direct call's is. The cell sees the exposed name, description
    /// and input; the session's policy admits the call under the canonical
    /// definitions, as it admits a direct call of the exposed name, and
    /// only when it allows every canonical operation the name lowers to.
    /// Its result is the raised text, or an object where the projection
    /// returns one to programmatic callers.
    ///
    /// # Errors
    ///
    /// Returns a registration error when `exposed` is not in `projection`
    /// or forms no valid definition.
    pub fn projected(
        projection: &ToolProjectionMap,
        exposed: &ToolName,
        registry: &FrozenToolRegistry,
    ) -> Result<Self, ToolRuntimeError> {
        let entry = projection.by_exposed(exposed).ok_or_else(|| {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Registration,
                format!("{exposed} is not presented"),
            )
        })?;
        let mut admitted: Vec<ToolDefinition> = Vec::new();
        for identity in entry.canonical_operations().values() {
            let definition = registry.definition(identity.name()).ok_or_else(|| {
                ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Registration,
                    format!(
                        "{exposed} lowers to {}, which is not registered",
                        identity.name()
                    ),
                )
            })?;
            if !admitted
                .iter()
                .any(|known| known.name() == definition.name())
            {
                admitted.push(definition.clone());
            }
        }
        let mutating = admitted
            .iter()
            .any(|definition| definition.effect() != ToolEffect::ReadOnly);
        let input = match (entry.input_schema(), entry.presentation().custom_input()) {
            (Some(schema), _) => ToolInputContract::Structured(schema.clone()),
            (None, Some(text)) => ToolInputContract::Utf8(text),
            (None, None) => return Err(invalid("a projection presents no input")),
        };
        let definition = ToolDefinition::new(
            exposed.clone(),
            "plakous.code-mode.projected.v1",
            entry.description(),
            input,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            if mutating {
                ToolEffect::Mutating
            } else {
                ToolEffect::ReadOnly
            },
        )
        .map_err(invalid)?;
        let mut tool = Self::from_definition(
            &definition,
            Arc::new(ProjectedNested {
                projection: projection.clone(),
                registry: registry.clone(),
                exposed: exposed.clone(),
                object: entry.local_programmatic_returns_object(),
                content: entry.raising()
                    == plakous_tools::ToolProjectionRaisingV2::ModelContentIdentityV1,
            }),
        );
        tool.admitted = admitted;
        tool.returns = if entry.local_programmatic_returns_object() {
            CatalogReturns::Object
        } else {
            CatalogReturns::Text
        };
        Ok(tool)
    }

    /// Marks the tool replay-safe: its target answers a call id it already
    /// ran with that run's outcome instead of running it again, and in a
    /// [lookup-only](ToolContext::lookup_only) context runs nothing for a
    /// call id it holds no record of. A cell restored after a reset sends
    /// such a call again under the same id in that context; a call of any
    /// other tool that was sent but never answered answers the cell that its
    /// outcome is unknown, and is not sent again.
    #[must_use]
    pub const fn replay_safe(mut self) -> Self {
        self.replay_safe = true;
        self
    }

    /// A frozen MCP tool, called on `client` with the checks of the MCP pack's
    /// own tool: its definition is current, cancellation reaches it, and its
    /// result is bounded. It is admitted under the pack's definition.
    ///
    /// # Errors
    ///
    /// Returns an invalid-definition error when the record forms no valid
    /// tool definition, as the pack's own registration would.
    #[cfg(feature = "mcp")]
    pub fn mcp(
        client: &Arc<crate::mcp::McpClient>,
        record: &crate::mcp::McpToolRecord,
    ) -> Result<Self, ToolRuntimeError> {
        Ok(Self::from_definition(
            &crate::mcp::tool_definition(record)?,
            Arc::new(McpNested {
                client: Arc::clone(client),
                record: record.clone(),
            }),
        ))
    }

    /// A registered tool, run by its own executor under the nested call's
    /// context, as a direct call of it would run: its input is validated
    /// against its definition and its outcome bounded by its own contract.
    /// It is not replay-safe; mark it so when its executor answers a call id
    /// it already ran with that run's outcome.
    ///
    /// # Errors
    ///
    /// Returns a registration error when the tool forms no valid registry.
    pub fn from_registration(registration: &ToolRegistration) -> Result<Self, ToolRuntimeError> {
        let mut registry = plakous_tools::ToolRegistryBuilder::default();
        registry.register(registration.clone())?;
        Ok(Self::from_definition(
            registration.definition(),
            Arc::new(RegisteredNested {
                registry: registry.freeze(),
            }),
        ))
    }

    /// The tool's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.definition.name().as_str()
    }

    /// The member and function name a cell calls this tool by.
    pub(super) fn member(&self) -> String {
        self.name().replace('-', "_")
    }

    /// The tool as a presentation's catalog names and describes it.
    #[must_use]
    pub fn catalog(&self) -> CatalogTool {
        CatalogTool {
            name: self.name().to_owned(),
            description: self.definition.description().to_owned(),
            input: match self.definition.input() {
                ToolInputContract::Utf8(_) => CatalogInput::Text,
                _ => CatalogInput::Structured(self.schema.clone()),
            },
            returns: self.returns,
        }
    }
}

/// A nested tool's `outcome` as the cell receives it: its text as the error
/// the cell sees unless it succeeded; else, with `json`, the value that text
/// holds when it is JSON; else the text.
///
/// # Errors
///
/// Returns the outcome's text when it did not succeed.
pub fn cell_value(outcome: &ToolOutcome, json: bool) -> Result<CellValue, String> {
    let text = outcome.joined_text();
    if outcome.kind() != plakous_tools::ToolOutcomeKind::Success {
        return Err(text);
    }
    if json {
        return Ok(
            serde_json::from_str::<Value>(&text).map_or(CellValue::Str(text), CellValue::from)
        );
    }
    Ok(CellValue::Str(text))
}

/// A nested call's `outcome` as a cell value: [`cell_value`] of its text,
/// or, when it carries images and no text, as `view_image` does, each image
/// as `{image_url, detail}`, one image as the object itself. Images beside
/// text, as `image_gen` returns, are dropped, so their bytes never reach
/// the cell's heap or its snapshots.
fn nested_value(outcome: &ToolOutcome, json: bool) -> Result<CellValue, String> {
    let images = outcome
        .parts()
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Image(image) => Some(image),
            _ => None,
        })
        .collect::<Vec<_>>();
    if images.is_empty()
        || outcome.kind() != plakous_tools::ToolOutcomeKind::Success
        || !outcome.joined_text().is_empty()
    {
        return cell_value(outcome, json);
    }
    let mut values = images
        .into_iter()
        .map(|image| {
            let url = plakous_tools::internal::inline_image_data_url(image)
                .ok_or("this tool returned an image a cell cannot hold")?;
            let detail = image.detail().map(|detail| match detail {
                ImageDetailHint::Low => "low",
                ImageDetailHint::High => "high",
                ImageDetailHint::Original => "original",
                _ => "auto",
            });
            Ok(CellValue::from(
                json!({ "image_url": url, "detail": detail }),
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(if values.len() == 1 {
        values.remove(0)
    } else {
        CellValue::List(values)
    })
}

/// What an output item shows as text: its own, or a placeholder for media
/// a tool result does not carry.
pub(super) fn item_text(item: OutputItem) -> String {
    match item {
        OutputItem::Text { text } | OutputItem::Notify { text } => text,
        OutputItem::Image { .. } => "[image omitted]".to_owned(),
        OutputItem::Audio { .. } => "[audio omitted]".to_owned(),
    }
}

/// Cuts `text` to at most `max` bytes at a character boundary; returns
/// whether it cut.
pub(super) fn cut_to(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut at = max;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text.truncate(at);
    true
}

/// `text` as a cell tool's result: a failure when the cell failed.
pub(super) fn cell_result(text: String, failed: bool) -> Result<ToolOutcome, ToolRuntimeError> {
    if failed {
        ToolOutcome::failure_text(text)
    } else {
        ToolOutcome::success_text(text)
    }
}

/// A presented tool lowered through its projection to the canonical tool
/// that runs it.
struct ProjectedNested {
    projection: ToolProjectionMap,
    registry: FrozenToolRegistry,
    exposed: ToolName,
    object: bool,
    content: bool,
}

impl NestedCall for ProjectedNested {
    fn call<'a>(
        &'a self,
        input: Value,
        _site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            let raw = match input {
                Value::String(text) => text,
                input => input.to_string(),
            };
            let projected = self
                .projection
                .prepare_in_environment(
                    plakous_tools::ToolInvocationRequest::new(
                        context.run_id(),
                        context.turn_id(),
                        context.attempt_id(),
                        // The nested call's derived id, which its context carries.
                        context.call_id(),
                        self.exposed.clone(),
                        plakous_model::ToolCorrelation::default(),
                        raw,
                    ),
                    context.environment(),
                )
                .map_err(|error| error.to_string())?;
            let (invocation, receipt) = projected.into_parts();
            let executor = plakous_tools::internal::executor(&self.registry, &invocation)
                .map_err(|error| error.to_string())?;
            let outcome = executor
                .execute(invocation, context.clone())
                .await
                .map_err(|error| error.to_string())?;
            // The canonical text, which a cell need not unwrap from a
            // `{"result": ...}` envelope; an object where the projection
            // returns one to programs, and model content as a direct call
            // raises it.
            let outcome = match receipt {
                Some(receipt) if self.object || self.content => self
                    .projection
                    .raise(&receipt, outcome)
                    .map_err(|error| error.to_string())?,
                _ => outcome,
            };
            nested_value(&outcome, self.object)
        })
    }
}

/// A registered tool's executor, over a registry of that one tool.
struct RegisteredNested {
    registry: FrozenToolRegistry,
}

impl NestedCall for RegisteredNested {
    fn call<'a>(
        &'a self,
        input: Value,
        _site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            let definition = self
                .registry
                .definitions()
                .first()
                .ok_or("the nested tool is not registered")?;
            let raw = match (definition.input(), input) {
                (ToolInputContract::Utf8(_), Value::String(text)) => text,
                (_, input) => input.to_string(),
            };
            let invocation = self
                .registry
                .prepare(plakous_tools::ToolInvocationRequest::new(
                    context.run_id(),
                    context.turn_id(),
                    context.attempt_id(),
                    // The nested call's derived id, which its context carries.
                    context.call_id(),
                    definition.name().clone(),
                    plakous_model::ToolCorrelation::default(),
                    raw,
                ))
                .map_err(|error| error.to_string())?;
            let executor = plakous_tools::internal::executor(&self.registry, &invocation)
                .map_err(|error| error.to_string())?;
            let outcome = executor
                .execute(invocation, context.clone())
                .await
                .map_err(|error| error.to_string())?;
            nested_value(&outcome, true)
        })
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

/// Bounds, identity and nested-call policy of the `code_js` and `code_py`
/// tools.
#[derive(Clone)]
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
    /// The policy each nested call is admitted under, by the nested tool's
    /// own definition, as a direct call of it would be.
    pub policy: Arc<dyn ToolPolicy>,
    /// Told of each nested call the cells make.
    pub observer: Option<Arc<dyn NestedCallObserver>>,
}

impl std::fmt::Debug for CodeModeToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodeModeToolOptions")
            .field("limits", &self.limits)
            .field("max_running", &self.max_running)
            .field("max_nested", &self.max_nested)
            .field("max_suspensions", &self.max_suspensions)
            .field("max_result_bytes", &self.max_result_bytes)
            .field("id_prefix", &self.id_prefix)
            .field("policy", &self.policy.revision())
            .field("observer", &self.observer.is_some())
            .finish()
    }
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
            // Every registered nested tool, as before nested calls were
            // admitted; an embedder with a fenced policy passes it here.
            policy: Arc::new(AlwaysAllowPolicy),
            observer: None,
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
    let mut session = CellSession::new(
        Arc::clone(store),
        Arc::clone(clock),
        nested,
        Arc::clone(&options.policy),
        CellSessionOptions {
            javascript: options.limits,
            python: options.limits,
            max_running: options.max_running,
            max_suspensions: options.max_suspensions,
            max_cells: usize::MAX,
            retain_state: false,
            ..CellSessionOptions::default()
        },
    )?;
    if let Some(observer) = &options.observer {
        session = session.with_observer(Arc::clone(observer));
    }
    let session = Arc::new(session);
    [Language::JavaScript, Language::Python]
        .into_iter()
        .map(|language| {
            registration(
                Executor {
                    language,
                    session: Arc::clone(&session),
                    max_result_bytes: options.max_result_bytes,
                },
                &options.id_prefix,
            )
        })
        .collect()
}

/// Forgets a cell however its call ends, a dropped one too.
struct Forget<'a> {
    session: &'a CellSession,
    cell: &'a str,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.session.forget(self.cell);
    }
}

struct Executor {
    language: Language,
    session: Arc<CellSession>,
    max_result_bytes: usize,
}

fn invalid(error: impl std::fmt::Display) -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::InvalidDefinition,
        format!("code mode tool definition is invalid: {error}"),
    )
}

fn registration(executor: Executor, prefix: &str) -> Result<ToolRegistration, ToolRuntimeError> {
    let nested = executor.session.nested();
    let names = nested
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
    for tool in nested {
        identity.push(tool.name().as_bytes());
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
            let execution =
                |error: String| ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, error);
            // No cell outlives its call here: any still open was left by
            // an activation that ended.
            self.session
                .forget_orphans()
                .map_err(|error| execution(error.to_string()))?;
            let driving = self
                .session
                .open(self.language)
                .map_err(|error| execution(error.to_string()))?;
            let cell = driving.cell().to_owned();
            let _forget = Forget {
                session: &self.session,
                cell: &cell,
            };
            // No window: the cell runs to its end within this call.
            let observation = self
                .session
                .start(driving, self.language, &code, None, &context)
                .await
                .map_err(|error| execution(error.to_string()))?;
            match observation.state {
                CellState::Done(completion) => {
                    present(observation.output, &completion, self.max_result_bytes)
                }
                _ => Err(execution("the cell did not finish".to_owned())),
            }
        })
    }
}

/// The cell's output and its end as the tool's result.
fn present(
    output: Vec<OutputItem>,
    completion: &Completion,
    max_bytes: usize,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let mut text = String::new();
    for item in output {
        let part = item_text(item);
        text.push_str(&part);
        if !part.ends_with('\n') {
            text.push('\n');
        }
    }
    if let Some(value) = &completion.value {
        let _ = writeln!(text, "{value}");
    }
    if let Some(error) = &completion.error {
        let _ = writeln!(text, "{error}");
    }
    if cut_to(&mut text, max_bytes) {
        text.push_str("\n[output truncated]");
    }
    if text.is_empty() {
        text.push_str("(no output)");
    }
    cell_result(text, completion.error.is_some())
}

#[cfg(all(test, unix))]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
