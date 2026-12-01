//! Modern Streamable HTTP mirrors derived only from the request and the
//! server's validated raw schema.

use std::collections::HashSet;

use base64::Engine as _;
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};

use super::protocol::{Error, Params};

pub(super) struct Routing(Vec<Mirror>);

struct Mirror {
    path: Vec<String>,
    header: HeaderName,
    kind: Primitive,
    required: bool,
}

enum Primitive {
    String,
    Integer,
    Boolean,
}

impl Routing {
    pub(super) fn validate(
        schema: &Map<String, Value>,
        configured: &HeaderMap,
    ) -> Result<Self, Error> {
        let mut route = Self(Vec::new());
        route.visit(
            schema,
            &mut Vec::new(),
            &mut HashSet::new(),
            configured,
            false,
        )?;
        Ok(route)
    }

    fn visit(
        &mut self,
        schema: &Map<String, Value>,
        path: &mut Vec<String>,
        seen: &mut HashSet<HeaderName>,
        configured: &HeaderMap,
        required: bool,
    ) -> Result<(), Error> {
        if let Some(annotation) = schema.get("x-mcp-header") {
            let name = annotation
                .as_str()
                .filter(|name| !name.is_empty() && name.len() <= 128)
                .ok_or(Error::Protocol)?;
            let header = HeaderName::from_bytes(format!("mcp-param-{name}").as_bytes())
                .map_err(|_| Error::Protocol)?;
            if path.is_empty()
                || self.0.len() >= 64
                || configured.contains_key(&header)
                || !seen.insert(header.clone())
            {
                return Err(Error::Protocol);
            }
            let kind = match schema.get("type").and_then(Value::as_str) {
                Some("string") => Primitive::String,
                Some("integer") => Primitive::Integer,
                Some("boolean") => Primitive::Boolean,
                _ => return Err(Error::Protocol),
            };
            self.0.push(Mirror {
                path: path.clone(),
                header,
                kind,
                required,
            });
        }
        for (key, value) in schema {
            match key.as_str() {
                "properties" => {
                    if let Some(properties) = value.as_object() {
                        for (property, child) in properties {
                            if let Some(child) = child.as_object() {
                                path.push(property.clone());
                                let required = schema
                                    .get("required")
                                    .and_then(Value::as_array)
                                    .is_some_and(|items| {
                                        items.iter().any(|item| item.as_str() == Some(property))
                                    });
                                self.visit(child, path, seen, configured, required)?;
                                path.pop();
                            }
                        }
                    }
                }
                "default" | "const" | "enum" | "examples" | "x-mcp-header" => {}
                "$defs" | "definitions" | "dependentSchemas" | "patternProperties" => {
                    if value
                        .as_object()
                        .is_some_and(|map| map.values().any(off_chain))
                    {
                        return Err(Error::Protocol);
                    }
                }
                _ if off_chain(value) => return Err(Error::Protocol),
                _ => {}
            }
        }
        Ok(())
    }
}

fn off_chain(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields.contains_key("x-mcp-header")
                || fields.iter().any(|(key, value)| {
                    !matches!(key.as_str(), "default" | "const" | "enum" | "examples")
                        && off_chain(value)
                })
        }
        Value::Array(items) => items.iter().any(off_chain),
        _ => false,
    }
}

