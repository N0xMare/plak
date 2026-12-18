//! Live `GET /v1/models` for the Anthropic and `OpenAI` API routes.
//!
//! Each listing reaches exactly one pinned URL with the credential fields that
//! pin names, under one 20-second budget, a 4 MiB body bound per page and a
//! row bound. It returns ids only: [`super::models::ModelTables::merge`]
//! pairs them with reviewed rows, so nothing the list says becomes a fact.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;

use crate::auth::custody::CredentialFields;
use crate::dispatch::Client;
use crate::dispatch::lookup::{self, LookupBudget, LookupError};
use crate::registry::models::{ModelTable, safe_id};
use crate::registry::pins::{PinQuery, UpstreamPin, pin, pinned_url};
use crate::transport::{HeaderMap, HeaderName, HeaderValue, Origin, StatusCode};

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_MODELS: usize = 2048;
const MAX_PAGES: usize = 8;
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// The models path on the API origins.
const MODELS_PATH: &str = "/v1/models";

/// How a provider pages its model list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Paging {
    /// One page; a cursor or `has_more` fails the list.
    Single,
    /// `limit=1000`, then `after_id=<last id>` while `has_more` (Anthropic).
    AfterId,
}

/// One provider's model-list endpoint.
#[derive(Clone, Copy, Debug)]
pub struct ModelsEndpoint {
    /// The reviewed table the ids merge into.
    pub table: ModelTable,
    /// The one URL shape the listing may reach, with its credential headers.
    pub pin: UpstreamPin,
    /// Non-secret request headers.
    pub headers: &'static [(&'static str, &'static str)],
    pub paging: Paging,
}

/// `GET https://api.anthropic.com/v1/models` with `x-api-key`.
pub const ANTHROPIC_MODELS: ModelsEndpoint = ModelsEndpoint {
    table: ModelTable::AnthropicApi,
    pin: pin(
        "https://api.anthropic.com",
        "GET",
        MODELS_PATH,
        PinQuery::Keys(&["limit", "after_id"]),
        &["x-api-key"],
    ),
    headers: &[("anthropic-version", "2023-06-01")],
    paging: Paging::AfterId,
};

/// `GET https://api.openai.com/v1/models` with a bearer key.
pub const OPENAI_MODELS: ModelsEndpoint = bearer(ModelTable::OpenAiApi, "https://api.openai.com");

const fn bearer(table: ModelTable, origin: &'static str) -> ModelsEndpoint {
    let key = &["authorization"];
    ModelsEndpoint {
        table,
        pin: pin(origin, "GET", MODELS_PATH, PinQuery::None, key),
        headers: &[],
        paging: Paging::Single,
    }
}

/// A catalog read failed. Names no credential, URL or upstream value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CatalogError {
    /// The request URL is not pinned for this credential; nothing was sent.
    #[error("the catalog request URL is not pinned for this credential")]
    OffPin,
    /// The credential fields are not exactly the pin's; nothing was sent.
    #[error("the credential fields do not match the catalog pin")]
    Credential,
    #[error("the catalog request could not be built")]
    Request,
    #[error(transparent)]
    Lookup(LookupError),
    #[error("the catalog answered HTTP {0}")]
    Status(u16),
    #[error("the catalog response {0}")]
    Invalid(&'static str),
    #[error("the model literal is invalid")]
    InvalidLiteral,
    #[error("the model is absent from the catalog")]
    AbsentModel,
    #[error("the model is ambiguous in the catalog")]
    AmbiguousModel,
}

/// Lists every model id `fields` can see at `endpoint`, in provider order.
/// No inference is dispatched and the dial origin is not a parameter.
///
/// # Errors
/// Refuses unsent on an off-pin URL or mismatched fields; otherwise returns
/// the transport, status or parse failure, and the caller keeps its cache or
/// the bundled table.
pub async fn list_models(
    endpoint: &ModelsEndpoint,
    client: &Client,
    fields: CredentialFields,
) -> Result<Vec<String>, CatalogError> {
    let dial = Origin::parse(endpoint.pin.origin).map_err(|_| CatalogError::Request)?;
    list_from(endpoint, client, &dial, fields).await
}

/// [`list_models`] dialing `dial` in the pinned origin's place: a test seam.
async fn list_from(
    endpoint: &ModelsEndpoint,
    client: &Client,
    dial: &Origin,
    fields: CredentialFields,
) -> Result<Vec<String>, CatalogError> {
    let credentials = credential_headers(endpoint.pin.credential_headers, fields)?;
    let budget = budget()?;
    let mut ids: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let path = match (endpoint.paging, &after) {
            (Paging::Single, _) => MODELS_PATH.to_owned(),
            (Paging::AfterId, None) => format!("{MODELS_PATH}?limit=1000"),
            (Paging::AfterId, Some(cursor)) => {
                format!("{MODELS_PATH}?limit=1000&after_id={cursor}")
            }
        };
        let mut headers = credentials.clone();
        for (name, value) in endpoint.headers {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        let request = Get {
            pins: std::slice::from_ref(&endpoint.pin),
            origin: endpoint.pin.origin,
            path: &path,
        };
        let body = request.send(client, dial, headers, budget, false).await?;
        let (page, next) = parse_page(endpoint.paging, &body)?;
        for id in page {
            if ids.contains(&id) {
                return Err(CatalogError::Invalid("repeats a model id"));
            }
            if ids.len() >= MAX_MODELS {
                return Err(CatalogError::Invalid("exceeds the row bound"));
            }
            ids.push(id);
        }
        match next {
            Some(cursor) => after = Some(cursor),
            None => return Ok(ids),
        }
    }
    Err(CatalogError::Invalid("exceeds the page bound"))
}

