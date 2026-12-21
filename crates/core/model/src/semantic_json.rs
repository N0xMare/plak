//! One bounded semantic JSON and portable tool-schema authority.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::{Digest, DigestDomain};

/// Semantic JSON codec revision implemented by this release.
pub const SEMANTIC_JSON_REVISION: u32 = 1;
/// Portable tool-schema revision implemented by this release.
pub const PORTABLE_TOOL_SCHEMA_REVISION: u32 = 1;

const MAX_BYTES: usize = 1_048_576;
const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 32_768;
const MAX_STRING_BYTES: usize = 262_144;
const MAX_SCHEMA_BYTES: usize = 65_536;
const MAX_SCHEMA_DEPTH: usize = 8;
const MAX_SCHEMA_NODES: usize = 4_096;
const MAX_PROPERTIES_PER_OBJECT: usize = 64;
const MAX_PROPERTIES_TOTAL: usize = 256;
const MAX_ENUM_ENTRIES: usize = 128;
const MAX_MODEL_VISIBLE_STRING_BYTES: usize = 32_768;
const MAX_SCHEMA_STRING_BYTES: usize = 4_096;
const SCHEMA_URI: &str = "https://json-schema.org/draft/2020-12/schema";
/// Exclusive of 2^53. JSON Schema integer keywords and I-JSON/JCS int53
/// values must serialize without a fraction, or xAI Responses rejects them.
const MAX_SAFE_INTEGER_F64: f64 = 9_007_199_254_740_991.0;

/// Fail-closed semantic JSON or portable-schema construction error.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum SemanticJsonError {
    /// Input was not one strict JSON value.
    #[error("semantic JSON is invalid")]
    Invalid,
    /// An object contained a duplicate decoded member name.
    #[error("semantic JSON contains a duplicate object key")]
    DuplicateKey,
    /// Input exceeded a fixed resource bound.
    #[error("semantic JSON exceeds its resource bounds")]
    ResourceLimit,
    /// A number loses lexical meaning when admitted as binary64.
    #[error("semantic JSON number is outside the portable numeric contract")]
    Numeric,
    /// A schema uses meaning outside its portable schema revision.
    #[error("portable tool schema is invalid: {0}")]
    InvalidSchema(&'static str),
    /// A value does not satisfy a portable schema.
    #[error("semantic JSON does not satisfy the portable schema")]
    SchemaMismatch,
    /// Integrity reconstruction did not reproduce the stored identity.
    #[error("semantic JSON integrity mismatch")]
    Integrity,
}

/// One model-owned strict semantic JSON value and its JCS-compatible bytes.
#[derive(Clone, Eq, PartialEq, Deserialize)]
#[serde(try_from = "SemanticJsonWire")]
pub struct SemanticJsonV1 {
    value: Arc<Value>,
    canonical: Arc<[u8]>,
    digest: Digest,
}

impl SemanticJsonV1 {
    /// Maximum raw bytes [`Self::parse`] accepts.
    #[must_use]
    pub const fn maximum_bytes() -> usize {
        MAX_BYTES
    }

    /// Maximum nesting depth of one semantic value.
    #[must_use]
    pub const fn maximum_depth() -> usize {
        MAX_DEPTH
    }

    /// Maximum node count of one semantic value.
    #[must_use]
    pub const fn maximum_nodes() -> usize {
        MAX_NODES
    }

    /// Maximum UTF-8 bytes in one decoded canonical JSON string.
    #[must_use]
    pub const fn maximum_string_bytes() -> usize {
        MAX_STRING_BYTES
    }

    /// Strictly parses exactly one bounded UTF-8 JSON value.
    ///
    /// # Errors
    ///
    /// Returns a content-free error for malformed, non-I-JSON, or over-bound input.
    pub fn parse(raw: &str) -> Result<Self, SemanticJsonError> {
        Self::freeze(strict_parse(raw, MAX_BYTES, SCHEMA_LIMITS)?)
    }

