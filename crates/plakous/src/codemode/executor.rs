//! What a [`CellSession`](super::CellSession) runs over: the [`CellStore`] that keeps its cells
//! between activations ([`MemoryCellStore`] in process memory), the
//! [`NestedTool`]s a cell calls and the [`NestedCallObserver`] told of each
//! call, and the text and value helpers the presentations share.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use plakous_model::{
    ImageDetailHint, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract, ToolResultPart,
};
use plakous_tools::{
    FrozenToolRegistry, ToolContext, ToolOutcome, ToolProjectionMap, ToolRegistration,
    ToolRuntimeError, ToolRuntimeErrorKind,
};
use serde_json::{Value, json};

use super::presentation::{CatalogInput, CatalogReturns, CatalogTool};
use super::{CellValue, OutputItem};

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

/// How a cell reaches a nested tool.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum NestedKind {
    /// Under its own name, with one input.
    #[default]
    Tool,
    /// `tools.search(query)`.
    Search,
    /// `tools.call(name, args)`.
    Call,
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
    pub(super) kind: NestedKind,
}

impl NestedTool {
    /// A tool presented as `definition` and run by `target`; a free-text
    /// input is a string. It is not replay-safe, and its declared result is
    /// its output contract's ([`returns_of`]); `target` must resolve to it.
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
            returns: returns_of(definition),
            kind: NestedKind::Tool,
        }
    }

    /// Declares that the target resolves to the JSON value its text holds,
    /// for a tool whose contract is model content but whose text is always
    /// one JSON object, such as a topology tool.
    #[must_use]
    pub fn returning_json(mut self) -> Self {
        self.returns = CatalogReturns::Json(None);
        self
    }

    /// The tool a presentation exposes as `exposed` in `projection`, run by
    /// the canonical tool of `registry` it lowers to, with its result raised
    /// as a direct call's is. The cell sees the exposed name, description
    /// and input; the session's policy admits the call under the canonical
    /// definitions, as it admits a direct call of the exposed name, and
    /// only when it allows every canonical operation the name lowers to.
    /// A process tool resolves to its raised object, `read` to its page
    /// text or its image, and every other tool to its canonical result.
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
        // A process tool resolves to its raised object; `read` to its raised
        // text or image; every other tool to its canonical result, as its
        // own output contract declares it.
        let (raising, returns) = match entry.raising() {
            plakous_tools::ToolProjectionRaisingV2::ProcessResult
            | plakous_tools::ToolProjectionRaisingV2::Identity => (
                Raising::Raise,
                CatalogReturns::Json(Some(entry.output_schema().wire_document())),
            ),
            plakous_tools::ToolProjectionRaisingV2::ModelContentIdentityV1 => {
                (Raising::Raise, CatalogReturns::Content)
            }
            _ if entry.lowering() == plakous_tools::ToolProjectionLoweringV2::Read => {
                (Raising::ResultText, CatalogReturns::Content)
            }
            _ => (
                Raising::Canonical,
                match admitted.as_slice() {
                    [canonical] => returns_of(canonical),
                    _ => CatalogReturns::Content,
                },
            ),
        };
        let mut tool = Self::from_definition(
            &definition,
            Arc::new(ProjectedNested {
                projection: projection.clone(),
                registry: registry.clone(),
                exposed: exposed.clone(),
                raising,
                returns: returns.clone(),
            }),
        );
        tool.admitted = admitted;
        tool.returns = returns;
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
    /// result is bounded. It is admitted under the pack's definition, and the
    /// cell gets its result as a direct call does: under its
    /// `[untrusted data from ...]` header, with its images.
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
        let mut tool = Self::from_definition(
            &crate::mcp::tool_definition(record)?,
            Arc::new(McpNested {
                client: Arc::clone(client),
                record: record.clone(),
            }),
        );
        tool.returns = CatalogReturns::Framed;
        Ok(tool)
    }

    /// The deferred catalog's two nested tools, `tools.search(query)` and
    /// `tools.call(name, args)`, over the same handlers as Direct's
    /// `tool_search` and `tool_call`. Each is admitted under the Direct
    /// tool's definition; the catalog admits each inner call under the
    /// inner tool's own. A call resolves as the inner tool's result: JSON for
    /// a tool whose text is JSON, untrusted text with its header for an MCP
    /// tool, else its output contract's value. Empty for an empty catalog.
    ///
    /// # Errors
    ///
    /// Returns a definition error when a fixed definition cannot freeze.
    pub fn deferred(
        catalog: &Arc<plakous_tools::DeferredCatalog>,
    ) -> Result<Vec<Self>, ToolRuntimeError> {
        if catalog.is_empty() {
            return Ok(Vec::new());
        }
        let search = plakous_tools::deferred::search_definition()?;
        let call = plakous_tools::deferred::call_definition()?;
        [(search, NestedKind::Search), (call, NestedKind::Call)]
            .into_iter()
            .map(|(direct, kind)| {
                let (name, description) = match kind {
                    NestedKind::Search => (
                        "search",
                        "Search the deferred capabilities by keyword or namespace. An empty \
                         query lists the namespaces; a query returns matching tools with their \
                         description, mutability, exact JSON input schema and result.",
                    ),
                    _ => (
                        "call",
                        "Run one deferred tool that tools.search returned, by its exact name, \
                         with an args object matching its input schema; resolves to that \
                         tool's result.",
                    ),
                };
                let definition = ToolDefinition::new(
                    ToolName::new(name).map_err(invalid)?,
                    "plakous.code-mode.deferred.v1",
                    description,
                    direct.input().clone(),
                    ToolOutputContract::portable_model_content(),
                    ToolConcurrency::Serial,
                    direct.effect(),
                )
                .map_err(invalid)?;
                let mut tool = Self::from_definition(
                    &definition,
                    Arc::new(DeferredNested {
                        catalog: Arc::clone(catalog),
                        call: kind == NestedKind::Call,
                    }),
                );
                tool.admitted = vec![direct];
                tool.kind = kind;
                tool.returns = match kind {
                    NestedKind::Search => {
                        CatalogReturns::Json(Some(plakous_tools::deferred::search_result_schema()))
                    }
                    _ => CatalogReturns::Json(None),
                };
                // A search only reads: sent again after a reset, it reads again.
                Ok(if kind == NestedKind::Search {
                    tool.replay_safe()
                } else {
                    tool
                })
            })
            .collect()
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
        Self::registered(registration, returns_of(registration.definition()))
    }

    /// [`Self::from_registration`] for a tool whose text is always one JSON
    /// object, such as an external agent tool: it resolves to that value.
    ///
    /// # Errors
    ///
    /// Returns a registration error when the tool forms no valid registry.
    pub fn from_json_registration(
        registration: &ToolRegistration,
    ) -> Result<Self, ToolRuntimeError> {
        Self::registered(registration, CatalogReturns::Json(None))
    }

    fn registered(
        registration: &ToolRegistration,
        returns: CatalogReturns,
    ) -> Result<Self, ToolRuntimeError> {
        let mut registry = plakous_tools::ToolRegistryBuilder::default();
        registry.register(registration.clone())?;
        let mut tool = Self::from_definition(
            registration.definition(),
            Arc::new(RegisteredNested {
                registry: registry.freeze(),
                returns: returns.clone(),
            }),
        );
        tool.returns = returns;
        Ok(tool)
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
            input: match (self.kind, self.definition.input()) {
                (NestedKind::Search, _) => CatalogInput::Search,
                (NestedKind::Call, _) => CatalogInput::Call,
                (NestedKind::Tool, ToolInputContract::Utf8(_)) => CatalogInput::Text,
                (NestedKind::Tool, _) => CatalogInput::Structured(self.schema.clone()),
            },
            returns: self.returns.clone(),
        }
    }
}