#[derive(Deserialize)]
struct ModelsPage {
    #[serde(alias = "models")]
    data: Vec<Row>,
    has_more: Option<bool>,
    last_id: Option<String>,
    next_cursor: Option<serde_json::Value>,
    next_page: Option<serde_json::Value>,
    after: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
}

/// One page's safe ids, in order, and the cursor of the next page. An id
/// that is not a safe token (a fine-tune) is skipped; no row can merge with
/// it anyway.
fn parse_page(paging: Paging, body: &[u8]) -> Result<(Vec<String>, Option<String>), CatalogError> {
    let page: ModelsPage =
        serde_json::from_slice(body).map_err(|_| CatalogError::Invalid("is not a model list"))?;
    if page.data.len() > MAX_MODELS {
        return Err(CatalogError::Invalid("exceeds the row bound"));
    }
    let last_row = page.data.last().map(|row| row.id.clone());
    let ids = page
        .data
        .into_iter()
        .map(|row| row.id)
        .filter(|id| safe_id(id))
        .collect();
    let cursor_field = [page.next_cursor, page.next_page, page.after]
        .into_iter()
        .flatten()
        .any(|value| !(value.is_null() || value.as_str() == Some("")));
    let more = page.has_more == Some(true) || cursor_field;
    let next = match (paging, more, page.last_id) {
        (_, false, _) => None,
        (Paging::AfterId, true, Some(cursor))
            if !cursor_field && safe_id(&cursor) && Some(&cursor) == last_row.as_ref() =>
        {
            Some(cursor)
        }
        (Paging::AfterId, true, _) => {
            return Err(CatalogError::Invalid(
                "has more pages without a safe cursor",
            ));
        }
        (Paging::Single, true, _) => return Err(CatalogError::Invalid("has another page")),
    };
    Ok((ids, next))
}

/// The one shared catalog deadline: every page and retry of an operation.
pub(crate) fn budget() -> Result<LookupBudget, CatalogError> {
    lookup::Instant::now()
        .checked_add(LIST_TIMEOUT)
        .map(LookupBudget::from_deadline)
        .ok_or(CatalogError::Request)
}

/// Sensitive headers for `fields`, which must name exactly `expected`, in order.
pub(super) fn credential_headers(
    expected: &[&str],
    fields: CredentialFields,
) -> Result<HeaderMap, CatalogError> {
    if !fields.names().eq(expected.iter().copied()) {
        return Err(CatalogError::Credential);
    }
    let mut headers = HeaderMap::new();
    for (name, field) in fields {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| CatalogError::Credential)?;
        let value = crate::transport::sensitive_header_value(field.into_header_bytes())
            .map_err(|_| CatalogError::Credential)?;
        headers.insert(name, value);
    }
    Ok(headers)
}

/// One catalog GET, named by its logical URL, which one of `pins` must admit.
pub(crate) struct Get<'a> {
    pub(crate) pins: &'a [UpstreamPin],
    pub(crate) origin: &'a str,
    pub(crate) path: &'a str,
}

impl Get<'_> {
    /// Sends after the URL matched a pin and `credentials` carry exactly the
    /// pin's header names; `json` also requires a JSON media type.
    pub(crate) async fn send(
        &self,
        client: &Client,
        dial: &Origin,
        mut headers: HeaderMap,
        budget: LookupBudget,
        json: bool,
    ) -> Result<Vec<u8>, CatalogError> {
        let url = format!("{}{}", self.origin.trim_end_matches('/'), self.path);
        let pin = pinned_url(self.pins, "GET", &url).map_err(|_| CatalogError::OffPin)?;
        let sensitive = headers.iter().filter(|(_, value)| value.is_sensitive());
        let names: BTreeSet<&str> = sensitive.map(|(name, _)| name.as_str()).collect();
        if names != pin.credential_headers.iter().copied().collect() {
            return Err(CatalogError::Credential);
        }
        headers.insert("accept", HeaderValue::from_static("application/json"));
        let request = crate::transport::Request::new(
            dial.clone(),
            crate::transport::Method::GET,
            self.path,
            headers,
            crate::transport::Bytes::new(),
            client.limits(),
        )
        .map_err(|_| CatalogError::Request)?;
        let reply = if json {
            lookup::get_json(client, request, budget, MAX_BODY_BYTES).await
        } else {
            lookup::get(client, request, budget, MAX_BODY_BYTES).await
        };
        let reply = reply.map_err(CatalogError::Lookup)?;
        if reply.status != StatusCode::OK {
            return Err(CatalogError::Status(reply.status.as_u16()));
        }
        if reply.body.is_empty() {
            return Err(CatalogError::Invalid("is empty"));
        }
        Ok(reply.body.to_vec())
    }
}