    /// Strictly parses one JSON document within the caller's byte budget
    /// and the document depth limit. Uses the same duplicate-key, number and UTF-8 rules as
    /// [`Self::parse`], without the tool-schema node and string limits, which
    /// model output such as a tool call writing a large file legitimately
    /// exceeds.
    ///
    /// # Errors
    ///
    /// Returns a content-free error for malformed, non-I-JSON, or over-bound input.
    pub fn parse_document(raw: &str, max_bytes: usize) -> Result<Value, SemanticJsonError> {
        let value = strict_parse(
            raw,
            max_bytes,
            ParseLimits {
                depth: MAX_DOCUMENT_DEPTH,
                nodes: usize::MAX,
                string_bytes: max_bytes,
            },
        )?;
        if !within_container_depth(&value, MAX_DOCUMENT_DEPTH) {
            return Err(SemanticJsonError::ResourceLimit);
        }
        Ok(value)
    }

    /// The canonical bytes [`Self::from_value`] would produce for a document
    /// whose owner bounds it by bytes alone (a request prefix carrying a
    /// whole tool catalog, a conversation item carrying an image). Valid
    /// [`SemanticJsonV1`] input yields identical bytes.
    ///
    /// # Errors
    ///
    /// Returns a content-free error for non-I-JSON numbers or more than
    /// `max_bytes` canonical bytes.
    pub fn canonical_document_bytes(
        value: Value,
        max_bytes: usize,
    ) -> Result<Vec<u8>, SemanticJsonError> {
        canonicalize_normalized_prevalidated(value, max_bytes)
    }

    /// Constructs semantic JSON from an already parsed value.
    ///
    /// # Errors
    ///
    /// Returns a content-free error for non-I-JSON or over-bound input.
    pub fn from_value(value: Value) -> Result<Self, SemanticJsonError> {
        let value = normalize_numbers(value)?;
        validate_value_bounds(&value, 0, &mut 0)?;
        Self::freeze(value)
    }

    // StrictSeed already enforces the schema limits and normalizes every number.
    fn freeze(value: Value) -> Result<Self, SemanticJsonError> {
        let canonical = canonicalize(&value)?;
        let digest = Digest::sha256(
            DigestDomain::ToolDefinition,
            SEMANTIC_JSON_REVISION,
            &[b"plakous-model/SemanticJsonV1", &canonical],
        )
        .map_err(|_| SemanticJsonError::Integrity)?;
        Ok(Self {
            value: Arc::new(value),
            canonical: Arc::from(canonical),
            digest,
        })
    }

    /// Returns the parsed semantic value.
    #[must_use]
    pub const fn value(&self) -> &Arc<Value> {
        &self.value
    }
    /// Returns exact JCS-compatible UTF-8 bytes.
    #[must_use]
    pub const fn canonical_bytes(&self) -> &Arc<[u8]> {
        &self.canonical
    }
    /// Returns the revision-bound semantic identity.
    #[must_use]
    pub const fn digest(&self) -> Digest {
        self.digest
    }
}

impl fmt::Debug for SemanticJsonV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SemanticJsonV1")
            .field("bytes", &self.canonical.len())
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

