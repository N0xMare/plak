//! The live `GET /v1/models` list classified against the reviewed rows.
//!
//! A live window, threshold or effort only narrows a reviewed row: one above
//! the table makes the id `NeedsReview`, a lower one is adopted. xAI
//! publishes no output limit, so the output bound is reserved out of the
//! shared context ([`crate::registry::models::ModelRow::max_tokens`]).

use plakous_model::ReasoningEffort;
use serde_json::Value;

use super::model::{XaiPlatformKeySource, bearer, xai_api_key_generation};
use super::{MODELS_PATH, ORIGIN};
use crate::dispatch::Client;
use crate::registry::catalog;
use crate::registry::models::{ModelRow, ModelTable, XaiApiRow, bundled};
use crate::transport::{HeaderMap, Origin};

const USABLE_PROFILES: &[&str] = &["grok-4.3", "grok-4.5", "grok-4.6", "grok-4.7"];
const NOT_CODING_MARKERS: &[&str] = &["imagine", "image", "video", "tts", "embed", "audio", "flux"];
const EFFORT_LADDER: &[(&str, ReasoningEffort)] = &[
    ("none", ReasoningEffort::None),
    ("low", ReasoningEffort::Low),
    ("medium", ReasoningEffort::Medium),
    ("high", ReasoningEffort::High),
    ("xhigh", ReasoningEffort::XHigh),
];

/// One `/v1/models` row as listed.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct XaiListedModel {
    /// Exact model id.
    pub id: String,
    /// Creation time, Unix seconds.
    pub created: u64,
    /// The listed shared context window.
    pub context_length: Option<u64>,
    /// The listed long-context price threshold.
    pub long_context_threshold: Option<u64>,
    /// The listed effort names.
    pub efforts: Vec<String>,
}

/// Whether Plak drives one listed model, and why not when it does not.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum XaiApiModelStatus {
    /// A reviewed platform profile with reviewed facts.
    Usable,
    /// Listed, but no reviewed profile admits it.
    NeedsReview(String),
    /// Listed, but not a text and tool coding model.
    NotCodingModel(String),
}

/// One listed xAI API model with the facts it would run under.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XaiApiModel {
    id: String,
    status: XaiApiModelStatus,
    efforts: Vec<ReasoningEffort>,
    context_length: u64,
    price_threshold_input_tokens: Option<u64>,
    max_tokens: u32,
}

impl XaiApiModel {
    catalog::model_accessors!(XaiApiModelStatus);

    /// The shared context window.
    #[must_use]
    pub const fn context_length(&self) -> u64 {
        self.context_length
    }

    /// The context less the output reserve.
    #[must_use]
    pub fn max_input_tokens(&self) -> u64 {
        self.context_length
            .saturating_sub(u64::from(self.max_tokens))
    }

    /// The full input window, capped at the long-context price threshold.
    #[must_use]
    pub fn working_window(&self) -> u64 {
        let full = self.max_input_tokens();
        match self.price_threshold_input_tokens {
            Some(threshold) if threshold < full => threshold,
            _ => full,
        }
    }

    /// Canonical facts that bind a session.
    #[must_use]
    pub fn facts_digest(&self) -> String {
        catalog::facts_digest(
            b"xai.api-model-facts.v2",
            &self.id,
            None,
            &self.efforts,
            self.max_tokens,
        )
    }
}

fn usable_row(model: &str) -> Option<&'static XaiApiRow> {
    if !USABLE_PROFILES.contains(&model) {
        return None;
    }
    match bundled().ok()?.row(ModelTable::XaiApi, model)? {
        ModelRow::XaiApi(row) => Some(row),
        _ => None,
    }
}

fn output_reserve(context_length: u64) -> u32 {
    u32::try_from((context_length / 2).min(u64::from(super::XAI_PLATFORM_MAX_OUTPUT_TOKENS)))
        .unwrap_or(0)
}

pub(super) fn effort_admitted(model: &str, effort: ReasoningEffort) -> bool {
    usable_row(model).is_some_and(|row| row.efforts.contains(&effort))
}

pub(super) fn capacity_admitted(model: &str, input: u64, output: u32) -> bool {
    usable_row(model).is_some_and(|row| {
        output <= output_reserve(row.context_length)
            && input
                .checked_add(u64::from(output))
                .is_some_and(|total| total <= row.context_length)
    })
}

fn xai_rows() -> Result<Vec<&'static XaiApiRow>, XaiApiModelError> {
    Ok(bundled()
        .map_err(|_| list_error("reviewed table is malformed"))?
        .rows(ModelTable::XaiApi)
        .filter_map(|row| match row {
            ModelRow::XaiApi(row) => Some(row),
            _ => None,
        })
        .collect())
}

fn effort_name(effort: ReasoningEffort) -> &'static str {
    EFFORT_LADDER
        .iter()
        .find(|(_, known)| *known == effort)
        .map_or("", |(name, _)| name)
}

