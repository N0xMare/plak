//! The reviewed model table: one [`ModelRow`] per model a route may drive.
//!
//! The table is bundled (`models.json`) and checked in by a reviewer. A
//! provider's live list attests only that a model exists for a credential:
//! [`merge`] pairs each listed id with its reviewed row unchanged and never
//! takes a window, output limit, effort, pricing threshold or capability
//! from the live list. A listed id without a row is [`Listed::Unreviewed`].

use std::collections::BTreeMap;
use std::sync::OnceLock;

use plakous_model::ReasoningEffort;
use serde::{Deserialize, Deserializer};

const BUNDLED: &str = include_str!("models.json");
const MAX_ID_BYTES: usize = 128;
/// Effort names in ladder order; each table admits a prefix-free subset.
const LADDER: [(&str, ReasoningEffort); 6] = [
    ("none", ReasoningEffort::None),
    ("low", ReasoningEffort::Low),
    ("medium", ReasoningEffort::Medium),
    ("high", ReasoningEffort::High),
    ("xhigh", ReasoningEffort::XHigh),
    ("max", ReasoningEffort::Max),
];

/// Which reviewed table a row belongs to: one per API route and per
/// subscription route with bundled rows. Codex rows come only from its
/// authenticated catalog.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ModelTable {
    /// The Anthropic API (`/v1/models` on `api.anthropic.com`).
    #[serde(rename = "anthropic_api")]
    AnthropicApi,
    /// The `OpenAI` API (`/v1/models` on `api.openai.com`).
    #[serde(rename = "openai_api")]
    OpenAiApi,
    /// The xAI API (`/v1/models` on `api.x.ai`).
    #[serde(rename = "xai_api")]
    XaiApi,
    #[serde(rename = "claude_oauth")]
    ClaudeOAuth,
    #[serde(rename = "supergrok")]
    SuperGrok,
}

/// A provider-hosted tool a reviewed row records support for (`hosted_ptc`
/// is hosted programmatic tool calling).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum HostedFeature {
    Compaction,
    HostedPtc,
    ToolSearch,
    WebSearch,
    WebFetch,
    CodeExecution,
}

/// A published model lifecycle; `deprecated` rows carry a retirement.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Active,
    Deprecated,
    Retired,
}

/// An Anthropic API row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AnthropicApiRow {
    pub id: String,
    pub max_input_tokens: u64,
    pub max_tokens: u32,
    #[serde(deserialize_with = "efforts")]
    pub efforts: Vec<ReasoningEffort>,
    pub adaptive_thinking: bool,
    pub price_threshold_input_tokens: Option<u64>,
    pub lifecycle: Lifecycle,
    pub deprecated_at: Option<String>,
    pub retires_at: Option<String>,
    pub hosted_features: Vec<HostedFeature>,
}

/// An `OpenAI` API row. A row with `responses: false` is listed so the id is
/// known, not driven.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OpenAiApiRow {
    pub id: String,
    pub max_input_tokens: u64,
    pub max_tokens: u32,
    #[serde(deserialize_with = "efforts")]
    pub efforts: Vec<ReasoningEffort>,
    pub price_threshold_input_tokens: Option<u64>,
    /// The Codex catalog's per-model window, a working-window fallback.
    pub codex_context_window: Option<u64>,
    pub responses: bool,
    pub hosted_features: Vec<HostedFeature>,
}

/// An xAI API row. Input and output share `context_length`; the table's
/// `output_rule` says how the output bound is reserved from it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct XaiApiRow {
    pub id: String,
    pub context_length: u64,
    pub long_context_threshold: Option<u64>,
    #[serde(deserialize_with = "efforts")]
    pub efforts: Vec<ReasoningEffort>,
}

/// A Claude OAuth enrollment.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClaudeOAuthRow {
    pub id: String,
    /// The model family the descriptor carries.
    pub family: String,
    pub max_input_tokens: u64,
    /// The output ceiling; not the request `max_tokens`.
    pub max_tokens: u32,
    /// Claude Code's request default, which caps `max_tokens` on the wire.
    pub request_max_tokens: u32,
    #[serde(deserialize_with = "efforts")]
    pub efforts: Vec<ReasoningEffort>,
    /// The exact captured `anthropic-beta` header, order included.
    pub anthropic_beta: String,
}