impl Serialize for SemanticJsonV1 {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        SemanticJsonWire {
            revision: SEMANTIC_JSON_REVISION,
            canonical: std::str::from_utf8(&self.canonical).map_err(serde::ser::Error::custom)?,
            digest: self.digest,
        }
        .serialize(serializer)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SemanticJsonWire<T = String> {
    revision: u32,
    canonical: T,
    digest: Digest,
}

impl TryFrom<SemanticJsonWire> for SemanticJsonV1 {
    type Error = SemanticJsonError;
    fn try_from(wire: SemanticJsonWire) -> Result<Self, Self::Error> {
        if wire.revision != SEMANTIC_JSON_REVISION {
            return Err(SemanticJsonError::Integrity);
        }
        let value = Self::parse(&wire.canonical)?;
        if value.canonical.as_ref() != wire.canonical.as_bytes() || value.digest != wire.digest {
            return Err(SemanticJsonError::Integrity);
        }
        Ok(value)
    }
}

validated_struct! {
    /// Fully validated conservative Draft 2020-12 subset for local tools.
    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct PortableToolSchemaV1 {
        document: SemanticJsonV1,
        digest: Digest,
    }
    |wire| {
        let schema =
            Self::from_document(wire.document).map_err(serde::de::Error::custom)?;
        if schema.digest != wire.digest {
            return Err(serde::de::Error::custom(SemanticJsonError::Integrity));
        }
        Ok(schema)
    }
}

impl PortableToolSchemaV1 {
    /// Validates and freezes one portable structured contract.
    ///
    /// # Errors
    ///
    /// Returns a content-free error when the document is outside the exact V1 contract.
    pub fn new(document: Value) -> Result<Self, SemanticJsonError> {
        Self::from_document(SemanticJsonV1::from_value(document)?)
    }

    fn from_document(document: SemanticJsonV1) -> Result<Self, SemanticJsonError> {
        validate_portable_schema(&document, PortableSchemaRevision::V1)?;
        let digest = Digest::sha256(
            DigestDomain::ToolDefinition,
            PORTABLE_TOOL_SCHEMA_REVISION,
            &[
                b"plakous-model/PortableToolSchemaV1",
                document.digest().bytes(),
            ],
        )
        .map_err(|_| SemanticJsonError::Integrity)?;
        Ok(Self { document, digest })
    }

    /// Strictly parses and validates a structured instance.
    ///
    /// # Errors
    ///
    /// Returns a content-free parse, resource, numeric, or schema-mismatch error.
    pub fn parse_instance(&self, raw: &str) -> Result<SemanticJsonV1, SemanticJsonError> {
        let value = SemanticJsonV1::parse(raw)?;
        self.validate(&value)?;
        Ok(value)
    }

    /// Validates an already admitted semantic value.
    ///
    /// # Errors
    ///
    /// Returns [`SemanticJsonError::SchemaMismatch`] when validation fails.
    pub fn validate(&self, value: &SemanticJsonV1) -> Result<(), SemanticJsonError> {
        validate_instance(self.document.value(), value.value())
    }

    /// Returns the exact semantic schema document.
    #[must_use]
    pub const fn document(&self) -> &SemanticJsonV1 {
        &self.document
    }
    /// Returns the revision-bound schema identity.
    #[must_use]
    pub const fn digest(&self) -> Digest {
        self.digest
    }
}

/// The keyword contract of one portable tool-schema revision.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PortableSchemaRevision {
    /// Every property is required and no bound keyword is admitted.
    V1,
    /// `required` may be a duplicate-free subset, and the six bound keywords
    /// are admitted on the types they apply to.
    V2,
}

const BOUND_KEYWORDS: [&str; 6] = [
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
];

/// Validates a schema document against one revision's shape and fixed bounds.
pub(crate) fn validate_portable_schema(
    document: &SemanticJsonV1,
    revision: PortableSchemaRevision,
) -> Result<(), SemanticJsonError> {
    if document.canonical_bytes().len() > MAX_SCHEMA_BYTES {
        return Err(invalid_schema("schema byte budget exceeded"));
    }
    validate_schema_strings(document.value(), &mut 0)?;
    validate_schema_node(
        document.value(),
        true,
        0,
        &mut SchemaBudget::default(),
        revision,
    )
}

#[derive(Default)]
struct SchemaBudget {
    nodes: usize,
    properties: usize,
}