#[cfg(any(feature = "openai", feature = "xai"))]
pub(crate) fn accept_tokens<Row: Clone>(
    rows: &[Row],
    id: impl Fn(&Row) -> &str,
) -> Result<Vec<Row>, &'static str> {
    if rows.len() > MAX_MODELS {
        return Err("exceeds the row bound");
    }
    let mut seen = BTreeSet::new();
    rows.iter()
        .filter(|row| safe_id(id(row)))
        .map(|row| {
            if !seen.insert(id(row)) {
                return Err("repeats a model id");
            }
            Ok(row.clone())
        })
        .collect()
}

#[cfg(any(feature = "openai", feature = "xai"))]
pub(crate) fn has_marker(id: &str, markers: &[&str]) -> bool {
    let id = id.to_ascii_lowercase();
    markers.iter().any(|marker| id.contains(marker))
}

// Keep each provider's nominal model and status types at the public boundary.
#[cfg(any(feature = "openai", feature = "xai"))]
macro_rules! model_accessors {
    ($status:ty) => {
        /// Exact model id.
        #[must_use]
        pub fn id(&self) -> &str {
            &self.id
        }
        /// Admission status under the reviewed profile rules.
        #[must_use]
        pub const fn status(&self) -> &$status {
            &self.status
        }
        /// Published effort levels in reviewed ladder order.
        #[must_use]
        pub fn efforts(&self) -> &[plakous_model::ReasoningEffort] {
            &self.efforts
        }
        /// Output token bound for this model.
        #[must_use]
        pub const fn max_tokens(&self) -> u32 {
            self.max_tokens
        }
        /// Working-window cap, when one is reviewed.
        #[must_use]
        pub const fn price_threshold_input_tokens(&self) -> Option<u64> {
            self.price_threshold_input_tokens
        }
    };
}
#[cfg(any(feature = "openai", feature = "xai"))]
pub(crate) use model_accessors;

/// Whether Plak drives one listed model, and why not when it does not.
#[cfg(any(feature = "openai", feature = "xai"))]
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ApiModelStatus {
    /// A reviewed platform profile with reviewed facts.
    Usable,
    /// Listed, but no reviewed profile admits it.
    NeedsReview(String),
    /// Listed, but not a text and tool coding model.
    NotCodingModel(String),
}

// The chosen input window is bound separately. The v2 xAI encoding omits
// the profile frame entirely; the other two encode even an empty profile.
#[cfg(any(feature = "openai", feature = "xai", feature = "anthropic"))]
pub(crate) fn facts_digest(
    domain: &[u8],
    id: &str,
    profile: Option<&str>,
    efforts: &[plakous_model::ReasoningEffort],
    max_tokens: u32,
) -> String {
    let efforts = efforts
        .iter()
        .map(|effort| match effort {
            plakous_model::ReasoningEffort::None => "none",
            plakous_model::ReasoningEffort::Low => "low",
            plakous_model::ReasoningEffort::Medium => "medium",
            plakous_model::ReasoningEffort::High => "high",
            plakous_model::ReasoningEffort::XHigh => "xhigh",
            plakous_model::ReasoningEffort::Max => "max",
            _ => "other",
        })
        .collect::<Vec<_>>()
        .join(",");
    let limit = max_tokens.to_be_bytes();
    let mut parts = vec![domain, id.as_bytes()];
    if let Some(profile) = profile {
        parts.push(profile.as_bytes());
    }
    parts.extend([efforts.as_bytes(), &limit]);
    plakous_model::sha256_hex(&parts)
}

#[cfg(all(
    feature = "gateway-client",
    not(target_arch = "wasm32"),
    any(feature = "openai", feature = "xai", feature = "anthropic")
))]
pub(crate) fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("application/json"));
    headers
}
#[cfg(any(feature = "xai", all(feature = "openai", not(target_arch = "wasm32"))))]
pub(crate) fn client(
    transport: &crate::transport::RouteTransport,
    #[cfg(not(target_arch = "wasm32"))] observer: Option<
        std::sync::Arc<dyn crate::transport::ExchangeObserver>,
    >,
) -> Result<Client, &'static str> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let client =
            Client::new_http1(crate::transport::Limits::default()).map_err(|_| "request failed")?;
        Ok(transport.client(client.with_observer(observer)))
    }
    #[cfg(target_arch = "wasm32")]
    Client::relayed_route(transport, crate::transport::Limits::default())
        .ok_or("requires gateway custody")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, reason = "unit tests")]
#[path = "catalog_tests.rs"]
mod tests;
