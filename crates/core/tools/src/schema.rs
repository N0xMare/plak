//! Local validation for model-owned semantic tool contracts.

use std::fmt;
use std::sync::Arc;

use plakous_model::{Digest, DigestDomain, SemanticJsonV1, ToolDefinition, ToolInputContract};
pub use plakous_model::{PORTABLE_TOOL_SCHEMA_V2_REVISION, PortableToolSchemaV2};
use serde_json::Value;

use crate::{ToolRuntimeError, ToolRuntimeErrorKind};

const SEMANTIC_JSON_V1_MAX_BYTES: usize = 1_048_576;
const SEMANTIC_JSON_V1_MAX_DEPTH: usize = 32;
const SEMANTIC_JSON_V1_MAX_NODES: usize = 32_768;
const SEMANTIC_JSON_V1_MAX_STRING_BYTES: usize = 262_144;

/// Registration limits layered below the model-owned fixed V1 schema bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchemaLimits {
    /// Maximum canonical schema bytes accepted by this registry.
    pub max_bytes: usize,
}

impl Default for SchemaLimits {
    fn default() -> Self {
        Self { max_bytes: 65_536 }
    }
}

/// Hard local limits applied before input reaches an executor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArgumentLimits {
    /// Maximum exact input bytes.
    pub max_bytes: usize,
    /// Maximum nested structured-input depth (never wider than `SemanticJsonV1`).
    pub max_depth: usize,
    /// Maximum structured-input nodes (never wider than `SemanticJsonV1`).
    pub max_nodes: usize,
    /// Maximum bytes in one string or key (never wider than `SemanticJsonV1`).
    pub max_string_bytes: usize,
}

impl Default for ArgumentLimits {
    fn default() -> Self {
        Self {
            max_bytes: SEMANTIC_JSON_V1_MAX_BYTES,
            max_depth: SEMANTIC_JSON_V1_MAX_DEPTH,
            max_nodes: SEMANTIC_JSON_V1_MAX_NODES,
            max_string_bytes: SEMANTIC_JSON_V1_MAX_STRING_BYTES,
        }
    }
}

/// Strictly parsed and contract-validated invocation input.
#[derive(Clone)]
pub struct ValidatedArguments {
    value: Arc<Value>,
    canonical: Arc<[u8]>,
    text: Option<Arc<str>>,
    digest: Digest,
    raw_bytes: usize,
}

impl ValidatedArguments {
    /// Returns the structured value, or a string value for explicit UTF-8 input.
    #[must_use]
    pub const fn value(&self) -> &Arc<Value> {
        &self.value
    }
    /// Returns semantic JCS bytes for structured input or exact UTF-8 bytes.
    #[must_use]
    pub const fn canonical(&self) -> &Arc<[u8]> {
        &self.canonical
    }
    /// Returns explicit free-form UTF-8 input only for a UTF-8 contract.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }
    /// Returns the exact contract-bound input digest.
    #[must_use]
    pub const fn digest(&self) -> Digest {
        self.digest
    }
    /// Returns exact received byte count.
    #[must_use]
    pub const fn raw_bytes(&self) -> usize {
        self.raw_bytes
    }
}

impl fmt::Debug for ValidatedArguments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedArguments")
            .field("raw_bytes", &self.raw_bytes)
            .field("canonical_bytes", &self.canonical.len())
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

/// Frozen local validator for one already valid model-owned input contract.
#[derive(Clone, Debug)]
pub struct ValidatedToolSchema {
    contract: ToolInputContract,
    schema_digest: Digest,
    limits: ArgumentLimits,
}

impl ValidatedToolSchema {
    /// Freezes an already completely validated definition without repair.
    ///
    /// # Errors
    ///
    /// Returns an error when the definition uses an unsupported contract,
    /// exceeds local limits, or cannot be assigned an exact identity.
    pub fn compile(
        definition: &ToolDefinition,
        schema_limits: SchemaLimits,
        limits: ArgumentLimits,
    ) -> Result<Self, ToolRuntimeError> {
        validate_argument_limits(limits)?;
        let schema_digest = match definition.input() {
            ToolInputContract::Structured(schema) => {
                if schema.document().canonical_bytes().len() > schema_limits.max_bytes {
                    return Err(resource("tool schema exceeds registry byte limit"));
                }
                schema.digest()
            }
            ToolInputContract::Utf8(contract) => Digest::sha256(
                DigestDomain::ToolDefinition,
                1,
                &[
                    b"plakous-tools/utf8-input-v1",
                    &contract.max_bytes().to_be_bytes(),
                ],
            )
            .map_err(|_| invalid("UTF-8 input identity failed"))?,
            _ => return Err(invalid("unsupported input contract revision")),
        };
        Ok(Self {
            contract: definition.input().clone(),
            schema_digest,
            limits,
        })
    }

    /// Returns the exact input-contract digest.
    #[must_use]
    pub const fn schema_digest(&self) -> Digest {
        self.schema_digest
    }

