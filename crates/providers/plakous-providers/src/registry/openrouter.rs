//! Authenticated `OpenRouter` model discovery and per-wire model evidence.
//!
//! The Chat, Responses and Messages rows share one key and one discovery:
//! the catalog (`/api/v1/models`) says whether a literal exists and its
//! model-level facts, and the literal's endpoint list says which upstream
//! endpoints serve it with which parameters. Nothing is inferred: a wire is
//! admitted only over endpoints whose own parameters prove it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU32;

use serde::de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::auth::custody::CredentialFields;
use crate::dispatch::Client;
use crate::registry::Api;
use crate::registry::catalog::{CatalogError, Get, budget, credential_headers};
use crate::registry::pins::{PathSegment, PinPath, PinQuery, UpstreamPin, pin};
use crate::transport::{HeaderMap, HeaderValue, Origin};

/// The exact `OpenRouter` origin.
pub const OPENROUTER_ORIGIN: &str = "https://openrouter.ai";
const MODELS_PATH: &str = "/api/v1/models";
const KEY: &[&str] = &["authorization"];
const MAX_MODELS: usize = 4096;
const MAX_ENDPOINTS: usize = 256;
const MAX_PARAMETERS: usize = 256;
const MAX_EFFORTS: usize = 16;
const OUTPUT_DEFAULT: u32 = 4_096;
const REASONING_OUTPUT_DEFAULT: u32 = 16_384;
/// Output reservations; the first is the floor and the last the ceiling.
pub(crate) const OUTPUT_RUNGS: [u32; 4] = [4_096, 8_192, 16_384, 32_768];

/// The catalog and each literal's endpoint list
/// (`/api/v1/models/{author}/{slug}/endpoints`).
pub const OPENROUTER_CATALOG_PINS: &[UpstreamPin] = &[
    pin(OPENROUTER_ORIGIN, "GET", MODELS_PATH, PinQuery::None, KEY),
    UpstreamPin {
        origin: OPENROUTER_ORIGIN,
        method: "GET",
        path: PinPath::Segments(&[
            PathSegment::Literal("api"),
            PathSegment::Literal("v1"),
            PathSegment::Literal("models"),
            PathSegment::Any,
            PathSegment::Any,
            PathSegment::Literal("endpoints"),
        ]),
        query: PinQuery::None,
        credential_headers: KEY,
        pool_inference: false,
    },
];

const KEY_PATH: &str = "/api/v1/key";

/// The key's own allowance read.
pub const OPENROUTER_KEY_PIN: UpstreamPin =
    pin(OPENROUTER_ORIGIN, "GET", KEY_PATH, PinQuery::None, KEY);

/// Which `tool_choice` modes an endpoint honors; absent or null is unknown.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct ToolChoiceModes {
    pub none: Option<bool>,
    pub auto: Option<bool>,
    pub required: Option<bool>,
    pub function: Option<bool>,
}

/// Model-level reasoning facts the catalog attests.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct ReasoningFacts {
    pub supported_efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    pub default_enabled: Option<bool>,
    pub supports_max_tokens: Option<bool>,
    pub mandatory: Option<bool>,
}

impl ReasoningFacts {
    /// The attested effort tokens, when the catalog enumerates them.
    #[must_use]
    pub fn supported_efforts(&self) -> Option<&[String]> {
        self.supported_efforts.as_deref()
    }

    /// Whether the model reasons unless told not to.
    #[must_use]
    pub fn default_enabled(&self) -> bool {
        self.default_enabled == Some(true)
    }

    /// Whether the model always reasons.
    #[must_use]
    pub fn mandatory(&self) -> bool {
        self.mandatory == Some(true)
    }

    /// Whether the model takes a reasoning token budget.
    #[must_use]
    pub fn supports_max_tokens(&self) -> bool {
        self.supports_max_tokens == Some(true)
    }
}

/// One upstream endpoint serving the literal, by the tag strict routing names.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Endpoint {
    pub tag: String,
    pub provider_name: String,
    #[serde(deserialize_with = "parameters")]
    pub supported_parameters: BTreeSet<String>,
    pub context_length: Option<u64>,
    pub max_prompt_tokens: Option<u64>,
    pub max_completion_tokens: Option<u64>,
    #[serde(rename = "supports_tool_choice")]
    pub tool_choice: Option<ToolChoiceModes>,
    pub supports_implicit_caching: Option<bool>,
}