/// What a tool's output contract says a cell receives: `Utf8` text is a
/// string, a `Structured` result the value it holds, and model content a
/// string or its images.
#[must_use]
pub fn returns_of(definition: &ToolDefinition) -> CatalogReturns {
    match definition.output() {
        ToolOutputContract::Utf8(_) => CatalogReturns::Text,
        ToolOutputContract::Structured(schema) => {
            CatalogReturns::Json(Some(schema.document().value().as_ref().clone()))
        }
        _ => CatalogReturns::Content,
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
        // A JSON result that carries a third party's text opens with its
        // untrusted line: the cell gets the object with that line kept in
        // `untrusted_data`.
        if let Some(object) = framed_object(&text) {
            return Ok(CellValue::from(object));
        }
        return Ok(
            serde_json::from_str::<Value>(&text).map_or(CellValue::Str(text), CellValue::from)
        );
    }
    Ok(CellValue::Str(text))
}

/// A nested call's `outcome` as the cell value `returns` declares: the text
/// as a string, the JSON value the text holds, or for model content its
/// text, or when it carries images and no text each image as
/// `{image_url, detail}` (one image as the object itself). Images beside
/// text, as `image_gen` returns, are dropped, so their bytes never reach the
/// cell's heap or its snapshots.
fn nested_value(outcome: &ToolOutcome, returns: &CatalogReturns) -> Result<CellValue, String> {
    if *returns == CatalogReturns::Framed {
        return framed_value(outcome);
    }
    let images = outcome
        .parts()
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Image(image) => Some(image),
            _ => None,
        })
        .collect::<Vec<_>>();
    if *returns != CatalogReturns::Content
        || images.is_empty()
        || outcome.kind() != plakous_tools::ToolOutcomeKind::Success
        || !outcome.joined_text().is_empty()
    {
        return cell_value(outcome, matches!(returns, CatalogReturns::Json(_)));
    }
    let mut values = images
        .into_iter()
        .map(|image| image_value(image).map(CellValue::from))
        .collect::<Result<Vec<_>, String>>()?;
    Ok(if values.len() == 1 {
        values.remove(0)
    } else {
        CellValue::List(values)
    })
}

