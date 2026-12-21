//! Code Mode's two runtimes over one [`CellSession`]: `exec` and `wait`,
//! with JavaScript cells on djs or Python cells on micro-monty, and the
//! model-visible text of [`super::presentation`] and its result grammars.
//!
//! Whether `exec` takes raw UTF-8 source or a JSON object is a provider wire
//! switch ([`CodeModeTools::custom`]), not a third runtime. The registrations
//! carry short descriptions; the full text, which embeds the nested catalog,
//! reaches the model through [`code_mode_pack`]'s projection. A session's
//! nested catalog is known only once its surface compiles, after the
//! registrations exist, so the registrations run the session a
//! [`CodeModeCells`] is bound to.

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use plakous_model::{
    ImageBlock, ImageDetailHint, MediaSource, ProjectedCustomToolFormatV2, TextBlock, Timestamp,
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
    ToolResultPart, Utf8TextContractV1,
};
use plakous_tools::{
    MenuBinding, MenuEntry, MenuShape, RegisteredToolId, ToolContext, ToolExecutor,
    ToolExecutorBindingIdentity, ToolExecutorId, ToolFuture, ToolInvocation, ToolOutcome, ToolPack,
    ToolProjectionLoweringV2, ToolProjectionRaisingV2, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::Value;

use super::executor::{cell_result, cut_to, item_text};
use super::presentation::{
    self, CatalogTool, ContentItem, DEFAULT_OUTPUT_TOKENS, DEFAULT_YIELD_MS, EXEC_SOURCE_BYTES,
    ImageDetail, JAVASCRIPT_EXEC_GRAMMAR, MAX_EXEC_YIELD_MS, MAX_WAIT_MS, PYTHON_EXEC_GRAMMAR,
    PYTHON_MAX_OUTPUT_BYTES, WAIT_DESCRIPTION,
};
use super::{
    CellSession, CellSessionError, CellState, Language, Observation, OutputItem, PythonBootstrap,
};

/// The model-visible names of Code Mode's two tools.
pub const EXEC_TOOL_NAME: &str = "exec";
/// See [`EXEC_TOOL_NAME`].
pub const WAIT_TOOL_NAME: &str = "wait";

/// One Code Mode runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeMode {
    /// JavaScript cells on djs; nested tools on the global `tools` object.
    Js,
    /// Python cells on micro-monty; nested tools as injected async functions.
    Py,
}

impl CodeMode {
    /// The engine its cells run on.
    #[must_use]
    pub const fn language(self) -> Language {
        match self {
            Self::Js => Language::JavaScript,
            Self::Py => Language::Python,
        }
    }

    /// The Python bootstrap its cells run over `catalog`: typed keyword
    /// wrappers, `help` and `ToolError`. JavaScript cells need none.
    ///
    /// # Errors
    ///
    /// Returns the bootstrap bound `catalog` exceeds.
    pub fn bootstrap(self, catalog: &[CatalogTool]) -> Result<Option<PythonBootstrap>, String> {
        match self {
            Self::Js => Ok(None),
            Self::Py => presentation::python_bootstrap(catalog),
        }
    }

    /// The `exec` description over `catalog`; `custom` when `exec` takes raw
    /// source.
    #[must_use]
    pub fn exec_description(self, catalog: &[CatalogTool], custom: bool) -> String {
        match self {
            Self::Js => presentation::javascript_exec_description(catalog, custom),
            Self::Py => presentation::python_exec_description(catalog, custom),
        }
    }

    const fn grammar(self) -> &'static str {
        match self {
            Self::Js => JAVASCRIPT_EXEC_GRAMMAR,
            Self::Py => PYTHON_EXEC_GRAMMAR,
        }
    }
}

/// One line's Code Mode tools: the runtime and how `exec` takes its source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodeModeTools {
    /// The runtime its cells run on.
    pub mode: CodeMode,
    /// `exec` takes raw UTF-8 source under a grammar, as a provider wire with
    /// custom tools carries it; otherwise a JSON object with a `code` field.
    pub custom: bool,
}

/// The session a composition's registrations run, bound once.
#[derive(Clone, Default)]
pub struct CodeModeCells(Arc<OnceLock<Arc<CellSession>>>);