/// What one authenticated discovery proved about one literal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelEvidence {
    /// The exact literal, `author/slug[:variant]`.
    pub model: String,
    /// The catalog context window.
    pub context_length: u64,
    /// Model-level parameters.
    pub supported_parameters: BTreeSet<String>,
    pub reasoning: Option<ReasoningFacts>,
    /// `architecture.input_modalities` lists `image`.
    pub image_input: bool,
    /// Unambiguous endpoints.
    pub endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
struct CatalogRow {
    canonical_slug: String,
    context_length: u64,
    #[serde(deserialize_with = "parameters")]
    supported_parameters: BTreeSet<String>,
    reasoning: Option<ReasoningFacts>,
    architecture: Option<Architecture>,
}

#[derive(Deserialize)]
struct Architecture {
    input_modalities: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ModelsDoc {
    data: Vec<Value>,
}

#[derive(Deserialize)]
struct EndpointsDoc {
    data: EndpointsData,
}

#[derive(Deserialize)]
struct EndpointsData {
    id: String,
    endpoints: Vec<Endpoint>,
}

/// Lists catalog literals with one authenticated GET. Presence proves no
/// capability.
///
/// # Errors
/// Refuses unsent on mismatched fields; otherwise the lookup or parse failure.
pub async fn list_models(
    client: &Client,
    fields: CredentialFields,
) -> Result<Vec<String>, CatalogError> {
    let dial = Origin::parse(OPENROUTER_ORIGIN).map_err(|_| CatalogError::Request)?;
    list_from(client, &dial, fields).await
}

async fn list_from(
    client: &Client,
    dial: &Origin,
    fields: CredentialFields,
) -> Result<Vec<String>, CatalogError> {
    let headers = key_headers(fields)?;
    let body = get(MODELS_PATH)
        .send(client, dial, headers, budget()?, true)
        .await?;
    let doc: ModelsDoc = parse(&body)?;
    if doc.data.len() > MAX_MODELS {
        return Err(CatalogError::Invalid("exceeds the row bound"));
    }
    let mut ids = Vec::with_capacity(doc.data.len());
    for row in &doc.data {
        let id = bounded(row.get("id").and_then(Value::as_str))?;
        if ids.iter().any(|seen| seen == id) {
            return Err(CatalogError::Invalid("repeats a model id"));
        }
        ids.push(id.to_owned());
    }
    Ok(ids)
}

/// Discovers one exact literal with exactly two GETs under one key: the
/// catalog first, so an absent literal is a catalog answer, then its
/// endpoints. Never dispatches inference.
///
/// # Errors
/// Refuses an inexact literal unsent; otherwise the lookup, parse, absent or
/// ambiguous failure.
pub async fn discover(
    client: &Client,
    fields: CredentialFields,
    literal: &str,
) -> Result<ModelEvidence, CatalogError> {
    let dial = Origin::parse(OPENROUTER_ORIGIN).map_err(|_| CatalogError::Request)?;
    discover_from(client, &dial, fields, literal).await
}

async fn discover_from(
    client: &Client,
    dial: &Origin,
    fields: CredentialFields,
    literal: &str,
) -> Result<ModelEvidence, CatalogError> {
    let (author, slug) = exact_literal(literal)?;
    let headers = key_headers(fields)?;
    let budget = budget()?;
    let models = get(MODELS_PATH)
        .send(client, dial, headers.clone(), budget, true)
        .await?;
    let row = catalog_row(&parse::<ModelsDoc>(&models)?, literal)?;
    let path = format!(
        "{MODELS_PATH}/{author}/{}/endpoints",
        slug.replace(':', "%3A")
    );
    let endpoints = get(&path).send(client, dial, headers, budget, true).await?;
    let data = parse::<EndpointsDoc>(&endpoints)?.data;
    if data.id != literal {
        return Err(CatalogError::AmbiguousModel);
    }
    let image_input = match row.architecture.and_then(|arch| arch.input_modalities) {
        None => false,
        Some(modalities) => checked_parameters(modalities)?.contains("image"),
    };
    if let Some(reasoning) = &row.reasoning {
        check_reasoning(reasoning)?;
    }
    Ok(ModelEvidence {
        model: literal.to_owned(),
        context_length: row.context_length,
        supported_parameters: row.supported_parameters,
        reasoning: row.reasoning,
        image_input,
        endpoints: unambiguous(data.endpoints)?,
    })
}

/// Reads the key's own allowance document with one `GET /api/v1/key`,
/// which an ordinary inference key may call. Never dispatches inference.
///
/// # Errors
/// Refuses unsent on mismatched fields; otherwise the lookup or status.
pub async fn key_usage(client: &Client, fields: CredentialFields) -> Result<Vec<u8>, CatalogError> {
    let dial = Origin::parse(OPENROUTER_ORIGIN).map_err(|_| CatalogError::Request)?;
    let pins = [OPENROUTER_KEY_PIN];
    let read = Get {
        pins: &pins,
        origin: OPENROUTER_ORIGIN,
        path: KEY_PATH,
    };
    let headers = key_headers(fields)?;
    read.send(client, &dial, headers, budget()?, true).await
}

/// `accept` then the key, the order every `OpenRouter` read sends.
fn key_headers(fields: CredentialFields) -> Result<HeaderMap, CatalogError> {
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("application/json"));
    for (name, value) in &credential_headers(KEY, fields)? {
        headers.append(name.clone(), value.clone());
    }
    Ok(headers)
}