/// A `SuperGrok` enrollment. Its context window is always the authenticated
/// catalog's own value.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SuperGrokRow {
    pub id: String,
    #[serde(deserialize_with = "efforts")]
    pub efforts: Vec<ReasoningEffort>,
    /// The per-response output ceiling, reasoning included.
    pub max_tokens: u32,
    /// The compact trigger as a percent of the catalog window.
    pub auto_compact_percent: Option<u64>,
    pub catalog_source_revision: String,
    pub capacity_evidence_id: String,
    pub reference_revision: String,
    /// Served ids the subscription reports for this model; never selectable.
    pub same_served_models: Vec<String>,
}

/// One reviewed model, with exactly its table's fields; see [`ModelTable`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(tag = "table")]
pub enum ModelRow {
    #[serde(rename = "anthropic_api")]
    AnthropicApi(AnthropicApiRow),
    #[serde(rename = "openai_api")]
    OpenAiApi(OpenAiApiRow),
    #[serde(rename = "xai_api")]
    XaiApi(XaiApiRow),
    #[serde(rename = "claude_oauth")]
    ClaudeOAuth(ClaudeOAuthRow),
    #[serde(rename = "supergrok")]
    SuperGrok(SuperGrokRow),
}

/// xAI's create-response output ceiling; the reserve is also at most half
/// the shared context (the table's `output_rule`).
const XAI_MAX_OUTPUT_TOKENS: u64 = 128_000;

impl ModelRow {
    /// The table the row belongs to.
    #[must_use]
    pub const fn table(&self) -> ModelTable {
        match self {
            Self::AnthropicApi(_) => ModelTable::AnthropicApi,
            Self::OpenAiApi(_) => ModelTable::OpenAiApi,
            Self::XaiApi(_) => ModelTable::XaiApi,
            Self::ClaudeOAuth(_) => ModelTable::ClaudeOAuth,
            Self::SuperGrok(_) => ModelTable::SuperGrok,
        }
    }

    /// The exact model id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::AnthropicApi(row) => &row.id,
            Self::OpenAiApi(row) => &row.id,
            Self::XaiApi(row) => &row.id,
            Self::ClaudeOAuth(row) => &row.id,
            Self::SuperGrok(row) => &row.id,
        }
    }

    /// Reviewed efforts in table order.
    #[must_use]
    pub fn efforts(&self) -> &[ReasoningEffort] {
        match self {
            Self::AnthropicApi(row) => &row.efforts,
            Self::OpenAiApi(row) => &row.efforts,
            Self::XaiApi(row) => &row.efforts,
            Self::ClaudeOAuth(row) => &row.efforts,
            Self::SuperGrok(row) => &row.efforts,
        }
    }

    /// The output bound: the reviewed limit, or for xAI the reserve taken
    /// out of the shared context.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        match self {
            Self::AnthropicApi(row) => row.max_tokens,
            Self::OpenAiApi(row) => row.max_tokens,
            Self::XaiApi(row) => xai_output_reserve(row.context_length),
            Self::ClaudeOAuth(row) => row.max_tokens,
            Self::SuperGrok(row) => row.max_tokens,
        }
    }

    /// The full input window; `None` when only the authenticated catalog
    /// knows it (`SuperGrok`).
    #[must_use]
    pub fn max_input_tokens(&self) -> Option<u64> {
        match self {
            Self::AnthropicApi(row) => Some(row.max_input_tokens),
            Self::OpenAiApi(row) => Some(row.max_input_tokens),
            Self::XaiApi(row) => Some(
                row.context_length
                    .saturating_sub(u64::from(xai_output_reserve(row.context_length))),
            ),
            Self::ClaudeOAuth(row) => Some(row.max_input_tokens),
            Self::SuperGrok(_) => None,
        }
    }

    /// The working-window cap. `OpenAI` falls back to the Codex window when
    /// no price threshold is reviewed and that window is below the input.
    #[must_use]
    pub fn price_threshold_input_tokens(&self) -> Option<u64> {
        match self {
            Self::AnthropicApi(row) => row.price_threshold_input_tokens,
            Self::OpenAiApi(row) => row.price_threshold_input_tokens.or_else(|| {
                row.codex_context_window
                    .filter(|window| row.max_input_tokens > 0 && *window < row.max_input_tokens)
            }),
            Self::XaiApi(row) => row.long_context_threshold,
            Self::ClaudeOAuth(_) | Self::SuperGrok(_) => None,
        }
    }
}