    /// Validates one exact provider/tool-call payload before policy or execution.
    ///
    /// Structured input that satisfies the contract is used exactly. Input
    /// that does not is validated once more after a schema-guided coercion of
    /// the shapes models commonly emit: `null` for an optional property is
    /// dropped, an exact JSON scalar string such as `"42"` or `"true"`
    /// becomes the declared number, integer or boolean, and a single value
    /// becomes a one-element array where an array is declared. The executor
    /// and the input digest then see the coerced value. Strict parsing,
    /// duplicate-key rejection, closed objects, required fields and every
    /// limit still apply.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload exceeds local limits or does not
    /// satisfy the registered input contract, before or after coercion.
    pub fn validate_arguments(&self, raw: &str) -> Result<ValidatedArguments, ToolRuntimeError> {
        if raw.len() > self.limits.max_bytes {
            return Err(resource("tool input exceeds its byte limit"));
        }
        let (value, canonical, text) = match &self.contract {
            ToolInputContract::Structured(schema) => {
                let semantic = SemanticJsonV1::parse(raw)
                    .map_err(|_| arguments("tool input is not valid structured semantic JSON"))?;
                validate_structured_limits(semantic.value(), self.limits)?;
                let semantic = match schema.validate(&semantic) {
                    Ok(()) => semantic,
                    Err(_) => coerced(schema, &semantic, self.limits)?,
                };
                (
                    Arc::clone(semantic.value()),
                    Arc::clone(semantic.canonical_bytes()),
                    None,
                )
            }
            ToolInputContract::Utf8(contract) => {
                contract
                    .validate(raw)
                    .map_err(|_| resource("tool UTF-8 input exceeds its contract"))?;
                (
                    Arc::new(Value::String(raw.to_owned())),
                    Arc::from(raw.as_bytes()),
                    Some(Arc::from(raw)),
                )
            }
            _ => return Err(arguments("unsupported input contract revision")),
        };
        let digest = Digest::sha256(
            DigestDomain::EffectAuthorization,
            2,
            &[
                b"plakous-tools/validated-input-v2",
                self.schema_digest.bytes(),
                &canonical,
            ],
        )
        .map_err(|_| arguments("tool input identity failed"))?;
        Ok(ValidatedArguments {
            value,
            canonical,
            text,
            digest,
            raw_bytes: raw.len(),
        })
    }
}

pub(crate) fn validate_argument_limits(limits: ArgumentLimits) -> Result<(), ToolRuntimeError> {
    if limits.max_bytes == 0
        || limits.max_depth == 0
        || limits.max_nodes == 0
        || limits.max_string_bytes == 0
    {
        return Err(invalid("tool input limits must be nonzero"));
    }
    if limits.max_bytes > SEMANTIC_JSON_V1_MAX_BYTES
        || limits.max_depth > SEMANTIC_JSON_V1_MAX_DEPTH
        || limits.max_nodes > SEMANTIC_JSON_V1_MAX_NODES
        || limits.max_string_bytes > SEMANTIC_JSON_V1_MAX_STRING_BYTES
    {
        return Err(invalid(
            "tool input limits exceed SemanticJsonV1 fixed limits",
        ));
    }
    Ok(())
}