const fn get(path: &str) -> Get<'_> {
    Get {
        pins: OPENROUTER_CATALOG_PINS,
        origin: OPENROUTER_ORIGIN,
        path,
    }
}

fn catalog_row(doc: &ModelsDoc, literal: &str) -> Result<CatalogRow, CatalogError> {
    if doc.data.is_empty() || doc.data.len() > MAX_MODELS {
        return Err(CatalogError::Invalid("exceeds the row bound"));
    }
    let mut matched = None;
    for row in &doc.data {
        if bounded(row.get("id").and_then(Value::as_str))? != literal {
            continue;
        }
        let row = CatalogRow::deserialize(row)
            .map_err(|_| CatalogError::Invalid("has a malformed model row"))?;
        // The canonical slug is bounded evidence, never routing authority.
        if matched.is_some() || !safe_tag(&row.canonical_slug) {
            return Err(CatalogError::AmbiguousModel);
        }
        if row.context_length == 0 {
            return Err(CatalogError::Invalid("has a zero context length"));
        }
        matched = Some(row);
    }
    matched.ok_or(CatalogError::AbsentModel)
}

/// Endpoints by tag. Identical repeats collapse; a tag listed with different
/// facts is dropped, and no later row can restore it.
fn unambiguous(endpoints: Vec<Endpoint>) -> Result<Vec<Endpoint>, CatalogError> {
    if endpoints.is_empty() || endpoints.len() > MAX_ENDPOINTS {
        return Err(CatalogError::Invalid("exceeds the endpoint bound"));
    }
    let mut by_tag = BTreeMap::<String, Option<Endpoint>>::new();
    for endpoint in endpoints {
        bounded(Some(&endpoint.provider_name))?;
        let positive = [
            endpoint.context_length,
            endpoint.max_prompt_tokens,
            endpoint.max_completion_tokens,
        ];
        if !safe_tag(&endpoint.tag) || positive.contains(&Some(0)) {
            return Err(CatalogError::Invalid("has a malformed endpoint"));
        }
        by_tag
            .entry(endpoint.tag.clone())
            .and_modify(|prior| {
                if prior.as_ref() != Some(&endpoint) {
                    *prior = None;
                }
            })
            .or_insert(Some(endpoint));
    }
    let endpoints: Vec<_> = by_tag.into_values().flatten().collect();
    if endpoints.is_empty() {
        return Err(CatalogError::Invalid("has only ambiguous endpoints"));
    }
    Ok(endpoints)
}