/// An untrusted outcome as a cell receives it, as a direct call shows it:
/// its whole text with its `[untrusted data from ...]` header, or with
/// images `{text, images}`, each image as `{image_url, detail}`. A failure
/// is its text.
fn framed_value(outcome: &ToolOutcome) -> Result<CellValue, String> {
    let text = outcome.joined_text();
    if outcome.kind() != plakous_tools::ToolOutcomeKind::Success {
        return Err(text);
    }
    let images = outcome
        .parts()
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Image(image) => Some(image_value(image)),
            _ => None,
        })
        .collect::<Result<Vec<_>, _>>()?;
    if images.is_empty() {
        return Ok(framed_object(&text).map_or(CellValue::Str(text), CellValue::from));
    }
    Ok(CellValue::from(json!({ "text": text, "images": images })))
}

/// Untrusted text whose body after its `[untrusted data from ...]` line is
/// one JSON object, as that object with the line kept in `untrusted_data`.
fn framed_object(text: &str) -> Option<Value> {
    let (header, rest) = text.split_once('\n')?;
    if !header.starts_with("[untrusted data from ") || !header.ends_with(']') {
        return None;
    }
    let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(rest) else {
        return None;
    };
    object.insert("untrusted_data".to_owned(), Value::from(header));
    Some(Value::Object(object))
}

fn image_value(image: &plakous_model::ImageBlock) -> Result<Value, String> {
    let url = plakous_tools::internal::inline_image_data_url(image)
        .ok_or("this tool returned an image a cell cannot hold")?;
    let detail = image.detail().map(|detail| match detail {
        ImageDetailHint::Low => "low",
        ImageDetailHint::High => "high",
        ImageDetailHint::Original => "original",
        _ => "auto",
    });
    Ok(json!({ "image_url": url, "detail": detail }))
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

/// How a projected nested call turns its canonical outcome into its result.
#[derive(Clone, Copy)]
enum Raising {
    /// The canonical outcome is the result.
    Canonical,
    /// The projection raises it, as for a direct call.
    Raise,
    /// The projection raises it into `{"result": text}`, and the cell gets
    /// the text; an image passes through.
    ResultText,
}

/// The `result` string of a raised `{"result": text}` envelope.
fn result_text(outcome: ToolOutcome) -> Result<ToolOutcome, String> {
    if outcome.kind() != plakous_tools::ToolOutcomeKind::Success {
        return Ok(outcome);
    }
    let [ToolResultPart::Text(text)] = outcome.parts() else {
        return Ok(outcome);
    };
    let Ok(Value::Object(mut envelope)) = serde_json::from_str::<Value>(text.text()) else {
        return Ok(outcome);
    };
    match envelope.remove("result") {
        Some(Value::String(result)) if !result.is_empty() => {
            ToolOutcome::success_text(result).map_err(|error| error.to_string())
        }
        _ => ToolOutcome::success_text("\n").map_err(|error| error.to_string()),
    }
}

struct ProjectedNested {
    projection: ToolProjectionMap,
    registry: FrozenToolRegistry,
    exposed: ToolName,
    raising: Raising,
    returns: CatalogReturns,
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
            let outcome = match (receipt, self.raising) {
                (Some(receipt), Raising::Raise) => self
                    .projection
                    .raise(&receipt, outcome)
                    .map_err(|error| error.to_string())?,
                (Some(receipt), Raising::ResultText) => result_text(
                    self.projection
                        .raise(&receipt, outcome)
                        .map_err(|error| error.to_string())?,
                )?,
                _ => outcome,
            };
            nested_value(&outcome, &self.returns)
        })
    }
}

/// A registered tool's executor, over a registry of that one tool.
struct RegisteredNested {
    registry: FrozenToolRegistry,
    returns: CatalogReturns,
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
            nested_value(&outcome, &self.returns)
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
            let outcome = crate::mcp::map_call_result(
                self.record.server().as_str(),
                self.record.mcp_name(),
                result,
            )
            .map_err(|error| error.to_string())?;
            framed_value(&outcome)
        })
    }
}

/// The deferred catalog's search or call, for a cell.
struct DeferredNested {
    catalog: Arc<plakous_tools::DeferredCatalog>,
    call: bool,
}

impl NestedCall for DeferredNested {
    fn call<'a>(
        &'a self,
        input: Value,
        _site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            if !self.call {
                let query = input
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return Ok(CellValue::from(self.catalog.search(query)));
            }
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = input.get("arguments").cloned().unwrap_or(Value::Null);
            let outcome = self
                .catalog
                .call(name, arguments, context)
                .await
                .map_err(|error| error.to_string())?;
            let returns = match self.catalog.tool(name) {
                Some(tool) if tool.is_mcp() => CatalogReturns::Framed,
                Some(tool) if tool.returns() == plakous_tools::DeferredReturns::Json => {
                    CatalogReturns::Json(None)
                }
                Some(tool) => returns_of(tool.definition()),
                None => CatalogReturns::Text,
            };
            nested_value(&outcome, &returns)
        })
    }
}

fn invalid(error: impl std::fmt::Display) -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::InvalidDefinition,
        format!("code mode tool definition is invalid: {error}"),
    )
}