impl CodeModeCells {
    /// Binds `session`; the registrations run it from now on.
    ///
    /// # Errors
    ///
    /// Refuses a second session.
    pub fn bind(&self, session: Arc<CellSession>) -> Result<(), ToolRuntimeError> {
        self.0.set(session).map_err(|_| {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Registration,
                "a composition's cells are bound once",
            )
        })
    }

    fn session(&self) -> Result<&Arc<CellSession>, ToolRuntimeError> {
        self.0.get().ok_or_else(|| {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                "the composition's cells are not bound",
            )
        })
    }
}

fn invalid(error: impl std::fmt::Display) -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::InvalidDefinition,
        format!("Code Mode tool definition is invalid: {error}"),
    )
}

fn exec_input(tools: CodeModeTools) -> Result<ToolInputContract, ToolRuntimeError> {
    if tools.custom {
        Ok(ToolInputContract::Utf8(
            Utf8TextContractV1::new(EXEC_SOURCE_BYTES).map_err(invalid)?,
        ))
    } else {
        ToolInputContract::structured(presentation::exec_schema()).map_err(invalid)
    }
}

/// The `exec` and `wait` registrations of `tools` over `cells`, under ids
/// `<id_prefix>.<name>.v1`. `identity` names what the cells nest, such as
/// their registry's digest; it is part of each registration's binding
/// identity.
///
/// # Errors
///
/// Returns an invalid-definition error for an id prefix that forms no
/// valid tool id.
pub fn code_mode_registrations(
    tools: CodeModeTools,
    cells: &CodeModeCells,
    id_prefix: &str,
    identity: &[u8],
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    let wait_input = ToolInputContract::structured(presentation::wait_schema()).map_err(invalid)?;
    let language = tools.mode.language();
    [
        (EXEC_TOOL_NAME, exec_input(tools)?, false),
        (WAIT_TOOL_NAME, wait_input, true),
    ]
    .into_iter()
    .map(|(name, input, wait)| {
        let namespace = format!("{id_prefix}.v1");
        let definition = ToolDefinition::new(
            ToolName::new(name).map_err(invalid)?,
            namespace.clone(),
            if wait {
                "Wait on a running exec cell.".to_owned()
            } else {
                format!("Run a {} cell.", language.engine())
            },
            input,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            // A cell may call mutating tools, and a wait resumes it.
            ToolEffect::Mutating,
        )
        .map_err(invalid)?;
        let binding = ToolExecutorBindingIdentity::new(
            1,
            &[
                namespace.as_bytes(),
                name.as_bytes(),
                language.engine().as_bytes(),
                language.revision().as_bytes(),
                identity,
            ],
        )?;
        Ok(ToolRegistration::new(
            RegisteredToolId::new(format!("{id_prefix}.{name}.v1"))?,
            ToolExecutorId::new(format!("{id_prefix}.{name}.executor.v1"))?,
            binding,
            definition,
            Arc::new(Executor {
                tools,
                wait,
                cells: cells.clone(),
            }),
        ))
    })
    .collect()
}

/// The pack that presents `tools`' registrations to the model with their
/// full descriptions over `catalog`, the cells' nested tools in order.
#[must_use]
pub fn code_mode_pack(tools: CodeModeTools, catalog: Vec<CatalogTool>) -> Arc<dyn ToolPack> {
    Arc::new(CodeModePack { tools, catalog })
}

struct CodeModePack {
    tools: CodeModeTools,
    catalog: Vec<CatalogTool>,
}

impl ToolPack for CodeModePack {
    fn id(&self) -> &'static str {
        "plakous.code-mode.v2"
    }

    fn menu(&self) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        let entry = |name: &str, shape: MenuShape| {
            Ok::<_, ToolRuntimeError>(
                MenuEntry::new(
                    name,
                    vec![MenuBinding::by_effect(
                        ToolName::new(name).map_err(invalid)?,
                    )],
                    shape,
                    ToolProjectionLoweringV2::CanonicalPassthrough,
                )
                .with_raising(ToolProjectionRaisingV2::ModelContentIdentityV1),
            )
        };
        let description = Arc::from(
            self.tools
                .mode
                .exec_description(&self.catalog, self.tools.custom),
        );
        let exec = if self.tools.custom {
            MenuShape::CustomUtf8 {
                description,
                input: Utf8TextContractV1::new(EXEC_SOURCE_BYTES).map_err(invalid)?,
                format: ProjectedCustomToolFormatV2::lark(self.tools.mode.grammar())
                    .map_err(invalid)?,
            }
        } else {
            MenuShape::Structured {
                description,
                schema: presentation::exec_schema(),
            }
        };
        Ok(vec![
            entry(EXEC_TOOL_NAME, exec)?,
            entry(
                WAIT_TOOL_NAME,
                MenuShape::Structured {
                    description: Arc::from(WAIT_DESCRIPTION),
                    schema: presentation::wait_schema(),
                },
            )?,
        ])
    }
}

