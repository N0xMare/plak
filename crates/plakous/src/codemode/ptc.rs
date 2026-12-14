//! The cell presentations over one [`CellSession`]: the harness PTC
//! compositions' `exec_js` and `wait_js` or `exec_py` and `wait_py`, and
//! Codex Code Mode's own `exec` and `wait`, with the model-visible text of
//! [`super::presentation`] and its result grammars.
//!
//! The registrations carry short descriptions; the full text, which embeds
//! the nested catalog and passes a tool definition's description bound,
//! reaches the model through [`ptc_pack`]'s projection. A session's nested
//! catalog is known only once its surface compiles, after the
//! registrations exist, so the registrations run the session a
//! [`PtcCells`] is bound to.

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use plakous_model::{
    ImageBlock, ImageDetailHint, MediaSource, ProjectedCustomToolFormatV2, TextBlock, Timestamp,
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
    ToolResultPart, Utf8TextContractV1,
};
use plakous_tools::{
    CodingPresentation, MenuBinding, MenuEntry, MenuShape, PromptPin, RegisteredToolId,
    ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId, ToolFuture,
    ToolInvocation, ToolOutcome, ToolPack, ToolProjectionLoweringV2, ToolProjectionRaisingV2,
    ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
};
use serde_json::Value;

use super::executor::{cell_result, cut_to, item_text};
use super::presentation::{
    self, CODEX_EXEC_GRAMMAR, CODEX_EXEC_MAX_BYTES, CODEX_WAIT_DESCRIPTION, CatalogTool,
    CodexCatalog, ContentItem, DEFAULT_OUTPUT_TOKENS, DEFAULT_YIELD_MS, ImageDetail,
    JAVASCRIPT_WAIT_DESCRIPTION, MAX_WAIT_MS, PYTHON_CUSTOM_EXEC_GRAMMAR, PYTHON_MAX_OUTPUT_BYTES,
    PYTHON_SOURCE_BYTES, PYTHON_WAIT_DESCRIPTION,
};
use super::{
    CellSession, CellSessionError, CellState, Language, Observation, OutputItem, PythonBootstrap,
};

/// One cell presentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ptc {
    /// `exec_js`/`wait_js`, nested tools on the global `tools` object.
    JavaScript,
    /// `exec_py`/`wait_py`, nested tools as injected async functions. On the
    /// Codex vocabulary `exec_py` takes raw Python source under a grammar.
    Python,
    /// Codex Code Mode's `exec`/`wait`: `exec` takes raw JavaScript under
    /// the Codex Lark grammar and its first-line pragma.
    Codex,
}

/// The frozen Codex reference catalog, in order, which the exact Codex
/// `exec` wording describes; any other catalog gets the minimal wording.
const CODEX_EXACT_CATALOG: [&str; 7] = [
    "exec_command",
    "write_stdin",
    "apply_patch",
    "update_plan",
    "read_file",
    "search_repository",
    "inspect_image",
];

impl Ptc {
    const fn language(self) -> Language {
        match self {
            Self::JavaScript | Self::Codex => Language::JavaScript,
            Self::Python => Language::Python,
        }
    }

    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::JavaScript => ("exec_js", "wait_js"),
            Self::Python => ("exec_py", "wait_py"),
            Self::Codex => ("exec", "wait"),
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
            Self::JavaScript | Self::Codex => Ok(None),
            Self::Python => presentation::python_bootstrap(catalog),
        }
    }
}

/// The session a composition's registrations run, bound once.
#[derive(Clone, Default)]
pub struct PtcCells(Arc<OnceLock<Arc<CellSession>>>);

impl PtcCells {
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
        format!("PTC tool definition is invalid: {error}"),
    )
}