/// The reviewed table as a listing, for a host with no live list.
///
/// # Errors
/// Returns an error when the bundled table is malformed.
pub fn xai_api_bundled_listing() -> Result<Vec<XaiListedModel>, XaiApiModelError> {
    Ok(xai_rows()?
        .into_iter()
        .map(|row| XaiListedModel {
            id: row.id.clone(),
            created: 0,
            context_length: Some(row.context_length),
            long_context_threshold: row.long_context_threshold,
            efforts: row
                .efforts
                .iter()
                .map(|effort| effort_name(*effort).to_owned())
                .collect(),
        })
        .collect())
}

/// Classifies each listed id against the reviewed table.
///
/// # Errors
/// Returns an error when the bundled table is malformed.
pub fn xai_api_models(listed: &[XaiListedModel]) -> Result<Vec<XaiApiModel>, XaiApiModelError> {
    let rows = xai_rows()?;
    Ok(listed
        .iter()
        .map(|model| classify(model, rows.iter().copied().find(|row| row.id == model.id)))
        .collect())
}

/// The same id checks a fetched page uses, for cached rows.
///
/// # Errors
/// Refuses a repeated id or a list over the row bound.
pub fn accept_xai_listed_models(
    models: &[XaiListedModel],
) -> Result<Vec<XaiListedModel>, XaiApiModelError> {
    catalog::accept_tokens(models, |row| &row.id).map_err(list_error)
}

fn parse_page(body: &[u8]) -> Result<Vec<XaiListedModel>, XaiApiModelError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| list_error("is not JSON"))?;
    let object = value
        .as_object()
        .ok_or_else(|| list_error("is not an object"))?;
    if object.get("has_more").and_then(Value::as_bool) == Some(true)
        || ["next_cursor", "next_page", "after"].iter().any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|cursor| !cursor.is_empty())
        })
    {
        return Err(list_error("has another page"));
    }
    let ((Some(data), None) | (None, Some(data))) = (object.get("data"), object.get("models"))
    else {
        return Err(list_error("has no single model array"));
    };
    let rows = data
        .as_array()
        .ok_or_else(|| list_error("has no single model array"))?;
    if rows.len() > catalog::MAX_MODELS {
        return Err(list_error("exceeds the row bound"));
    }
    let listed = rows.iter().map(parse_row).collect::<Result<Vec<_>, _>>()?;
    accept_xai_listed_models(&listed)
}

fn parse_row(row: &Value) -> Result<XaiListedModel, XaiApiModelError> {
    let object = row
        .as_object()
        .ok_or_else(|| list_error("has a row that is not an object"))?;
    if object
        .get("lifecycle")
        .is_some_and(|lifecycle| lifecycle.as_str() != Some("active"))
    {
        return Err(list_error("has an unknown lifecycle"));
    }
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| list_error("has a row without an id"))?;
    let created = object
        .get("created")
        .and_then(Value::as_u64)
        .ok_or_else(|| list_error("has an unparseable timestamp"))?;
    let limit = |key: &str| match object.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| list_error("has an unparseable limit")),
    };
    let efforts = match object.get("capabilities") {
        None => Vec::new(),
        Some(capabilities) => match capabilities
            .as_object()
            .ok_or_else(|| list_error("has unparseable capabilities"))?
            .get("reasoning_effort")
        {
            None => Vec::new(),
            Some(Value::Array(names)) => names
                .iter()
                .map(|name| {
                    name.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| list_error("has an unparseable effort"))
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(list_error("has an unparseable effort")),
        },
    };
    Ok(XaiListedModel {
        id: id.to_owned(),
        created,
        context_length: limit("context_length")?,
        long_context_threshold: limit("long_context_threshold")?,
        efforts,
    })
}

/// Lists the models the key's account is served, one page.
///
/// # Errors
/// Returns an error naming the reason and no credential.
pub async fn list_xai_api_models(
    source: &XaiPlatformKeySource,
    #[cfg(not(target_arch = "wasm32"))] observer: Option<
        std::sync::Arc<dyn crate::transport::ExchangeObserver>,
    >,
    transport: &crate::transport::RouteTransport,
) -> Result<Vec<XaiListedModel>, XaiApiModelError> {
    let client = catalog::client(
        transport,
        #[cfg(not(target_arch = "wasm32"))]
        observer,
    )
    .map_err(list_error)?;
    list_xai_api_models_over(source, &client).await
}

/// [`list_xai_api_models`] over `client`, whose request still names the
/// Platform origin: a relayed client, or a repository test's client dialing
/// a loopback fixture in the origin's place.
///
/// # Errors
/// As [`list_xai_api_models`].
#[doc(hidden)]
pub async fn list_xai_api_models_over(
    source: &XaiPlatformKeySource,
    client: &Client,
) -> Result<Vec<XaiListedModel>, XaiApiModelError> {
    let origin = Origin::parse(ORIGIN).map_err(|_| list_error("origin is invalid"))?;
    let unavailable = || list_error("credential is unavailable");
    source.prepare().await.map_err(|_| unavailable())?;
    let grant = xai_api_key_generation(source).map_err(|_| unavailable())?;
    let field = bearer(source, &grant).map_err(|_| unavailable())?;
    let authorization = crate::transport::sensitive_header_value(field.into_header_bytes())
        .map_err(|_| unavailable())?;
    let mut headers = HeaderMap::new();
    headers.insert("authorization", authorization);
    let get = catalog::Get {
        pins: super::UPSTREAM_PINS,
        origin: ORIGIN,
        path: MODELS_PATH,
    };
    let budget = catalog::budget().map_err(|_| list_error("deadline is invalid"))?;
    let body = get
        .send(client, &origin, headers, budget, false)
        .await
        .map_err(|cause| list_error(&cause.to_string()))?;
    parse_page(&body)
}