fn validate_structured_limits(
    value: &Value,
    limits: ArgumentLimits,
) -> Result<(), ToolRuntimeError> {
    fn walk(
        value: &Value,
        depth: usize,
        nodes: &mut usize,
        limits: ArgumentLimits,
    ) -> Result<(), ToolRuntimeError> {
        *nodes = nodes.saturating_add(1);
        if depth > limits.max_depth || *nodes > limits.max_nodes {
            return Err(resource("tool input exceeds its structural limits"));
        }
        match value {
            Value::String(text) if text.len() > limits.max_string_bytes => {
                return Err(resource("tool input exceeds its string limit"));
            }
            Value::Array(values) => {
                for child in values {
                    walk(child, depth.saturating_add(1), nodes, limits)?;
                }
            }
            Value::Object(values) => {
                for (key, child) in values {
                    if key.len() > limits.max_string_bytes {
                        return Err(resource("tool input exceeds its string limit"));
                    }
                    walk(child, depth.saturating_add(1), nodes, limits)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    walk(value, 0, &mut 0, limits)
}

/// Coerces input that failed `schema`, then validates it again.
fn coerced(
    schema: &PortableToolSchemaV2,
    semantic: &SemanticJsonV1,
    limits: ArgumentLimits,
) -> Result<SemanticJsonV1, ToolRuntimeError> {
    let document = schema.document().value();
    let mut value = semantic.value().as_ref().clone();
    if !coerce(document, &mut value) {
        return Err(rejection(document, semantic.value()));
    }
    let coerced = SemanticJsonV1::from_value(value)
        .map_err(|_| arguments("tool input is not valid structured semantic JSON"))?;
    // Wrapping adds one level and one node; the limits bind the coerced value.
    validate_structured_limits(coerced.value(), limits)?;
    schema
        .validate(&coerced)
        .map_err(|_| rejection(document, coerced.value()))?;
    Ok(coerced)
}

/// Attempts unambiguous schema-guided coercion for a V2-projected tool payload
/// that failed exact `parse_instance` validation, returning `None` if the input
/// is not valid `SemanticJsonV1` or still fails `schema` after coercion.
pub(crate) fn try_coerce_instance(
    schema: &PortableToolSchemaV2,
    raw: &str,
) -> Option<SemanticJsonV1> {
    let semantic = SemanticJsonV1::parse(raw).ok()?;
    let document = schema.document().value();
    let mut value = semantic.value().as_ref().clone();
    if !coerce(document, &mut value) {
        return None;
    }
    let coerced = SemanticJsonV1::from_value(value).ok()?;
    schema.validate(&coerced).ok()?;
    Some(coerced)
}

fn rejection(schema: &Value, input: &Value) -> ToolRuntimeError {
    arguments(
        numeric_bound_hint(schema, input)
            .unwrap_or_else(|| "tool input does not satisfy its structured contract".to_owned()),
    )
}

/// Rewrites `value` toward the V2 `schema` node it should satisfy and
/// reports whether anything changed. Each rewrite has exactly one reading;
/// anything else is left for validation to reject.
///
/// V2 has no `null` type, so a `null` property is never valid input: one
/// that is optional is dropped, one that is required stays and fails.
/// Strings become numbers or booleans only when they are exactly one JSON
/// literal of the declared type, with no surrounding whitespace. A string
/// that looks like a JSON array is never wrapped, since it may be a
/// stringified array rather than one element.
fn coerce(schema: &Value, value: &mut Value) -> bool {
    let kind = schema.get("type").and_then(Value::as_str);
    let replacement = match (kind, &mut *value) {
        (Some("object"), Value::Object(object)) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return false;
            };
            let required = schema.get("required").and_then(Value::as_array);
            let before = object.len();
            object.retain(|name, child| {
                !child.is_null()
                    || !properties.contains_key(name)
                    || required.is_some_and(|names| names.iter().any(|known| known == name))
            });
            let mut changed = object.len() != before;
            for (name, child) in object.iter_mut() {
                if let Some(property) = properties.get(name) {
                    changed |= coerce(property, child);
                }
            }
            return changed;
        }
        (Some("array"), Value::Array(values)) => {
            let Some(items) = schema.get("items") else {
                return false;
            };
            return values
                .iter_mut()
                .fold(false, |changed, item| coerce(items, item) | changed);
        }
        (Some("array"), Value::Null) => return false,
        (Some("array"), Value::String(text)) if text.trim_start().starts_with('[') => {
            return false;
        }
        (Some("array"), single) => {
            let Some(items) = schema.get("items") else {
                return false;
            };
            let mut item = single.take();
            coerce(items, &mut item);
            Value::Array(vec![item])
        }
        (Some("number" | "integer"), Value::String(text))
            if !text.is_empty() && text.trim() == text =>
        {
            match SemanticJsonV1::parse(text) {
                Ok(parsed) => match parsed.value().as_ref() {
                    Value::Number(number) => Value::Number(number.clone()),
                    _ => return false,
                },
                Err(_) => return false,
            }
        }
        (Some("boolean"), Value::String(text)) => match text.as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => return false,
        },
        _ => return false,
    };
    *value = replacement;
    true
}

fn invalid(message: &'static str) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidDefinition, message)
}
// Validation remains owned by the model schema. This diagnostic only names
// a declared numeric constraint, never the submitted value or sibling input.
fn numeric_bound_hint(schema: &Value, input: &Value) -> Option<String> {
    for (name, property) in schema.get("properties")?.as_object()? {
        let Some(value) = input.get(name).and_then(Value::as_f64) else {
            continue;
        };
        if name.len() > 64
            || !name
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
        {
            continue;
        }
        for (keyword, relation) in [("minimum", "at least"), ("maximum", "at most")] {
            let Some(bound) = property.get(keyword) else {
                continue;
            };
            let Some(limit) = bound.as_f64() else {
                continue;
            };
            if (keyword == "minimum" && value < limit) || (keyword == "maximum" && value > limit) {
                return Some(format!(
                    "tool input rejected: {name} must be {relation} {bound}; no tool was dispatched"
                ));
            }
        }
    }
    None
}

fn arguments(message: impl AsRef<str>) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidArguments, message)
}
fn resource(message: &'static str) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::ResourceLimit, message)
}

/// One closed JSON Schema object with exactly the named required properties.
///
/// Every tool schema in the workspace is this shape: an object, a closed
/// property set, an explicit required list, and no additional properties. It
/// lives here rather than with any one pack because the packs, the
/// compositions and the marker definitions all write it.
#[allow(
    clippy::needless_pass_by_value,
    reason = "callers construct owned JSON objects that become part of the returned schema"
)]
#[must_use]
pub fn object_schema(properties: Value, required: &[&str]) -> Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests;