fn validate_schema_node(
    schema: &Value,
    root: bool,
    depth: usize,
    budget: &mut SchemaBudget,
    revision: PortableSchemaRevision,
) -> Result<(), SemanticJsonError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(invalid_schema("schema depth exceeds its bound"));
    }
    budget.nodes = budget.nodes.saturating_add(1);
    if budget.nodes > MAX_SCHEMA_NODES {
        return Err(invalid_schema("schema node count exceeds its bound"));
    }
    let object = schema
        .as_object()
        .ok_or(invalid_schema("schema nodes must be objects"))?;
    let core = [
        "$schema",
        "title",
        "description",
        "type",
        "properties",
        "required",
        "additionalProperties",
        "items",
        "enum",
    ];
    if object.keys().any(|key| {
        !core.contains(&key.as_str())
            && (revision == PortableSchemaRevision::V1 || !BOUND_KEYWORDS.contains(&key.as_str()))
    }) {
        return Err(invalid_schema("unsupported keyword"));
    }
    if !root && object.contains_key("$schema") {
        return Err(invalid_schema("$schema is root-only"));
    }
    if root && object.get("$schema").and_then(Value::as_str) != Some(SCHEMA_URI) {
        return Err(invalid_schema("the exact root dialect URI is required"));
    }
    for field in ["title", "description"] {
        if object.contains_key(field) && object.get(field).and_then(Value::as_str).is_none() {
            return Err(invalid_schema("title and description must be strings"));
        }
    }
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or(invalid_schema("type is required"))?;
    if root && kind != "object" {
        return Err(invalid_schema("schema root must be object"));
    }
    let applicable: &[&str] = match kind {
        "object" => &["properties", "required", "additionalProperties"],
        "array" => &["items", "minItems", "maxItems"],
        "string" => &["enum", "minLength", "maxLength"],
        "number" | "integer" => &["enum", "minimum", "maximum"],
        "boolean" => &["enum"],
        _ => return Err(invalid_schema("unsupported type")),
    };
    if object.keys().any(|key| {
        !matches!(key.as_str(), "$schema" | "title" | "description" | "type")
            && !applicable.contains(&key.as_str())
    }) {
        return Err(invalid_schema("keyword does not apply to type"));
    }
    match kind {
        "object" => validate_object_schema(object, depth, budget, revision)?,
        "array" => {
            validate_length_bounds(object, "minItems", "maxItems")?;
            let items = object
                .get("items")
                .ok_or(invalid_schema("array items are required"))?;
            validate_schema_node(items, false, depth + 1, budget, revision)?;
        }
        "string" => validate_length_bounds(object, "minLength", "maxLength")?,
        "number" | "integer" => validate_numeric_bounds(object, kind)?,
        _ => {}
    }
    validate_enum(object, kind)
}

fn validate_object_schema(
    object: &Map<String, Value>,
    depth: usize,
    budget: &mut SchemaBudget,
    revision: PortableSchemaRevision,
) -> Result<(), SemanticJsonError> {
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .ok_or(invalid_schema("object properties are required"))?;
    if properties.len() > MAX_PROPERTIES_PER_OBJECT {
        return Err(invalid_schema("too many object properties"));
    }
    budget.properties = budget.properties.saturating_add(properties.len());
    if budget.properties > MAX_PROPERTIES_TOTAL {
        return Err(invalid_schema("too many total properties"));
    }
    if object.get("additionalProperties") != Some(&Value::Bool(false)) {
        return Err(invalid_schema("objects must be closed"));
    }
    let required = object
        .get("required")
        .and_then(Value::as_array)
        .ok_or(invalid_schema("required must be an array"))?;
    let mut names = HashSet::with_capacity(required.len());
    for name in required {
        let name = name
            .as_str()
            .ok_or(invalid_schema("required names must be strings"))?;
        if !properties.contains_key(name) || !names.insert(name) {
            return Err(invalid_schema(
                "required contains an unknown or duplicate property",
            ));
        }
    }
    if revision == PortableSchemaRevision::V1 && names.len() != properties.len() {
        return Err(invalid_schema(
            "every property must be required exactly once",
        ));
    }
    for child in properties.values() {
        validate_schema_node(child, false, depth + 1, budget, revision)?;
    }
    Ok(())
}

