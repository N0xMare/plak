//! The JavaScript `exec` description and its TypeScript declarations.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::text::{DECLARATIONS_HEADER, JAVASCRIPT_BODY, source_sentence};
use super::{CatalogInput, CatalogReturns, CatalogTool};

/// The type a cell receives for an image result.
const IMAGE_RESULT_TYPE: &str = "{ image_url: string; detail: string | null }";

fn render_schema_type(schema: &Value) -> String {
    let Some(object) = schema.as_object() else {
        return "unknown".to_owned();
    };
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .map(|value| serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_owned()))
            .collect::<Vec<_>>()
            .join(" | ");
    }
    match object.get("type").and_then(Value::as_str) {
        Some("string") => "string".to_owned(),
        Some("integer" | "number") => "number".to_owned(),
        Some("boolean") => "boolean".to_owned(),
        Some("null") => "null".to_owned(),
        Some("array") => object.get("items").map_or_else(
            || "unknown[]".to_owned(),
            |items| format!("Array<{}>", render_schema_type(items)),
        ),
        Some("object") | None
            if object.contains_key("properties") || object.contains_key("additionalProperties") =>
        {
            render_object_type(object)
        }
        _ => "unknown".to_owned(),
    }
}

fn render_object_type(object: &serde_json::Map<String, Value>) -> String {
    let empty = serde_json::Map::new();
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let has_descriptions = properties.values().any(|schema| {
        schema
            .as_object()
            .and_then(|property| property.get("description"))
            .is_some()
    });
    if has_descriptions {
        render_commented_object_type(object)
    } else {
        render_inline_object_type(object)
    }
}

fn render_inline_object_type(object: &serde_json::Map<String, Value>) -> String {
    let empty = serde_json::Map::new();
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required = object
        .get("required")
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<BTreeSet<_>>()
        });
    let mut properties = properties.iter().collect::<Vec<_>>();
    properties.sort_unstable_by_key(|(name, _)| *name);
    let fields = properties
        .into_iter()
        .map(|(name, schema)| {
            let optional = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            let rendered_name = if normalize_javascript_identifier(name) == *name {
                name.clone()
            } else {
                serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""))
            };
            format!("{rendered_name}{optional}: {};", render_schema_type(schema))
        })
        .collect::<Vec<_>>();
    if fields.is_empty() {
        "{}".to_owned()
    } else {
        format!("{{ {} }}", fields.join(" "))
    }
}

fn render_commented_object_type(object: &serde_json::Map<String, Value>) -> String {
    let empty = serde_json::Map::new();
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required = object
        .get("required")
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<BTreeSet<_>>()
        });
    let mut properties = properties.iter().collect::<Vec<_>>();
    properties.sort_unstable_by_key(|(name, _)| *name);
    let fields = properties
        .into_iter()
        .map(|(name, schema)| {
            let optional = if required.contains(name.as_str()) {
                ""
            } else {
                "?"
            };
            let rendered_name = if normalize_javascript_identifier(name) == *name {
                name.clone()
            } else {
                serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""))
            };
            let comment = schema
                .as_object()
                .and_then(|property| property.get("description"))
                .and_then(Value::as_str)
                .map_or_else(
                    || "  ".to_owned(),
                    |description| format!("  // {description}\n  "),
                );
            format!(
                "{comment}{rendered_name}{optional}: {};",
                render_schema_type(schema)
            )
        })
        .collect::<Vec<_>>();
    if fields.is_empty() {
        "{}".to_owned()
    } else {
        format!("{{\n{}\n}}", fields.join("\n"))
    }
}

/// Selects ordered JavaScript globals, retaining exact names on alias collisions.
#[must_use]
pub fn javascript_globals<'a>(names: impl Iterator<Item = &'a str> + Clone) -> Vec<String> {
    let mut claims: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for name in names.clone() {
        *claims.entry(name.to_owned()).or_default() += 1;
        let alias = normalize_javascript_identifier(name);
        if alias != name {
            *claims.entry(alias).or_default() += 1;
        }
    }
    names
        .map(|name| {
            let alias = normalize_javascript_identifier(name);
            if claims.get(&alias) == Some(&1) {
                alias
            } else {
                name.to_owned()
            }
        })
        .collect()
}

/// Maps a tool name to the JavaScript identifier a cell calls it by.
#[must_use]
pub fn normalize_javascript_identifier(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    for (index, character) in name.chars().enumerate() {
        let valid = if index == 0 {
            character == '_' || character == '$' || character.is_ascii_alphabetic()
        } else {
            character == '_' || character == '$' || character.is_ascii_alphanumeric()
        };
        normalized.push(if valid { character } else { '_' });
    }
    if normalized.is_empty() {
        normalized.push('_');
    }
    normalized
}

/// The TypeScript type a nested call resolves to.
pub(super) fn return_type(returns: &CatalogReturns) -> String {
    match returns {
        CatalogReturns::Text => "string".to_owned(),
        CatalogReturns::Json(Some(schema)) => render_schema_type(schema),
        CatalogReturns::Json(None) => "unknown".to_owned(),
        CatalogReturns::Content => format!("string | {IMAGE_RESULT_TYPE}"),
        CatalogReturns::Framed => {
            format!(
                "string | {{ untrusted_data: string; [key: string]: unknown }} | \
                 {{ text: string; images: Array<{IMAGE_RESULT_TYPE}> }}"
            )
        }
    }
}

/// The JavaScript `exec` description over `tools`, in catalog order;
/// `custom` when `exec` takes raw source.
#[must_use]
pub fn javascript_exec_description(tools: &[CatalogTool], custom: bool) -> String {
    let globals = javascript_globals(tools.iter().map(|tool| tool.name.as_str()));
    let declarations = tools
        .iter()
        .zip(globals)
        .map(|(tool, global)| {
            let member = if normalize_javascript_identifier(&global) == global {
                format!("tools.{global}")
            } else {
                format!("tools[{}]", json!(global))
            };
            let signature = match &tool.input {
                CatalogInput::Text => format!("{member}(input: string)"),
                CatalogInput::Structured(schema) => {
                    format!("{member}(args: {})", render_schema_type(schema))
                }
                CatalogInput::Search => format!("{member}(query?: string)"),
                CatalogInput::Call => {
                    format!("{member}(name: string, args?: Record<string, unknown>)")
                }
            };
            format!(
                "- {}: {}\n  {signature}: Promise<{}>",
                tool.name,
                tool.description,
                return_type(&tool.returns)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Run JavaScript. {} {JAVASCRIPT_BODY}{DECLARATIONS_HEADER}{declarations}",
        source_sentence(custom, true)
    )
}