struct Executor {
    tools: CodeModeTools,
    wait: bool,
    cells: CodeModeCells,
}

fn elapsed(start: Timestamp, end: Timestamp) -> Duration {
    let at = |stamp: Timestamp| Duration::new(stamp.seconds(), stamp.nanoseconds());
    at(end).saturating_sub(at(start))
}

impl ToolExecutor for Executor {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let session = self.cells.session()?;
            let input = invocation.arguments().value();
            let number = |key: &str| input.get(key).and_then(Value::as_u64);
            let mut window = number("yield_time_ms").unwrap_or(DEFAULT_YIELD_MS);
            let mut budget = number(if self.wait {
                "max_tokens"
            } else {
                "max_output_tokens"
            });
            let started = context.now();
            let observed = if self.wait {
                let cell = input
                    .get("cell_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let terminate = input
                    .get("terminate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                session
                    .wait(
                        cell,
                        Some(Duration::from_millis(window.min(MAX_WAIT_MS))),
                        terminate,
                        &context,
                    )
                    .await
            } else {
                let raw = match &**input {
                    Value::String(source) => source.as_str(),
                    _ => input
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                };
                // A raw JavaScript source may open with its pragma line,
                // which sets the yield window and the output budget.
                let parsed;
                let source = if self.tools.custom && self.tools.mode == CodeMode::Js {
                    parsed = match presentation::parse_exec_source(raw) {
                        Ok(parsed) => parsed,
                        Err(error) => return ToolOutcome::failure_text(error),
                    };
                    window = parsed.yield_time_ms.unwrap_or(DEFAULT_YIELD_MS);
                    budget = parsed
                        .max_output_tokens
                        .and_then(|tokens| u64::try_from(tokens).ok());
                    parsed.code.as_str()
                } else {
                    raw
                };
                session
                    .exec(
                        self.tools.mode.language(),
                        source,
                        Some(Duration::from_millis(window.min(MAX_EXEC_YIELD_MS))),
                        &context,
                    )
                    .await
            };
            // Neither cancellation nor a lost answer rules out a nested effect.
            if let Err(
                CellSessionError::Cancelled(message) | CellSessionError::OutcomeUnknown(message),
            ) = observed
            {
                return ToolOutcome::outcome_unknown_text(format!(
                    "{message}; nested tools may have acted"
                ));
            }
            let wall = elapsed(started, context.now());
            match self.tools.mode {
                CodeMode::Js => javascript_result(
                    observed,
                    wall,
                    usize::try_from(budget.unwrap_or(DEFAULT_OUTPUT_TOKENS)).unwrap_or(usize::MAX),
                ),
                CodeMode::Py => {
                    // Four bytes a token, under the default budget when the
                    // call names none: a whole observation of escaped text
                    // would pass the bound on one tool result.
                    let bytes = budget
                        .unwrap_or(DEFAULT_OUTPUT_TOKENS)
                        .saturating_mul(4)
                        .min(PYTHON_MAX_OUTPUT_BYTES);
                    python_result(observed, usize::try_from(bytes).unwrap_or(usize::MAX))
                }
            }
        })
    }
}

/// The text a cell lost between observations ends with.
const LOST: &str =
    "the host running the cell stopped while it was computing, so nothing of it was kept";

/// The status line words of one runtime.
struct StatusWords {
    /// Followed by the cell ID.
    running: &'static str,
    completed: &'static str,
    failed: &'static str,
    terminated: &'static str,
}

const JAVASCRIPT_STATUS: StatusWords = StatusWords {
    running: "Script running with cell ID",
    completed: "Script completed",
    failed: "Script failed",
    terminated: "Script terminated",
};

const PYTHON_STATUS: StatusWords = StatusWords {
    running: "Python cell running with cell ID",
    completed: "Python cell completed",
    failed: "Python cell failed",
    terminated: "Python interpreter reset",
};

/// What one observation shows the model: its status line, output, final
/// value and error.
struct Reported {
    status: String,
    output: Vec<OutputItem>,
    value: Option<String>,
    error: Option<String>,
}