fn xai_output_reserve(context_length: u64) -> u32 {
    u32::try_from((context_length / 2).min(XAI_MAX_OUTPUT_TOKENS)).unwrap_or(0)
}

/// What a reviewer checked for one table: revision, date and sources.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TableReview {
    pub revision: String,
    pub reviewed_at: String,
    pub sources: Vec<String>,
    /// How the output bound derives from the window, when the provider
    /// publishes none.
    pub output_rule: Option<String>,
}

/// The whole bundled table.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelTables {
    /// The merged table's revision.
    pub revision: String,
    /// Review facts per table.
    pub tables: BTreeMap<ModelTable, TableReview>,
    /// Every row, grouped by table in review order.
    pub models: Vec<ModelRow>,
}

/// One live-listed id after [`ModelTables::merge`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Listed<'a> {
    /// The reviewed row, unchanged by anything the live list said.
    Reviewed(&'a ModelRow),
    /// The provider serves it, but no reviewer has checked it.
    Unreviewed(&'a str),
}

impl ModelTables {
    /// The rows of `table`, in review order.
    pub fn rows(&self, table: ModelTable) -> impl Iterator<Item = &ModelRow> {
        self.models.iter().filter(move |row| row.table() == table)
    }

    /// The row of `table` with exactly `id`; aliases never match.
    #[must_use]
    pub fn row(&self, table: ModelTable, id: &str) -> Option<&ModelRow> {
        self.rows(table).find(|row| row.id() == id)
    }

    /// The live-list merge rule: the live list attests existence only. Each
    /// listed id, in list order, is its reviewed row unchanged or
    /// [`Listed::Unreviewed`]; a reviewed row the list omits is not offered.
    ///
    /// # Errors
    /// Refuses a list that repeats an id.
    pub fn merge<'a>(
        &'a self,
        table: ModelTable,
        listed: &'a [String],
    ) -> Result<Vec<Listed<'a>>, ModelTableError> {
        let mut merged = Vec::with_capacity(listed.len());
        for (index, id) in listed.iter().enumerate() {
            if listed[..index].contains(id) {
                return Err(ModelTableError("the live list repeats a model id"));
            }
            merged.push(
                self.row(table, id)
                    .map_or(Listed::Unreviewed(id), Listed::Reviewed),
            );
        }
        Ok(merged)
    }
}

/// The bundled table, parsed and checked once.
///
/// # Errors
/// Returns the check the bundled table failed.
pub fn bundled() -> Result<&'static ModelTables, ModelTableError> {
    static TABLES: OnceLock<Result<ModelTables, ModelTableError>> = OnceLock::new();
    TABLES
        .get_or_init(|| parse(BUNDLED))
        .as_ref()
        .map_err(Clone::clone)
}

/// Parses a table: every field typed, unknown fields, efforts and hosted
/// features refused, ids safe and unique per table, every table reviewed.
pub(crate) fn parse(text: &str) -> Result<ModelTables, ModelTableError> {
    let tables: ModelTables =
        serde_json::from_str(text).map_err(|_| ModelTableError("the model table is malformed"))?;
    for (index, row) in tables.models.iter().enumerate() {
        if !safe_id(row.id()) {
            return Err(ModelTableError("the model table has an unsafe id"));
        }
        if tables.models[..index]
            .iter()
            .any(|seen| seen.table() == row.table() && seen.id() == row.id())
        {
            return Err(ModelTableError("the model table repeats an id"));
        }
        if !tables.tables.contains_key(&row.table()) {
            return Err(ModelTableError("a model row's table has no review"));
        }
    }
    Ok(tables)
}

/// An ASCII model id of letters, digits and `-._:`.
pub(crate) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b':'))
}

fn efforts<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<ReasoningEffort>, D::Error> {
    let names = Vec::<String>::deserialize(deserializer)?;
    let mut efforts = Vec::with_capacity(names.len());
    for name in &names {
        let effort = LADDER
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, effort)| *effort)
            .ok_or_else(|| serde::de::Error::custom("unknown effort"))?;
        if efforts.contains(&effort) {
            return Err(serde::de::Error::custom("repeated effort"));
        }
        efforts.push(effort);
    }
    Ok(efforts)
}

/// The bundled table or a live list failed a check. Names no credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ModelTableError(&'static str);

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, reason = "unit tests")]
#[path = "models_tests.rs"]
mod tests;