/// The `exec` and `wait` registrations of `ptc` over `cells`, under ids
/// `<id_prefix>.<name>.v1`. `custom` takes `exec_py`'s source as raw UTF-8;
/// Codex `exec` always takes raw UTF-8.
/// `identity` names what the cells nest, such as their registry's digest;
/// it is part of each registration's binding identity.
///
/// # Errors
///
/// Returns an invalid-definition error for an id prefix that forms no
/// valid tool id.
pub fn ptc_registrations(
    ptc: Ptc,
    custom: bool,
    cells: &PtcCells,
    id_prefix: &str,
    identity: &[u8],
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    let (exec, wait) = ptc.names();
    let exec_input = match (ptc, custom) {
        (Ptc::Python, true) => {
            ToolInputContract::Utf8(Utf8TextContractV1::new(PYTHON_SOURCE_BYTES).map_err(invalid)?)
        }
        (Ptc::Python, false) => {
            ToolInputContract::structured(presentation::python_exec_schema()).map_err(invalid)?
        }
        (Ptc::JavaScript, _) => {
            ToolInputContract::structured(presentation::javascript_exec_schema())
                .map_err(invalid)?
        }
        (Ptc::Codex, _) => {
            ToolInputContract::Utf8(Utf8TextContractV1::new(CODEX_EXEC_MAX_BYTES).map_err(invalid)?)
        }
    };
    let wait_input = ToolInputContract::structured(match ptc {
        Ptc::JavaScript => presentation::javascript_wait_schema(),
        Ptc::Python => presentation::python_wait_schema(),
        Ptc::Codex => presentation::codex_wait_schema(),
    })
    .map_err(invalid)?;
    let language = ptc.language();
    [(exec, exec_input, false), (wait, wait_input, true)]
        .into_iter()
        .map(|(name, input, wait)| {
            let namespace = format!("{id_prefix}.v1");
            let definition = ToolDefinition::new(
                ToolName::new(name).map_err(invalid)?,
                namespace.clone(),
                if wait {
                    format!("Wait on a cell {exec} started.")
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
                    ptc,
                    wait,
                    cells: cells.clone(),
                }),
            ))
        })
        .collect()
}

/// The pack that presents `ptc`'s registrations to the model with their
/// full descriptions over `catalog`, the cells' nested tools in order;
/// `custom` as the registrations took it.
#[must_use]
pub fn ptc_pack(ptc: Ptc, custom: bool, catalog: Vec<CatalogTool>) -> Arc<dyn ToolPack> {
    Arc::new(PtcPack {
        ptc,
        custom,
        catalog,
    })
}

struct PtcPack {
    ptc: Ptc,
    custom: bool,
    catalog: Vec<CatalogTool>,
}

