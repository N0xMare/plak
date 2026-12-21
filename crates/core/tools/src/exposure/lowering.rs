//! Lowering of projected tool arguments into canonical tool invocations.

use plakous_model::{ProjectedToolPresentationV2, SemanticJsonV1};
use serde_json::{Map, Value, json};

use super::map::registration_error;
use super::projection::{
    CanonicalProcessOperationV2, ToolProjectionExposureV2, ToolProjectionLoweringV2,
};
use crate::capabilities::PROCESS_OBSERVATION_BYTES;
use crate::{ExecutionEnvironment, ToolRuntimeError, ToolRuntimeErrorKind};

pub(super) fn placeholder_for(schema: &Value) -> Result<Value, ToolRuntimeError> {
    build_placeholder(
        schema,
        1,
        &mut SemanticJsonV1::maximum_nodes(),
        &mut SemanticJsonV1::maximum_bytes(),
    )
}

// Charge every copy of an array's element before allocating even the first
// string. The final instance parser checks JSON punctuation and escaping too.
fn build_placeholder(
    schema: &Value,
    copies: usize,
    nodes: &mut usize,
    bytes: &mut usize,
) -> Result<Value, ToolRuntimeError> {
    let over_budget = || registration_error("projection placeholder exceeds semantic JSON limits");
    *nodes = nodes.checked_sub(copies).ok_or_else(over_budget)?;
    let mut charge_string = |len: usize| {
        if len > SemanticJsonV1::maximum_string_bytes() {
            return Err(over_budget());
        }
        *bytes = bytes
            .checked_sub(len.saturating_mul(copies))
            .ok_or_else(over_budget)?;
        Ok(())
    };
    if let Some(value) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|values| values.first())
    {
        if let Some(text) = value.as_str() {
            charge_string(text.len())?;
        }
        return Ok(value.clone());
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            let len = usize::try_from(schema.get("minLength").and_then(Value::as_u64).unwrap_or(0))
                .map_err(|_| over_budget())?;
            charge_string(len)?;
            Ok(Value::String("x".repeat(len)))
        }
        Some("integer" | "number") => Ok(schema
            .get("minimum")
            .or_else(|| {
                schema
                    .get("maximum")
                    .filter(|value| value.as_f64().is_some_and(|n| n < 0.0))
            })
            .cloned()
            .unwrap_or(Value::from(0))),
        Some("boolean") => Ok(Value::Bool(false)),
        Some("array") => {
            let min_items = schema
                .get("minItems")
                .and_then(json_positive_u64)
                .unwrap_or(0);
            if min_items == 0 {
                return Ok(Value::Array(Vec::new()));
            }
            let count = usize::try_from(min_items)
                .map_err(|_| registration_error("projection array bound is not portable"))?;
            let items = schema
                .get("items")
                .ok_or_else(|| registration_error("projection schema type is unsupported"))?;
            let element = build_placeholder(
                items,
                copies.checked_mul(count).ok_or_else(over_budget)?,
                nodes,
                bytes,
            )?;
            Ok(Value::Array(vec![element; count]))
        }
        Some("object") => {
            let mut object = Map::new();
            for name in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let property = schema
                    .get("properties")
                    .and_then(|properties| properties.get(name))
                    .ok_or_else(|| registration_error("projection schema type is unsupported"))?;
                *bytes = bytes
                    .checked_sub(name.len().saturating_mul(copies))
                    .ok_or_else(over_budget)?;
                object.insert(
                    name.to_owned(),
                    build_placeholder(property, copies, nodes, bytes)?,
                );
            }
            Ok(Value::Object(object))
        }
        _ => Err(registration_error("projection schema type is unsupported")),
    }
}

fn json_u64(value: &Value) -> Option<u64> {
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    let raw = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => return None,
    };
    raw.parse::<u64>().ok().or_else(|| {
        raw.trim_end_matches('0')
            .trim_end_matches('.')
            .parse::<u64>()
            .ok()
    })
}

fn json_positive_u64(value: &Value) -> Option<u64> {
    json_u64(value).filter(|number| *number >= 1)
}

/// The shortest first observation of a started process. A `timeout: 0` start
/// observes this long before it reports the process running in the
/// background, so a process that exits at once still reports its result.
pub const PROCESS_MIN_YIELD_MS: u64 = 250;
/// Upper bound of one process observation; longer requests are clamped.
pub const PROCESS_MAX_YIELD_MS: u64 = 600_000;

/// `process_wait` without `timeout` awaits as long as `wait_agents` does.
const PROCESS_WAIT_DEFAULT_TIMEOUT_MS: u64 = 300_000;
/// Every await clamps to one hour.
const PROCESS_WAIT_MAX_TIMEOUT_MS: u64 = 3_600_000;

/// A process id as `bash` returned it: its nonzero `session_id`. Anything
/// else is refused before any effect, without claiming to know what it
/// names: `process_wait` and `process_stop` cover processes; agent tools
/// cover agents.
fn process_id(value: &Value) -> Result<u64, ToolRuntimeError> {
    value
        .as_u64()
        .filter(|number| (1..=u64::from(u32::MAX)).contains(number))
        .ok_or_else(|| {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Policy,
                format!("id `{value}` is not a session_id returned by bash"),
            )
        })
}

fn capability_operation(
    entry: &ToolProjectionExposureV2,
) -> Result<CanonicalProcessOperationV2, ToolRuntimeError> {
    entry
        .canonical_operations
        .keys()
        .copied()
        .next()
        .ok_or_else(|| registration_error("projection capability binding is empty"))
}