/// Non-secret 16-hex-digit fingerprint of the key the route would send.
///
/// # Errors
/// Returns an error when the credential cannot be resolved.
pub fn xai_api_key_fingerprint(source: &XaiPlatformKeySource) -> Result<String, XaiApiModelError> {
    Ok(xai_api_key_generation(source)
        .map_err(|_| list_error("credential is unavailable"))?
        .listing_fingerprint())
}

/// The reviewed xAI API model-list probe.
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
#[must_use]
pub fn models_probe() -> crate::auth::custody::ProbeRead {
    crate::auth::custody::ProbeRead::new(ORIGIN, MODELS_PATH, catalog::json_headers())
}

fn classify(listed: &XaiListedModel, reviewed: Option<&XaiApiRow>) -> XaiApiModel {
    use XaiApiModelStatus::{NeedsReview, NotCodingModel, Usable};
    let id = listed.id.as_str();
    let review = |reason: &str| NeedsReview(reason.to_owned());
    let status = if catalog::has_marker(id, NOT_CODING_MARKERS) {
        NotCodingModel("image, video, speech or embedding model".to_owned())
    } else if reviewed.is_some_and(|row| live_exceeds(listed, row)) {
        review(
            "the live list publishes a higher window, threshold or effort than the reviewed table",
        )
    } else if catalog::has_marker(id, &["non-reasoning", "multi-agent"]) {
        review("a non-reasoning or multi-agent variant is not the platform profile")
    } else if id.starts_with("grok-build") {
        review("grok-build publishes no reasoning effort")
    } else if USABLE_PROFILES.contains(&id) {
        match reviewed {
            None => review("not in this build's reviewed xAI model table"),
            Some(row) if narrowed_efforts(listed, row).is_empty() => {
                review("publishes no reasoning effort")
            }
            Some(_) => Usable,
        }
    } else if reviewed.is_none() {
        review("not in this build's reviewed xAI model table")
    } else {
        review("this Responses model has no reviewed xAI platform profile")
    };
    row_from(listed, status, reviewed)
}

fn live_exceeds(listed: &XaiListedModel, reviewed: &XaiApiRow) -> bool {
    listed
        .context_length
        .is_some_and(|live| live > reviewed.context_length)
        || listed.long_context_threshold.is_some_and(|live| {
            reviewed
                .long_context_threshold
                .is_none_or(|reviewed| live > reviewed)
        })
        || listed
            .efforts
            .iter()
            .any(|name| effort_from(name).is_none_or(|effort| !reviewed.efforts.contains(&effort)))
}

/// The facts one listed id runs under: the reviewed row narrowed by the live
/// row (the smaller context and threshold, the live efforts that are also
/// reviewed). Only a usable id carries efforts.
fn row_from(
    listed: &XaiListedModel,
    status: XaiApiModelStatus,
    reviewed: Option<&XaiApiRow>,
) -> XaiApiModel {
    let context_length = reviewed.map_or(0, |row| {
        listed
            .context_length
            .map_or(row.context_length, |live| live.min(row.context_length))
    });
    let price_threshold_input_tokens =
        reviewed
            .and_then(|row| row.long_context_threshold)
            .map(|threshold| {
                listed
                    .long_context_threshold
                    .map_or(threshold, |live| live.min(threshold))
            });
    let efforts = match (&status, reviewed) {
        (XaiApiModelStatus::Usable, Some(row)) => narrowed_efforts(listed, row),
        _ => Vec::new(),
    };
    XaiApiModel {
        id: listed.id.clone(),
        status,
        efforts,
        context_length,
        price_threshold_input_tokens,
        max_tokens: output_reserve(context_length),
    }
}

/// The reviewed ladder, cut to the live efforts when the live row publishes any.
fn narrowed_efforts(listed: &XaiListedModel, reviewed: &XaiApiRow) -> Vec<ReasoningEffort> {
    if listed.efforts.is_empty() {
        return reviewed.efforts.clone();
    }
    // live_exceeds already refused any name outside the reviewed ladder.
    EFFORT_LADDER
        .iter()
        .filter(|(name, _)| listed.efforts.iter().any(|listed| listed == name))
        .map(|(_, effort)| *effort)
        .collect()
}

fn effort_from(name: &str) -> Option<ReasoningEffort> {
    EFFORT_LADDER
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, effort)| *effort)
}

fn list_error(reason: &str) -> XaiApiModelError {
    XaiApiModelError(format!("xAI model list {reason}"))
}

/// Listing or table failure. The message names the reason and no credential.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct XaiApiModelError(String);