impl ToolPack for PtcPack {
    fn id(&self) -> &'static str {
        "plakous.code-mode.ptc.v1"
    }

    fn menu(&self, _presentation: CodingPresentation) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        let (exec, wait) = self.ptc.names();
        let structured = |name: &str, description: String, schema: Value| {
            Ok::<_, ToolRuntimeError>(
                MenuEntry::new(
                    name,
                    vec![MenuBinding::by_effect(
                        ToolName::new(name).map_err(invalid)?,
                    )],
                    MenuShape::Structured {
                        description: Arc::from(description),
                        schema,
                    },
                    ToolProjectionLoweringV2::CanonicalPassthrough,
                )
                .with_raising(ToolProjectionRaisingV2::ModelContentIdentityV1),
            )
        };
        let exec_entry = match (self.ptc, self.custom) {
            (Ptc::JavaScript, _) => structured(
                exec,
                presentation::javascript_exec_description(&self.catalog),
                presentation::javascript_exec_schema(),
            )?,
            (Ptc::Python, true) => MenuEntry::new(
                exec,
                vec![MenuBinding::by_effect(
                    ToolName::new(exec).map_err(invalid)?,
                )],
                MenuShape::CustomUtf8 {
                    description: Arc::from(presentation::python_custom_exec_description(
                        &self.catalog,
                    )),
                    input: Utf8TextContractV1::new(PYTHON_SOURCE_BYTES).map_err(invalid)?,
                    format: ProjectedCustomToolFormatV2::lark(PYTHON_CUSTOM_EXEC_GRAMMAR)
                        .map_err(invalid)?,
                },
                ToolProjectionLoweringV2::CanonicalPassthrough,
            )
            .with_raising(ToolProjectionRaisingV2::ModelContentIdentityV1),
            (Ptc::Python, false) => structured(
                exec,
                presentation::python_exec_description(&self.catalog),
                presentation::python_exec_schema(),
            )?,
            (Ptc::Codex, _) => {
                let names = self.catalog.iter().map(|tool| tool.name.as_str());
                let wording = if names.eq(CODEX_EXACT_CATALOG) {
                    CodexCatalog::Exact
                } else {
                    CodexCatalog::Minimal
                };
                MenuEntry::new(
                    exec,
                    vec![MenuBinding::by_effect(
                        ToolName::new(exec).map_err(invalid)?,
                    )],
                    MenuShape::CustomUtf8 {
                        description: Arc::from(presentation::codex_exec_description(
                            &self.catalog,
                            wording,
                        )),
                        input: Utf8TextContractV1::new(CODEX_EXEC_MAX_BYTES).map_err(invalid)?,
                        format: ProjectedCustomToolFormatV2::lark(CODEX_EXEC_GRAMMAR)
                            .map_err(invalid)?,
                    },
                    ToolProjectionLoweringV2::CanonicalPassthrough,
                )
                .with_raising(ToolProjectionRaisingV2::ModelContentIdentityV1)
            }
        };
        let wait_entry = match self.ptc {
            Ptc::JavaScript => structured(
                wait,
                JAVASCRIPT_WAIT_DESCRIPTION.to_owned(),
                presentation::javascript_wait_schema(),
            )?,
            Ptc::Python => structured(
                wait,
                PYTHON_WAIT_DESCRIPTION.to_owned(),
                presentation::python_wait_schema(),
            )?,
            Ptc::Codex => structured(
                wait,
                CODEX_WAIT_DESCRIPTION.to_owned(),
                presentation::codex_wait_schema(),
            )?,
        };
        Ok(vec![exec_entry, wait_entry])
    }

    fn pins(&self) -> &'static [PromptPin] {
        // The text is pinned by the presentation goldens.
        &[]
    }
}

/// Whether `custom` applies: `exec_py` on the Codex vocabulary takes raw
/// source under a grammar, as the pack presents it.
#[must_use]
pub fn ptc_custom(ptc: Ptc, presentation: CodingPresentation) -> bool {
    ptc == Ptc::Python && presentation == CodingPresentation::Codex
}

struct Executor {
    ptc: Ptc,
    wait: bool,
    cells: PtcCells,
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
                if self.ptc == Ptc::Codex {
                    window = window.min(u64::from(MAX_WAIT_MS));
                }
                session
                    .wait(
                        cell,
                        Some(Duration::from_millis(window)),
                        terminate,
                        &context,
                    )
                    .await
            } else {
                let raw = match &**input {
                    Value::String(source) => source.as_str(),
                    _ => input
                        .get(match self.ptc {
                            Ptc::JavaScript => "source",
                            Ptc::Python => "code",
                            Ptc::Codex => "",
                        })
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                };
                // Codex `exec` source may open with its pragma line, which
                // sets the yield window and the output budget.
                let parsed;
                let source = if self.ptc == Ptc::Codex {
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
                        self.ptc.language(),
                        source,
                        Some(Duration::from_millis(window)),
                        &context,
                    )
                    .await
            };
            let wall = elapsed(started, context.now());
            match self.ptc {
                Ptc::JavaScript | Ptc::Codex => javascript_result(
                    observed,
                    wall,
                    usize::try_from(budget.unwrap_or(DEFAULT_OUTPUT_TOKENS)).unwrap_or(usize::MAX),
                ),
                Ptc::Python => {
                    let budget = number("max_output_bytes").unwrap_or(PYTHON_MAX_OUTPUT_BYTES);
                    python_result(observed, usize::try_from(budget).unwrap_or(usize::MAX))
                }
            }
        })
    }
}

/// The text a cell lost between observations ends with.
const LOST: &str =
    "the host running the cell stopped while it was computing, so nothing of it was kept";

