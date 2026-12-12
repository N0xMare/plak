//! The harness PTC compositions over one [`CellSession`]: `exec_js` and
//! `wait_js`, or `exec_py` and `wait_py`, with the model-visible text of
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
    ProjectedCustomToolFormatV2, Timestamp, ToolConcurrency, ToolDefinition, ToolEffect,
    ToolInputContract, ToolName, ToolOutputContract, Utf8TextContractV1,
};
use plakous_tools::{
    CodingPresentation, MenuBinding, MenuEntry, MenuShape, PromptPin, RegisteredToolId,
    ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId, ToolFuture,
    ToolInvocation, ToolOutcome, ToolPack, ToolProjectionLoweringV2, ToolProjectionRaisingV2,
    ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
};
use serde_json::Value;

use super::presentation::{
    self, CatalogTool, ContentItem, DEFAULT_OUTPUT_TOKENS, DEFAULT_YIELD_MS,
    JAVASCRIPT_WAIT_DESCRIPTION, PYTHON_CUSTOM_EXEC_GRAMMAR, PYTHON_MAX_OUTPUT_BYTES,
    PYTHON_SOURCE_BYTES, PYTHON_WAIT_DESCRIPTION,
};
use super::{
    CellSession, CellSessionError, CellState, Language, Observation, OutputItem, PythonBootstrap,
};

/// One harness PTC composition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ptc {
    /// `exec_js`/`wait_js`, nested tools on the global `tools` object.
    JavaScript,
    /// `exec_py`/`wait_py`, nested tools as injected async functions. On the
    /// Codex vocabulary `exec_py` takes raw Python source under a grammar.
    Python,
}

impl Ptc {
    const fn language(self) -> Language {
        match self {
            Self::JavaScript => Language::JavaScript,
            Self::Python => Language::Python,
        }
    }

    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::JavaScript => ("exec_js", "wait_js"),
            Self::Python => ("exec_py", "wait_py"),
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
            Self::JavaScript => Ok(None),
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
/// `<id_prefix>.<name>.v1`. `custom` takes `exec_py`'s source as raw UTF-8.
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
    };
    let wait_input = ToolInputContract::structured(match ptc {
        Ptc::JavaScript => presentation::javascript_wait_schema(),
        Ptc::Python => presentation::python_wait_schema(),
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
            let window = Duration::from_millis(number("yield_time_ms").unwrap_or(DEFAULT_YIELD_MS));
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
                session.wait(cell, Some(window), terminate, &context).await
            } else {
                let source = match &**input {
                    Value::String(source) => source.as_str(),
                    _ => input
                        .get(match self.ptc {
                            Ptc::JavaScript => "source",
                            Ptc::Python => "code",
                        })
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                };
                session
                    .exec(self.ptc.language(), source, Some(window), &context)
                    .await
            };
            let wall = elapsed(started, context.now());
            match self.ptc {
                Ptc::JavaScript => {
                    let budget = number(if self.wait {
                        "max_tokens"
                    } else {
                        "max_output_tokens"
                    })
                    .unwrap_or(DEFAULT_OUTPUT_TOKENS);
                    javascript_result(
                        observed,
                        wall,
                        usize::try_from(budget).unwrap_or(usize::MAX),
                    )
                }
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
            OutputItem::Text { text } | OutputItem::Notify { text } => {
                ContentItem::InputText { text }
            }
            OutputItem::Image { .. } => ContentItem::InputText {
                text: "[image omitted]".to_owned(),
            },
            OutputItem::Audio { .. } => ContentItem::InputText {
                text: "[audio omitted]".to_owned(),
            },
        })
        .collect::<Vec<_>>();
    if let Some(error) = error {
        items.push(ContentItem::InputText {
            text: format!("Script error:\n{error}"),
        });
    }
    let seconds = (wall.as_secs_f64() * 10.0).round() / 10.0;
    let mut text = format!("{status}\nWall time {seconds:.1} seconds\nOutput:\n");
    // Each item was its own result part in 0.0.5; one text separates them.
    let header = text.len();
    for item in presentation::truncate_content_items(items, max_tokens) {
        if let ContentItem::InputText { text: part } = item {
            if text.len() > header && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&part);
        }
    }
    if failed {
        ToolOutcome::failure_text(text)
    } else {
        ToolOutcome::success_text(text)
    }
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
    let mut body = String::new();
    for item in output {
        match item {
            OutputItem::Text { text } | OutputItem::Notify { text } => body.push_str(&text),
            OutputItem::Image { .. } => body.push_str("[image omitted]\n"),
            OutputItem::Audio { .. } => body.push_str("[audio omitted]\n"),
        }
    }
    for line in value.into_iter().chain(error) {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        let _ = writeln!(body, "{line}");
    }
    if body.len() > max_bytes {
        let mut cut = max_bytes;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
        let _ = write!(body, "\n[output truncated at {max_bytes} bytes]");
    }
    let text = format!("{status}\n{body}");
    if failed {
        ToolOutcome::failure_text(text)
    } else {
        ToolOutcome::success_text(text)
    }
}