// Keep the canonical input contract's wire shape after lowering. A UTF-8
// projection is raw text, while structured projections are semantic JSON.
pub(super) enum LoweredProjectionArguments {
    Utf8(String),
    Structured(SemanticJsonV1),
}

impl LoweredProjectionArguments {
    pub(super) fn into_request_arguments(self) -> Result<String, ToolRuntimeError> {
        match self {
            Self::Utf8(text) => Ok(text),
            Self::Structured(json) => std::str::from_utf8(json.canonical_bytes())
                .map(str::to_owned)
                .map_err(|_| registration_error("canonical projection arguments are not UTF-8")),
        }
    }
}

pub(super) fn lower_projection(
    entry: &ToolProjectionExposureV2,
    projected: &Value,
    environment: Option<&ExecutionEnvironment>,
) -> Result<(CanonicalProcessOperationV2, LoweredProjectionArguments), ToolRuntimeError> {
    if matches!(
        entry.presentation(),
        ProjectedToolPresentationV2::CustomUtf8 { .. }
    ) {
        let Value::String(text) = projected else {
            return Err(registration_error(
                "custom projection did not validate as UTF-8 text",
            ));
        };
        if entry.lowering != ToolProjectionLoweringV2::CanonicalPassthrough {
            return Err(registration_error(
                "custom projection has no UTF-8 lowering",
            ));
        }
        return Ok((
            capability_operation(entry)?,
            LoweredProjectionArguments::Utf8(text.clone()),
        ));
    }
    let mut arguments = entry
        .defaults
        .value()
        .as_object()
        .cloned()
        .ok_or_else(|| registration_error("projection defaults are not an object"))?;
    for (name, value) in projected
        .as_object()
        .ok_or_else(|| registration_error("projected input is not an object"))?
    {
        arguments.insert(name.clone(), value.clone());
    }
    let argument = |name: &str| arguments.get(name).cloned().unwrap_or(Value::Null);
    let (operation, canonical) = match entry.lowering {
        ToolProjectionLoweringV2::Bash => {
            // `timeout` is seconds and only an observation bound: omitted is
            // the bound foreground budget, 0 starts in the background.
            let timeout = arguments.get("timeout").and_then(json_u64);
            let yield_time_ms = match timeout {
                Some(0) => PROCESS_MIN_YIELD_MS,
                Some(seconds) => seconds
                    .saturating_mul(1000)
                    .clamp(PROCESS_MIN_YIELD_MS, PROCESS_MAX_YIELD_MS),
                None => environment.map_or(30_000, |environment| {
                    environment.config().limits().foreground_seconds() * 1000
                }),
            };
            let hint_source = match timeout {
                Some(0) => "background",
                Some(_) => "model_hint",
                None => "default",
            };
            (
                CanonicalProcessOperationV2::Start,
                json!({
                    "command": argument("command"),
                    "workdir": ".",
                    "login": false,
                    "tty": false,
                    "keep_stdin_open": false,
                    "yield_time_ms": yield_time_ms,
                    "max_output_bytes": PROCESS_OBSERVATION_BYTES,
                    "hint_source": hint_source,
                }),
            )
        }
        ToolProjectionLoweringV2::ProcessWait => {
            let mut wait = json!({
                "wake": "any",
                "yield_time_ms": arguments
                    .get("timeout")
                    .and_then(json_u64)
                    .map_or(PROCESS_WAIT_DEFAULT_TIMEOUT_MS, |seconds| {
                        seconds.saturating_mul(1000)
                    })
                    .min(PROCESS_WAIT_MAX_TIMEOUT_MS),
                "max_output_bytes": PROCESS_OBSERVATION_BYTES,
                "max_output_records": 256,
            });
            if let Some(ids) = arguments.get("ids").and_then(Value::as_array) {
                wait["session_ids"] = ids
                    .iter()
                    .map(process_id)
                    .collect::<Result<Vec<_>, _>>()?
                    .into();
            }
            (CanonicalProcessOperationV2::Poll, wait)
        }
        ToolProjectionLoweringV2::ProcessStop => (
            CanonicalProcessOperationV2::Terminate,
            json!({"session_id": process_id(arguments.get("id").unwrap_or(&Value::Null))?}),
        ),
        ToolProjectionLoweringV2::Read => {
            let mut read = Map::new();
            read.insert("path".to_owned(), argument("path"));
            if let Some(offset) = arguments.get("offset").and_then(json_positive_u64) {
                read.insert("offset".to_owned(), Value::from(offset));
            }
            // The canonical page holds at most 2000 lines; a larger `limit`
            // reads that page and says where to continue.
            let limit = arguments
                .get("limit")
                .and_then(json_positive_u64)
                .unwrap_or(2000)
                .min(2000);
            read.insert("limit".to_owned(), Value::from(limit));
            (capability_operation(entry)?, Value::Object(read))
        }
        ToolProjectionLoweringV2::CanonicalPassthrough => (
            capability_operation(entry)?,
            Value::Object(arguments.clone()),
        ),
    };
    if !entry.canonical_operations.contains_key(&operation) {
        return Err(registration_error(
            "projection lowering selected an unenrolled canonical operation",
        ));
    }
    let canonical = SemanticJsonV1::from_value(canonical).map_err(|error| {
        ToolRuntimeError::from_sensitive_source(
            ToolRuntimeErrorKind::InvalidArguments,
            "projected input could not be lowered canonically",
            &error,
        )
    })?;
    Ok((operation, LoweredProjectionArguments::Structured(canonical)))
}