pub(super) fn headers(
    method: &'static str,
    params: &Params<'_>,
    routing: Option<&Routing>,
) -> Result<HeaderMap, Error> {
    let mut headers = HeaderMap::new();
    headers.insert("mcp-method", HeaderValue::from_static(method));
    if let Some(name) = params.name.or(params.uri) {
        headers.insert("mcp-name", encode(name)?);
    }
    if let Some(routing) = routing {
        for mirror in &routing.0 {
            let Some((field, ancestors)) = mirror.path.split_last() else {
                return Err(Error::NotSent);
            };
            let value = if let Some((first, rest)) = ancestors.split_first() {
                let Some(parent) = params
                    .arguments
                    .and_then(|args| args.get(first))
                    .and_then(|value| rest.iter().try_fold(value, |current, key| current.get(key)))
                else {
                    continue;
                };
                parent.get(field)
            } else {
                params.arguments.and_then(|args| args.get(field))
            };
            let Some(value) = value else {
                if mirror.required {
                    return Err(Error::NotSent);
                }
                continue;
            };
            let value = match (&mirror.kind, value) {
                (Primitive::String, Value::String(text)) => encode(text)?,
                (Primitive::Integer, Value::Number(number)) => {
                    const MAX_SAFE: u64 = (1 << 53) - 1;
                    let int = number
                        .as_i64()
                        .filter(|n| n.unsigned_abs() <= MAX_SAFE)
                        .ok_or(Error::NotSent)?;
                    encode(&int.to_string())?
                }
                (Primitive::Boolean, Value::Bool(value)) => {
                    encode(if *value { "true" } else { "false" })?
                }
                _ => return Err(Error::NotSent),
            };
            headers.insert(mirror.header.clone(), value);
        }
    }
    Ok(headers)
}

fn encode(value: &str) -> Result<HeaderValue, Error> {
    if value.len() > 16 * 1024 {
        return Err(Error::NotSent);
    }
    let mut header = if value.starts_with(' ')
        || value.ends_with(' ')
        || !value.bytes().all(|b| (0x20..=0x7e).contains(&b))
        || (value.starts_with("=?base64?") && value.ends_with("?="))
    {
        HeaderValue::from_str(&format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(value)
        ))
    } else {
        HeaderValue::from_str(value)
    }
    .map_err(|_| Error::NotSent)?;
    header.set_sensitive(true);
    Ok(header)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn mirrors_use_static_paths_safe_primitives_and_sensitive_sentinels() -> Result<(), Error> {
        let schema = json!({
            "type":"object", "required":["tenant"], "properties": {
                "tenant": {"type":"string","x-mcp-header":"Task-Tenant"},
                "nested": {"type":"object","properties":{
                    "limit": {"type":"integer","x-mcp-header":"Limit"}
                }}
            }
        });
        let route = Routing::validate(
            schema.as_object().ok_or(Error::Protocol)?,
            &HeaderMap::new(),
        )?;
        let arguments = json!({"tenant":" café ", "nested":{"limit":9_007_199_254_740_991_i64}});
        let params = Params {
            name: Some("=?base64?x?="),
            arguments: arguments.as_object(),
            ..Params::default()
        };
        let mirrored = headers("tools/call", &params, Some(&route))?;
        assert_eq!(mirrored["mcp-method"], "tools/call");
        assert_eq!(mirrored["mcp-name"], "=?base64?PT9iYXNlNjQ/eD89?=");
        assert_eq!(mirrored["mcp-param-task-tenant"], "=?base64?IGNhZsOpIA==?=");
        assert_eq!(mirrored["mcp-param-limit"], "9007199254740991");
        assert!(mirrored["mcp-name"].is_sensitive());
        assert!(mirrored["mcp-param-task-tenant"].is_sensitive());
        assert!(headers("tools/call", &Params::default(), Some(&route)).is_err());

        let mut operator = HeaderMap::new();
        operator.insert(
            "mcp-param-task-tenant",
            HeaderValue::from_static("configured"),
        );
        assert!(Routing::validate(schema.as_object().ok_or(Error::Protocol)?, &operator).is_err());
        assert!(Routing::validate(json!({
            "properties":{"x":{"type":"string","x-mcp-header":"a"},"y":{"type":"boolean","x-mcp-header":"A"}}
        }).as_object().ok_or(Error::Protocol)?, &HeaderMap::new()).is_err());
        assert!(
            Routing::validate(
                json!({
                    "items":{"type":"string","x-mcp-header":"a"}
                })
                .as_object()
                .ok_or(Error::Protocol)?,
                &HeaderMap::new()
            )
            .is_err()
        );
        Ok(())
    }
}