/// `observed` in `words`, or the session error that is the whole result.
fn reported(
    observed: Result<Observation, CellSessionError>,
    words: &StatusWords,
) -> Result<Reported, CellSessionError> {
    let observation = match observed {
        Ok(observation) => observation,
        Err(CellSessionError::Failed(error)) => {
            return Ok(Reported {
                status: words.failed.to_owned(),
                output: Vec::new(),
                value: None,
                error: Some(error),
            });
        }
        Err(error) => return Err(error),
    };
    let (status, value, error) = match observation.state {
        CellState::Running => (
            format!("{} {}", words.running, observation.cell),
            None,
            None,
        ),
        CellState::Done(completion) => match completion.error {
            Some(error) => (words.failed.to_owned(), None, Some(error)),
            None => (words.completed.to_owned(), completion.value, None),
        },
        CellState::Terminated => (words.terminated.to_owned(), None, None),
        CellState::Lost => (words.failed.to_owned(), None, Some(LOST.to_owned())),
    };
    Ok(Reported {
        status,
        output: observation.output,
        value,
        error,
    })
}

/// One result built at a text budget: the whole result as text when it
/// shows no image, else its parts.
enum Fitted {
    Text(String),
    Parts(Vec<ToolResultPart>),
}

/// Builds the result at `budget` and, while it would pass the agent
/// runtime's bound on one tool result, again with less text. Images, which
/// cost `image_bytes`, are kept whole: the text gets first as many units as
/// the images leave room for, at `unit_bytes` each, then half as many,
/// until the result fits.
fn fit(
    failed: bool,
    image_bytes: u64,
    unit_bytes: u64,
    mut budget: usize,
    mut build: impl FnMut(usize) -> Result<Fitted, ToolRuntimeError>,
) -> Result<ToolOutcome, ToolRuntimeError> {
    loop {
        let parts = match build(budget)? {
            Fitted::Text(text) => return cell_result(text, failed),
            Fitted::Parts(parts) => parts,
        };
        let outcome = if failed {
            ToolOutcome::failure(parts)
        } else {
            ToolOutcome::success(parts)
        };
        match outcome {
            Err(error) if error.kind() == ToolRuntimeErrorKind::ResourceLimit && budget > 0 => {
                let room = super::MAX_CELL_IMAGE_BYTES.saturating_sub(image_bytes);
                let fits = usize::try_from(room / unit_bytes).unwrap_or(usize::MAX);
                budget = (budget / 2).min(fits);
            }
            outcome => return outcome,
        }
    }
}

/// The product JavaScript result grammar: a status, the wall time, then the
/// output items after the token budget, with a host error appended.
fn javascript_result(
    observed: Result<Observation, CellSessionError>,
    wall: Duration,
    max_tokens: usize,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let Reported {
        status,
        output,
        error,
        ..
    } = match reported(observed, &JAVASCRIPT_STATUS) {
        Ok(reported) => reported,
        Err(error) => return ToolOutcome::failure_text(error.to_string()),
    };
    let failed = error.is_some();
    let mut items = output
        .into_iter()
        .map(|item| match item {
            OutputItem::Image { url, detail } => ContentItem::InputImage {
                image_url: url,
                detail: detail
                    .and_then(|detail| serde_json::from_value(Value::String(detail)).ok()),
            },
            item => ContentItem::InputText {
                text: item_text(item),
            },
        })
        .collect::<Vec<_>>();
    if let Some(error) = error {
        items.push(ContentItem::InputText {
            text: format!("Script error:\n{error}"),
        });
    }
    let seconds = (wall.as_secs_f64() * 10.0).round() / 10.0;
    let head = format!("{status}\nWall time {seconds:.1} seconds\nOutput:\n");
    let image_bytes = items
        .iter()
        .map(|item| match item {
            ContentItem::InputImage { image_url, .. } => super::image_cost(image_url),
            _ => 0,
        })
        .sum::<u64>();
    // Four bytes a token, and room for JSON escapes.
    fit(failed, image_bytes, 8, max_tokens, |budget| {
        let (mut parts, text) = result_parts(head.clone(), items.clone(), budget)?;
        if parts.is_empty() {
            return Ok(Fitted::Text(text));
        }
        if !text.is_empty() {
            parts.push(text_part(text)?);
        }
        Ok(Fitted::Parts(parts))
    })
}