fn validate_length_bounds(
    object: &Map<String, Value>,
    minimum: &str,
    maximum: &str,
) -> Result<(), SemanticJsonError> {
    let parse = |field| {
        object
            .get(field)
            .map(|value| {
                value
                    .as_u64()
                    .ok_or(invalid_schema("length bounds must be unsigned integers"))
            })
            .transpose()
    };
    let lower = parse(minimum)?;
    let upper = parse(maximum)?;
    if lower.zip(upper).is_some_and(|(lower, upper)| lower > upper) {
        return Err(invalid_schema("minimum bound exceeds maximum"));
    }
    Ok(())
}

fn validate_numeric_bounds(
    object: &Map<String, Value>,
    kind: &str,
) -> Result<(), SemanticJsonError> {
    let parse = |field| {
        object
            .get(field)
            .map(|value| {
                if !instance_type_matches(kind, value) {
                    return Err(invalid_schema("numeric bound does not match its type"));
                }
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or(invalid_schema("numeric bound is unsafe"))
            })
            .transpose()
    };
    let lower = parse("minimum")?;
    let upper = parse("maximum")?;
    if lower.zip(upper).is_some_and(|(lower, upper)| lower > upper) {
        return Err(invalid_schema("minimum bound exceeds maximum"));
    }
    Ok(())
}

fn validate_enum(object: &Map<String, Value>, kind: &str) -> Result<(), SemanticJsonError> {
    let Some(values) = object.get("enum") else {
        return Ok(());
    };
    let values = values
        .as_array()
        .ok_or(invalid_schema("enum must be an array"))?;
    if values.is_empty() || values.len() > MAX_ENUM_ENTRIES {
        return Err(invalid_schema("enum size is outside its bounds"));
    }
    let mut seen = HashSet::with_capacity(values.len());
    for value in values {
        if !instance_type_matches(kind, value) {
            return Err(invalid_schema("enum values must match the scalar type"));
        }
        if !seen.insert(canonicalize(value)?) {
            return Err(invalid_schema("enum contains a duplicate"));
        }
    }
    Ok(())
}