fn check_reasoning(facts: &ReasoningFacts) -> Result<(), CatalogError> {
    let efforts = facts.supported_efforts.as_deref().unwrap_or_default();
    let unique: BTreeSet<_> = efforts.iter().collect();
    let token = |value: &String| {
        !value.is_empty()
            && value.len() <= 64
            && (value.bytes())
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    let valid = efforts.len() <= MAX_EFFORTS
        && unique.len() == efforts.len()
        && efforts.iter().chain(&facts.default_effort).all(token);
    valid
        .then_some(())
        .ok_or(CatalogError::Invalid("has malformed reasoning facts"))
}

/// `author/slug[:variant]`, lowercase, no dot segments.
fn exact_literal(literal: &str) -> Result<(&str, &str), CatalogError> {
    let (author, slug) = literal
        .split_once('/')
        .ok_or(CatalogError::InvalidLiteral)?;
    let safe = |value: &str, max: usize, variant: bool| {
        value.len() <= max
            && !matches!(value, "" | "." | "..")
            && value.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'-' | b'_' | b'.')
                    || (variant && byte == b':')
            })
    };
    if safe(author, 128, false) && safe(slug, 192, true) {
        Ok((author, slug))
    } else {
        Err(CatalogError::InvalidLiteral)
    }
}

/// Why a wire cannot be admitted over the discovered endpoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AdmissionError {
    /// No endpoint proves the wire, or no input fits.
    #[error("no OpenRouter endpoint admits this wire")]
    Unbounded,
    /// An eligible endpoint does not attest the output bound.
    #[error("an OpenRouter endpoint does not attest the completion bound")]
    UnprovenCompletionBound,
    /// An eligible endpoint attests neither a prompt bound nor a context.
    #[error("an OpenRouter endpoint does not attest a prompt bound")]
    UnprovenPromptBound,
}

pub(crate) struct Envelope<'a> {
    pub(crate) endpoints: Vec<&'a Endpoint>,
    #[cfg(feature = "openrouter")]
    pub(crate) output_default: u32,
    pub(crate) output_bound: u32,
    context_length: u64,
}

impl ModelEvidence {
    /// Whether `endpoint`'s own parameters prove the wire `api`.
    fn eligible(api: Api, endpoint: &Endpoint, reasoning: bool, tools: bool) -> bool {
        let parameters = &endpoint.supported_parameters;
        let auto = endpoint.tool_choice.unwrap_or_default().auto == Some(true);
        (!tools || parameters.contains("tools"))
            && parameters.contains("max_tokens")
            && (api == Api::Chat || parameters.contains("tool_choice"))
            && (api != Api::Messages || auto)
            && (!reasoning || parameters.contains("reasoning"))
    }

    fn eligible_endpoints(&self, api: Api, reasoning: bool, tools: bool) -> Vec<&Endpoint> {
        self.endpoints
            .iter()
            .filter(|endpoint| Self::eligible(api, endpoint, reasoning, tools))
            .collect()
    }

    /// Whether any endpoint serves a complete tool request on `api`.
    #[must_use]
    pub fn admits(&self, api: Api, reasoning: bool) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| Self::eligible(api, endpoint, reasoning, true))
    }

    /// The output reservation on `api`: the smallest attested completion
    /// bound (else the default), at most half the context, rounded down to a
    /// rung and at least the floor. Chat also covers rounds without tools.
    #[must_use]
    pub fn output_bound(&self, api: Api, reasoning: bool) -> Option<NonZeroU32> {
        NonZeroU32::new(self.envelope(api, reasoning, api != Api::Chat).output_bound)
    }

    pub(crate) fn envelope(&self, api: Api, reasoning: bool, tools: bool) -> Envelope<'_> {
        let endpoints = self.eligible_endpoints(api, reasoning, tools);
        let reasons = (endpoints.iter()).any(|e| e.supported_parameters.contains("reasoning"));
        let default = if reasoning || reasons {
            REASONING_OUTPUT_DEFAULT
        } else {
            OUTPUT_DEFAULT
        };
        let budget = (endpoints.iter())
            .filter_map(|endpoint| endpoint.max_completion_tokens)
            .min()
            .unwrap_or(u64::from(default))
            .min(self.context_length / 2);
        let rung = OUTPUT_RUNGS
            .into_iter()
            .rev()
            .find(|r| u64::from(*r) <= budget);
        Envelope {
            endpoints,
            #[cfg(feature = "openrouter")]
            output_default: default,
            output_bound: rung.unwrap_or(OUTPUT_RUNGS[0]),
            context_length: self.context_length,
        }
    }

    /// The largest input every eligible endpoint on `api` accepts next to
    /// `output`, including Chat rounds without tools.
    ///
    /// # Errors
    /// Refuses when no endpoint admits the wire or one leaves a bound unproven.
    pub fn maximum_projected_input(
        &self,
        api: Api,
        reasoning: bool,
        output: NonZeroU32,
    ) -> Result<u64, AdmissionError> {
        let envelope = self.envelope(api, reasoning, api != Api::Chat);
        if !envelope
            .endpoints
            .iter()
            .any(|e| e.supported_parameters.contains("tools"))
        {
            return Err(AdmissionError::Unbounded);
        }
        envelope.projected_input(u64::from(output.get()))
    }
}