/// The result parts of `items` after `max_tokens`, after `head`: a text
/// holds the items up to the next image, each starting on its own line, and
/// an image is its own part, in order. The text after the last image is
/// returned apart; with no image, it is the whole result.
fn result_parts(
    mut text: String,
    items: Vec<ContentItem>,
    max_tokens: usize,
) -> Result<(Vec<ToolResultPart>, String), ToolRuntimeError> {
    let mut parts = Vec::new();
    let mut fresh = true;
    for item in presentation::truncate_content_items(items, max_tokens) {
        let part = match item {
            ContentItem::InputImage { image_url, detail } => match image_part(&image_url, detail) {
                Some(image) => {
                    if !text.is_empty() {
                        parts.push(text_part(std::mem::take(&mut text))?);
                    }
                    parts.push(ToolResultPart::Image(image));
                    fresh = true;
                    continue;
                }
                None => "[image omitted]".to_owned(),
            },
            ContentItem::InputText { text } => text,
            ContentItem::InputAudio { .. } => "[audio omitted]".to_owned(),
        };
        if !fresh && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&part);
        fresh = false;
    }
    Ok((parts, text))
}

/// A cell's `image(...)` output as a result image, or `None` for a URL no
/// image part holds.
fn image_part(url: &str, detail: Option<ImageDetail>) -> Option<ImageBlock> {
    let media_type = url
        .strip_prefix("data:")?
        .split([';', ','])
        .next()
        .filter(|media_type| !media_type.is_empty())?;
    let detail = detail.map(|detail| match detail {
        ImageDetail::Auto => ImageDetailHint::Auto,
        ImageDetail::Low => ImageDetailHint::Low,
        ImageDetail::High => ImageDetailHint::High,
        ImageDetail::Original => ImageDetailHint::Original,
    });
    ImageBlock::with_detail(media_type, MediaSource::data_url(url).ok()?, detail).ok()
}

fn text_part(text: String) -> Result<ToolResultPart, ToolRuntimeError> {
    TextBlock::new(text, None)
        .map(ToolResultPart::Text)
        .map_err(|error| ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, error.to_string()))
}

/// The Python PTC result grammar: a status line, then the output bounded
/// to `max_bytes`.
fn python_result(
    observed: Result<Observation, CellSessionError>,
    max_bytes: usize,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let Reported {
        status,
        output,
        value,
        error,
    } = match reported(observed, &PYTHON_STATUS) {
        Ok(reported) => reported,
        Err(error) => return ToolOutcome::failure_text(error.to_string()),
    };
    // As a REPL shows it: a `None` result is not echoed.
    let value = value.filter(|value| value != "None");
    let failed = error.is_some();
    // The text before each image and after the last, and the images.
    let mut runs = Vec::new();
    let mut body = String::new();
    let mut images = Vec::new();
    let mut image_bytes = 0_u64;
    for item in output {
        if let OutputItem::Image { url, detail } = &item {
            let detail = detail
                .clone()
                .and_then(|detail| serde_json::from_value(Value::String(detail)).ok());
            if let Some(image) = image_part(url, detail) {
                image_bytes += super::image_cost(url);
                images.push(image);
                runs.push(std::mem::take(&mut body));
                continue;
            }
        }
        // Printed text keeps its own line ends; a placeholder ends its line.
        let media = !matches!(item, OutputItem::Text { .. } | OutputItem::Notify { .. });
        body.push_str(&item_text(item));
        if media {
            body.push('\n');
        }
    }
    for line in value.into_iter().chain(error) {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        let _ = writeln!(body, "{line}");
    }
    runs.push(body);
    // Room for JSON escapes.
    fit(failed, image_bytes, 2, max_bytes, |budget| {
        let mut runs = runs.clone();
        cut_runs(&mut runs, budget);
        runs[0].insert_str(0, &format!("{status}\n"));
        if images.is_empty() {
            return Ok(Fitted::Text(runs.remove(0)));
        }
        let mut parts = Vec::new();
        for (index, run) in runs.into_iter().enumerate() {
            if !run.is_empty() {
                parts.push(text_part(run)?);
            }
            if let Some(image) = images.get(index) {
                parts.push(ToolResultPart::Image(image.clone()));
            }
        }
        Ok(Fitted::Parts(parts))
    })
}

/// Cuts `runs`, in order, to `max_bytes` of text between them: the run
/// the bound falls in ends with a truncation notice, and later runs are
/// emptied.
fn cut_runs(runs: &mut [String], max_bytes: usize) {
    let mut left = max_bytes;
    let mut cut = false;
    for run in runs {
        if cut {
            run.clear();
        } else if cut_to(run, left) {
            let _ = write!(run, "\n[output truncated at {max_bytes} bytes]");
            cut = true;
        } else {
            left -= run.len();
        }
    }
}