/// The product JavaScript result grammar: a status, the wall time, then the
/// output items after the token budget, with a host error appended.
fn javascript_result(
    observed: Result<Observation, CellSessionError>,
    wall: Duration,
    max_tokens: usize,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let (status, output, error) = match observed {
        Ok(observation) => {
            let (status, error) = match observation.state {
                CellState::Running => (
                    format!("Script running with cell ID {}", observation.cell),
                    None,
                ),
                CellState::Done(completion) => match completion.error {
                    Some(error) => ("Script failed".to_owned(), Some(error)),
                    None => ("Script completed".to_owned(), None),
                },
                CellState::Terminated => ("Script terminated".to_owned(), None),
                CellState::Lost => ("Script failed".to_owned(), Some(LOST.to_owned())),
            };
            (status, observation.output, error)
        }
        Err(CellSessionError::Failed(error)) => {
            ("Script failed".to_owned(), Vec::new(), Some(error))
        }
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
    // Images are kept whole. When they and the text would pass the agent
    // runtime's bound on one tool result, the text gets fewer tokens,
    // first as much as the images leave room for, then half as many, until
    // the result fits.
    let mut budget = max_tokens;
    loop {
        let (mut parts, text) = result_parts(head.clone(), items.clone(), budget)?;
        if parts.is_empty() {
            return cell_result(text, failed);
        }
        if !text.is_empty() {
            parts.push(text_part(text)?);
        }
        let outcome = if failed {
            ToolOutcome::failure(parts)
        } else {
            ToolOutcome::success(parts)
        };
        match outcome {
            Err(error) if error.kind() == ToolRuntimeErrorKind::ResourceLimit && budget > 0 => {
                let images = items
                    .iter()
                    .map(|item| match item {
                        ContentItem::InputImage { image_url, .. } => {
                            image_url.len() as u64 + super::IMAGE_PART_ENVELOPE
                        }
                        _ => 0,
                    })
                    .sum::<u64>();
                let room = super::MAX_CELL_IMAGE_BYTES.saturating_sub(images);
                // Four bytes a token, and room for JSON escapes.
                let fits = usize::try_from(room / 8).unwrap_or(usize::MAX);
                budget = (budget / 2).min(fits);
            }
            outcome => return outcome,
        }
    }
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
    let (status, output, value, error) = match observed {
        Ok(observation) => {
            let (status, value, error) = match observation.state {
                CellState::Running => (
                    format!("Python cell running with cell ID {}", observation.cell),
                    None,
                    None,
                ),
                CellState::Done(completion) => match completion.error {
                    Some(error) => ("Python cell failed".to_owned(), None, Some(error)),
                    // As a REPL shows it: a `None` result is not echoed.
                    None => (
                        "Python cell completed".to_owned(),
                        completion.value.filter(|value| value != "None"),
                        None,
                    ),
                },
                CellState::Terminated => ("Python interpreter reset".to_owned(), None, None),
                CellState::Lost => ("Python cell failed".to_owned(), None, Some(LOST.to_owned())),
            };
            (status, observation.output, value, error)
        }
        Err(CellSessionError::Failed(error)) => (
            "Python cell failed".to_owned(),
            Vec::new(),
            None,
            Some(error),
        ),
        Err(error) => return ToolOutcome::failure_text(error.to_string()),
    };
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
                image_bytes += url.len() as u64 + super::IMAGE_PART_ENVELOPE;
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
    // Images are kept whole. When they and the text would pass the agent
    // runtime's bound on one tool result, the text gets fewer bytes, first
    // as many as the images leave room for, then half as many, until the
    // result fits.
    let mut budget = max_bytes;
    loop {
        let mut runs = runs.clone();
        cut_runs(&mut runs, budget);
        runs[0].insert_str(0, &format!("{status}\n"));
        if images.is_empty() {
            return cell_result(runs.remove(0), failed);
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
        let outcome = if failed {
            ToolOutcome::failure(parts)
        } else {
            ToolOutcome::success(parts)
        };
        match outcome {
            Err(error) if error.kind() == ToolRuntimeErrorKind::ResourceLimit && budget > 0 => {
                let room = super::MAX_CELL_IMAGE_BYTES.saturating_sub(image_bytes);
                // Room for JSON escapes.
                let fits = usize::try_from(room / 2).unwrap_or(usize::MAX);
                budget = (budget / 2).min(fits);
            }
            outcome => return outcome,
        }
    }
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