impl Envelope<'_> {
    pub(crate) fn projected_input(&self, output: u64) -> Result<u64, AdmissionError> {
        if self.endpoints.is_empty() {
            return Err(AdmissionError::Unbounded);
        }
        let mut input = self.context_length.saturating_sub(output);
        for endpoint in &self.endpoints {
            if endpoint
                .max_completion_tokens
                .is_none_or(|bound| bound < output)
            {
                return Err(AdmissionError::UnprovenCompletionBound);
            }
            let context = endpoint
                .context_length
                .map(|context| context.saturating_sub(output));
            let prompt = match (endpoint.max_prompt_tokens, context) {
                (Some(prompt), Some(context)) => prompt.min(context),
                (Some(bound), None) | (None, Some(bound)) => bound,
                (None, None) => return Err(AdmissionError::UnprovenPromptBound),
            };
            input = input.min(prompt);
        }
        (input > 0)
            .then_some(input)
            .ok_or(AdmissionError::Unbounded)
    }
}

/// Parses `body` as `T` after refusing any duplicate object member, so a
/// repeated key cannot choose which value admission reads.
fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, CatalogError> {
    serde_json::from_slice::<Unique>(body)
        .and_then(|_| serde_json::from_slice(body))
        .map_err(|_| CatalogError::Invalid("is not a unique, well-formed catalog document"))
}

struct Unique;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor)
    }
}

struct UniqueVisitor;

macro_rules! scalar {
    ($($name:ident: $ty:ty),*) => {
        $(fn $name<E>(self, _: $ty) -> Result<Unique, E> {
            Ok(Unique)
        })*
    };
}

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON without duplicate object members")
    }
    scalar!(visit_bool: bool, visit_i64: i64, visit_u64: u64, visit_f64: f64, visit_str: &str);
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
        while seq.next_element::<Unique>()?.is_some() {}
        Ok(Unique)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(de::Error::custom("duplicate object member"));
            }
            map.next_value::<Unique>()?;
        }
        Ok(Unique)
    }
}

/// A nonempty string of at most 256 bytes without control characters. Only
/// schema reasons, never upstream values, reach diagnostics.
fn bounded(value: Option<&str>) -> Result<&str, CatalogError> {
    value
        .filter(|value| {
            !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
        })
        .ok_or(CatalogError::Invalid("has a malformed string"))
}

fn safe_tag(value: &str) -> bool {
    value.len() <= 256
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
        })
        && !value.split('/').any(str::is_empty)
}

fn checked_parameters(names: Vec<String>) -> Result<BTreeSet<String>, CatalogError> {
    let count = names.len();
    let set: BTreeSet<String> = names.into_iter().collect();
    let valid = count <= MAX_PARAMETERS
        && set.len() == count
        && set
            .iter()
            .all(|name| name.len() <= 128 && bounded(Some(name)).is_ok());
    valid
        .then_some(set)
        .ok_or(CatalogError::Invalid("has a malformed parameter list"))
}

fn parameters<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeSet<String>, D::Error> {
    checked_parameters(Vec::deserialize(deserializer)?)
        .map_err(|_| de::Error::custom("malformed parameter list"))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, reason = "unit tests")]
#[path = "openrouter_tests.rs"]
mod tests;