/// Validates an admitted value against an admitted schema node of either revision.
pub(crate) fn validate_instance(schema: &Value, value: &Value) -> Result<(), SemanticJsonError> {
    let object = schema
        .as_object()
        .ok_or(SemanticJsonError::SchemaMismatch)?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or(SemanticJsonError::SchemaMismatch)?;
    if !instance_type_matches(kind, value) {
        return Err(SemanticJsonError::SchemaMismatch);
    }
    // Both documents carry canonical numbers, so value equality is
    // canonical equality.
    if let Some(values) = object.get("enum").and_then(Value::as_array)
        && !values.contains(value)
    {
        return Err(SemanticJsonError::SchemaMismatch);
    }
    match (kind, value) {
        ("object", Value::Object(instance)) => {
            let properties = object
                .get("properties")
                .and_then(Value::as_object)
                .ok_or(SemanticJsonError::SchemaMismatch)?;
            if instance.keys().any(|name| !properties.contains_key(name)) {
                return Err(SemanticJsonError::SchemaMismatch);
            }
            for required in object
                .get("required")
                .and_then(Value::as_array)
                .ok_or(SemanticJsonError::SchemaMismatch)?
            {
                if !instance
                    .contains_key(required.as_str().ok_or(SemanticJsonError::SchemaMismatch)?)
                {
                    return Err(SemanticJsonError::SchemaMismatch);
                }
            }
            for (name, child) in instance {
                validate_instance(
                    properties
                        .get(name)
                        .ok_or(SemanticJsonError::SchemaMismatch)?,
                    child,
                )?;
            }
        }
        ("array", Value::Array(values)) => {
            validate_instance_length(object, values.len(), "minItems", "maxItems")?;
            for child in values {
                validate_instance(
                    object
                        .get("items")
                        .ok_or(SemanticJsonError::SchemaMismatch)?,
                    child,
                )?;
            }
        }
        ("string", Value::String(text)) => {
            validate_instance_length(object, text.chars().count(), "minLength", "maxLength")?;
        }
        ("number" | "integer", Value::Number(number)) => {
            let number = number.as_f64().ok_or(SemanticJsonError::SchemaMismatch)?;
            if object
                .get("minimum")
                .and_then(Value::as_f64)
                .is_some_and(|minimum| number < minimum)
                || object
                    .get("maximum")
                    .and_then(Value::as_f64)
                    .is_some_and(|maximum| number > maximum)
            {
                return Err(SemanticJsonError::SchemaMismatch);
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_instance_length(
    schema: &Map<String, Value>,
    length: usize,
    minimum: &str,
    maximum: &str,
) -> Result<(), SemanticJsonError> {
    let length = u64::try_from(length).map_err(|_| SemanticJsonError::ResourceLimit)?;
    if schema
        .get(minimum)
        .and_then(Value::as_u64)
        .is_some_and(|minimum| length < minimum)
        || schema
            .get(maximum)
            .and_then(Value::as_u64)
            .is_some_and(|maximum| length > maximum)
    {
        return Err(SemanticJsonError::SchemaMismatch);
    }
    Ok(())
}

fn instance_type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.as_f64().is_some_and(f64::is_finite),
        "integer" => value.as_f64().is_some_and(|number| {
            number.is_finite() && number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER_F64
        }),
        "boolean" => value.is_boolean(),
        _ => false,
    }
}

fn validate_schema_strings(value: &Value, total: &mut usize) -> Result<(), SemanticJsonError> {
    match value {
        Value::String(text) => {
            if text.len() > MAX_SCHEMA_STRING_BYTES {
                return Err(invalid_schema("schema string exceeds its bound"));
            }
            *total = total.saturating_add(text.len());
            if *total > MAX_MODEL_VISIBLE_STRING_BYTES {
                return Err(invalid_schema("schema string budget exceeded"));
            }
        }
        Value::Array(values) => {
            for child in values {
                validate_schema_strings(child, total)?;
            }
        }
        Value::Object(values) => {
            for (key, child) in values {
                validate_schema_strings(&Value::String(key.clone()), total)?;
                validate_schema_strings(child, total)?;
            }
        }
        _ => {}
    }
    Ok(())
}

const fn invalid_schema(message: &'static str) -> SemanticJsonError {
    SemanticJsonError::InvalidSchema(message)
}

fn validate_value_bounds(
    value: &Value,
    depth: usize,
    nodes: &mut usize,
) -> Result<(), SemanticJsonError> {
    *nodes = nodes.saturating_add(1);
    if depth > MAX_DEPTH || *nodes > MAX_NODES {
        return Err(SemanticJsonError::ResourceLimit);
    }
    match value {
        Value::String(text) if text.len() > MAX_STRING_BYTES => {
            return Err(SemanticJsonError::ResourceLimit);
        }
        Value::Number(number) if number.as_f64().is_none_or(|value| !value.is_finite()) => {
            return Err(SemanticJsonError::Numeric);
        }
        Value::Array(values) => {
            for child in values {
                validate_value_bounds(child, depth + 1, nodes)?;
            }
        }
        Value::Object(values) => {
            for (key, child) in values {
                if key.len() > MAX_STRING_BYTES {
                    return Err(SemanticJsonError::ResourceLimit);
                }
                validate_value_bounds(child, depth + 1, nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn strict_parse(
    raw: &str,
    max_bytes: usize,
    limits: ParseLimits,
) -> Result<Value, SemanticJsonError> {
    if raw.len() > max_bytes {
        return Err(SemanticJsonError::ResourceLimit);
    }
    validate_number_lexemes(raw)?;
    let state = Rc::new(RefCell::new(ParseState {
        nodes: 0,
        limits,
        error: None,
    }));
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let value = StrictSeed {
        state: Rc::clone(&state),
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .map_err(|_| {
        state
            .borrow()
            .error
            .clone()
            .unwrap_or(SemanticJsonError::Invalid)
    })?;
    deserializer.end().map_err(|_| SemanticJsonError::Invalid)?;
    Ok(value)
}

fn canonicalize(value: &Value) -> Result<Vec<u8>, SemanticJsonError> {
    canonicalize_prevalidated(value, MAX_BYTES)
}

/// Applies the sole JCS byte codec to a value whose owning type already
/// enforces its own structural/resource bounds.
pub(crate) fn canonicalize_prevalidated(
    value: &Value,
    max_bytes: usize,
) -> Result<Vec<u8>, SemanticJsonError> {
    let out = serde_json_canonicalizer::to_vec(value).map_err(|_| SemanticJsonError::Numeric)?;
    if out.len() > max_bytes {
        return Err(SemanticJsonError::ResourceLimit);
    }
    Ok(out)
}

fn validate_number_lexemes(raw: &str) -> Result<(), SemanticJsonError> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'-' || b.is_ascii_digit() {
            let start = i;
            if b == b'-' {
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let token = &raw[start..i];
            validate_number_lexeme(token)?;
            continue;
        }
        i += 1;
    }
    Ok(())
}

fn validate_number_lexeme(token: &str) -> Result<(), SemanticJsonError> {
    let value = token
        .parse::<f64>()
        .map_err(|_| SemanticJsonError::Numeric)?;
    if !value.is_finite() {
        return Err(SemanticJsonError::Numeric);
    }
    if value == 0.0
        && token
            .bytes()
            .take_while(|b| !matches!(b, b'e' | b'E'))
            .any(|b| matches!(b, b'1'..=b'9'))
    {
        return Err(SemanticJsonError::Numeric);
    }
    Ok(())
}

/// The [`SemanticJsonV1`] canonical bytes of a value whose owning type
/// bounds its own size: canonical conversation items carry media bytes far
/// past the tool-schema node and byte bounds.
pub(crate) fn canonicalize_normalized_prevalidated(
    value: Value,
    max_bytes: usize,
) -> Result<Vec<u8>, SemanticJsonError> {
    canonicalize_prevalidated(&normalize_numbers(value)?, max_bytes)
}

fn normalize_numbers(value: Value) -> Result<Value, SemanticJsonError> {
    match value {
        Value::Number(number) => portable_json_number(&number).map(Value::Number),
        Value::Array(values) => values
            .into_iter()
            .map(normalize_numbers)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(values) => values
            .into_iter()
            .map(|(key, value)| normalize_numbers(value).map(|value| (key, value)))
            .collect::<Result<Map<_, _>, _>>()
            .map(Value::Object),
        value => Ok(value),
    }
}

/// Rewrites every number in `value` the way canonical identities spell it, so
/// an owned value and its identity never disagree on a number's spelling.
pub(crate) fn with_canonical_numbers(value: Value) -> Value {
    match value {
        // A serde_json number is finite, so the portable form always exists.
        Value::Number(number) => Value::Number(portable_json_number(&number).unwrap_or(number)),
        Value::Array(values) => {
            Value::Array(values.into_iter().map(with_canonical_numbers).collect())
        }
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, with_canonical_numbers(value)))
                .collect(),
        ),
        value => value,
    }
}

/// Keep int53-range whole numbers as JSON integers.
///
/// `Number::from_f64(1.0)` serializes as `1.0`. xAI Responses then rejects
/// JSON Schema keywords such as `minItems` (`got 1.0`). JCS already emits
/// those values without a fraction, so tool digests stay on the integer form.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "int53 range and zero fraction are checked before truncating"
)]
fn portable_json_number(
    number: &serde_json::Number,
) -> Result<serde_json::Number, SemanticJsonError> {
    let value = number
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or(SemanticJsonError::Numeric)?;
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER_F64 {
        if value >= 0.0 {
            return Ok(serde_json::Number::from(value as u64));
        }
        return Ok(serde_json::Number::from(value as i64));
    }
    serde_json::Number::from_f64(value).ok_or(SemanticJsonError::Numeric)
}

struct ParseState {
    nodes: usize,
    limits: ParseLimits,
    error: Option<SemanticJsonError>,
}

/// Structural limits of one strict parse.
#[derive(Clone, Copy)]
struct ParseLimits {
    depth: usize,
    nodes: usize,
    string_bytes: usize,
}

/// The tool-schema limits [`SemanticJsonV1`] enforces.
const SCHEMA_LIMITS: ParseLimits = ParseLimits {
    depth: MAX_DEPTH,
    nodes: MAX_NODES,
    string_bytes: MAX_STRING_BYTES,
};

/// Leave 32 containers below `serde_json`'s recursion limit for row and export envelopes.
pub(crate) const MAX_DOCUMENT_DEPTH: usize = 96;

/// Empty arrays and objects also consume a level, even without a child for the parser to visit.
pub(crate) fn within_container_depth(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(_) | Value::Object(_) if remaining == 0 => false,
        Value::Array(items) => items
            .iter()
            .all(|item| within_container_depth(item, remaining - 1)),
        Value::Object(fields) => fields
            .values()
            .all(|item| within_container_depth(item, remaining - 1)),
        _ => true,
    }
}

struct StrictSeed {
    state: Rc<RefCell<ParseState>>,
    depth: usize,
}
impl<'de> DeserializeSeed<'de> for StrictSeed {
    type Value = Value;
    fn deserialize<D>(self, d: D) -> Result<Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        {
            let mut s = self.state.borrow_mut();
            s.nodes += 1;
            if s.nodes > s.limits.nodes || self.depth > s.limits.depth {
                s.error = Some(SemanticJsonError::ResourceLimit);
                return Err(D::Error::custom("limit"));
            }
        }
        d.deserialize_any(StrictVisitor {
            state: self.state,
            depth: self.depth,
        })
    }
}
struct StrictVisitor {
    state: Rc<RefCell<ParseState>>,
    depth: usize,
}
impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("strict JSON")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Value, E> {
        portable_json_number(&serde_json::Number::from(v))
            .map(Value::Number)
            .map_err(E::custom)
    }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Value, E> {
        portable_json_number(&serde_json::Number::from(v))
            .map(Value::Number)
            .map_err(E::custom)
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v)
            .ok_or_else(|| E::custom("number"))
            .and_then(|number| portable_json_number(&number).map_err(E::custom))
            .map(Value::Number)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Value, E> {
        self.visit_string(v.to_owned())
    }
    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Value, E> {
        let limit = self.state.borrow().limits.string_bytes;
        if v.len() > limit {
            self.state.borrow_mut().error = Some(SemanticJsonError::ResourceLimit);
            return Err(E::custom("limit"));
        }
        Ok(Value::String(v))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = a.next_element_seed(StrictSeed {
            state: Rc::clone(&self.state),
            depth: self.depth + 1,
        })? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        let limit = self.state.borrow().limits.string_bytes;
        while let Some(k) = a.next_key::<String>()? {
            if k.len() > limit {
                self.state.borrow_mut().error = Some(SemanticJsonError::ResourceLimit);
                return Err(A::Error::custom("limit"));
            }
            let serde_json::map::Entry::Vacant(entry) = out.entry(k) else {
                self.state.borrow_mut().error = Some(SemanticJsonError::DuplicateKey);
                return Err(A::Error::custom("duplicate"));
            };
            let v = a.next_value_seed(StrictSeed {
                state: Rc::clone(&self.state),
                depth: self.depth + 1,
            })?;
            entry.insert(v);
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests;
