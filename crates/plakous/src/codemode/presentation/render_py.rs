//! The Python `exec` description and the bootstrap of async tool wrappers
//! a Python session runs before its first cell.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::text::{DECLARATIONS_HEADER, PYTHON_BODY, source_sentence};
use super::{CatalogInput, CatalogReturns, CatalogTool};
use crate::codemode::{PythonBinding, PythonBootstrap, PythonInput};

fn render_python_type(schema: &Value) -> String {
    let Some(object) = schema.as_object() else {
        return "object".to_owned();
    };
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        let literals = values
            .iter()
            .map(|value| serde_json::to_string(value).unwrap_or_else(|_| "object".to_owned()))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("Literal[{literals}]");
    }
    match object.get("type").and_then(Value::as_str) {
        Some("string") => "str".to_owned(),
        Some("integer") => "int".to_owned(),
        Some("number") => "float".to_owned(),
        Some("boolean") => "bool".to_owned(),
        Some("null") => "None".to_owned(),
        Some("array") => object.get("items").map_or_else(
            || "list".to_owned(),
            |items| format!("list[{}]", render_python_type(items)),
        ),
        Some("object") | None
            if object.contains_key("properties") || object.contains_key("additionalProperties") =>
        {
            render_python_dict_type(object)
        }
        _ => "object".to_owned(),
    }
}

fn render_python_dict_type(object: &serde_json::Map<String, Value>) -> String {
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
            let comment = schema
                .as_object()
                .and_then(|property| property.get("description"))
                .and_then(Value::as_str)
                .map_or_else(String::new, |description| format!("  # {description}"));
            format!(
                "  \"{name}\"{optional}: {},{comment}",
                render_python_type(schema)
            )
        })
        .collect::<Vec<_>>();
    if fields.is_empty() {
        "dict".to_owned()
    } else {
        format!("{{\n{}\n}}", fields.join("\n"))
    }
}

/// Maps a tool name to the Python identifier its wrapper is defined as.
#[must_use]
pub fn normalize_python_identifier(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len() + 1);
    for (index, character) in name.chars().enumerate() {
        let valid = character == '_' || character.is_ascii_alphanumeric();
        if index == 0 && character.is_ascii_digit() {
            normalized.push('_');
        }
        normalized.push(if valid { character } else { '_' });
    }
    if PYTHON_KEYWORDS.contains(&normalized.as_str()) {
        normalized.push('_');
    }
    normalized
}

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// The Python `exec` description over `tools`, in catalog order; `custom`
/// when `exec` takes raw source.
#[must_use]
pub fn python_exec_description(tools: &[CatalogTool], custom: bool) -> String {
    let declarations = tools
        .iter()
        .map(|tool| {
            format!(
                "- {}: {}\n  {}",
                tool.name,
                tool.description,
                tool_signature(tool)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Run Python. {} {PYTHON_BODY}{DECLARATIONS_HEADER}{declarations}",
        source_sentence(custom, false)
    )
}

/// The Python type a nested call returns.
fn return_type(returns: &CatalogReturns) -> String {
    match returns {
        CatalogReturns::Text => "str".to_owned(),
        CatalogReturns::Json(Some(schema)) => render_python_type(schema),
        CatalogReturns::Json(None) => "object".to_owned(),
        CatalogReturns::Content | CatalogReturns::Framed => "str | dict".to_owned(),
    }
}

fn tool_signature(tool: &CatalogTool) -> String {
    let result = return_type(&tool.returns);
    match tool.input {
        CatalogInput::Search => {
            return format!("async def tools.search(query: str = \"\") -> {result}");
        }
        CatalogInput::Call => {
            return format!("async def tools.call(name: str, args: dict = {{}}) -> {result}");
        }
        CatalogInput::Text | CatalogInput::Structured(_) => {}
    }
    let parameters = if let CatalogInput::Structured(schema) = &tool.input {
        let schema = Some(schema);
        let required = schema
            .and_then(|schema| schema.get("required"))
            .and_then(Value::as_array);
        let properties = schema
            .and_then(|schema| schema.get("properties"))
            .and_then(Value::as_object);
        let fields = properties
            .into_iter()
            .flatten()
            .map(|(name, property)| {
                let suffix = if required
                    .is_some_and(|fields| fields.iter().any(|field| field.as_str() == Some(name)))
                {
                    ""
                } else {
                    " = ..."
                };
                format!("{name}: {}{suffix}", render_python_type(property))
            })
            .collect::<Vec<_>>();
        if fields.is_empty() {
            String::new()
        } else {
            format!("*, {}", fields.join(", "))
        }
    } else {
        "*, arguments: str".to_owned()
    };
    format!(
        "async def {}({parameters}) -> {result}",
        normalize_python_identifier(&tool.name)
    )
}

const HELP_PRELUDE: &str = "\
_plakous_host_builtin_help = help\n\
_plakous_host_help_entries = []\n\
def help(obj):\n    for tool, signature in _plakous_host_help_entries:\n        if obj is tool:\n            print(signature)\n            return\n    return _plakous_host_builtin_help(obj)\n";

pub(super) fn add_help(source: &mut String, entries: &[(String, String)]) -> Result<(), String> {
    use std::fmt::Write as _;
    source.push_str(HELP_PRELUDE);
    for (name, signature) in entries {
        // Only signature text becomes a string literal; tool names are checked
        // identifiers (or fixed names in the SDK catalog).
        let literal = serde_json::to_string(signature).map_err(|error| error.to_string())?;
        let _ = writeln!(
            source,
            "_plakous_host_help_entries.append(({name}, {literal}))"
        );
        if source.len() > MAX_BOOTSTRAP_BYTES {
            return Err("Python tool bootstrap exceeds 64 KiB".into());
        }
    }
    Ok(())
}
const HOST_PREFIX: &str = "_plakous_host_";
const MAX_BINDINGS: usize = 64;
const MAX_BOOTSTRAP_BYTES: usize = 65_536;
const KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

struct BootstrapTool {
    pub tool_name: String,
    pub input_kind: PythonInput,
    pub signature: String,
}

/// The bootstrap that defines one coroutine per tool, or `None` for an empty
/// catalog, which needs none.
fn bootstrap_bindings(
    bindings: BTreeMap<String, BootstrapTool>,
) -> Result<Option<PythonBootstrap>, String> {
    if bindings.len() > MAX_BINDINGS {
        return Err("Python tool catalog exceeds 64 bindings".into());
    }
    let mut source = String::new();
    let mut host = Vec::new();
    let mut help = Vec::new();
    for (index, (name, tool)) in bindings.into_iter().enumerate() {
        let mut bytes = name.bytes();
        let valid_start = bytes
            .next()
            .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic());
        if !valid_start
            || !bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
            || KEYWORDS.contains(&name.as_str())
            || matches!(name.as_str(), "asyncio" | "help" | "ToolError" | "tools")
            || name.starts_with(HOST_PREFIX)
        {
            return Err("Python tool name must be a non-reserved ASCII identifier".into());
        }
        // Validate before formatting: caller-supplied names never become
        // arbitrary Python source, nor an unbounded bootstrap allocation.
        if name.len() > MAX_BOOTSTRAP_BYTES {
            return Err("Python tool bootstrap exceeds 64 KiB".into());
        }
        let private_name = format!("{HOST_PREFIX}{index}");
        let definition = format!(
            "async def {name}(*args, **kwargs):\n    return await {private_name}(*args, **kwargs)\n"
        );
        if source.len().saturating_add(definition.len()) > MAX_BOOTSTRAP_BYTES {
            return Err("Python tool bootstrap exceeds 64 KiB".into());
        }
        source.push_str(&definition);
        help.push((name, tool.signature));
        host.push(PythonBinding {
            function: private_name,
            tool: tool.tool_name,
            input: tool.input_kind,
        });
    }
    if !help.is_empty() {
        add_help(&mut source, &help)?;
    }
    Ok((!host.is_empty()).then_some(PythonBootstrap {
        source,
        bindings: host,
    }))
}

/// The bounded bootstrap of one async wrapper per tool in `tools`, keyed by
/// normalized Python name; `None` for an empty catalog.
///
/// # Errors
/// Rejects reserved/invalid Python exports and catalog or source bounds.
pub fn python_bootstrap(tools: &[CatalogTool]) -> Result<Option<PythonBootstrap>, String> {
    let mut bindings = BTreeMap::new();
    for tool in tools {
        if matches!(tool.input, CatalogInput::Search | CatalogInput::Call) {
            continue;
        }
        let name = normalize_python_identifier(&tool.name);
        if let Some(earlier) = bindings
            .get(&name)
            .map(|earlier: &BootstrapTool| &earlier.tool_name)
        {
            return Err(format!(
                "tools {earlier} and {} both take the Python name {name}",
                tool.name
            ));
        }
        bindings.insert(
            name,
            BootstrapTool {
                tool_name: tool.name.clone(),
                input_kind: if tool.input == CatalogInput::Text {
                    PythonInput::String
                } else {
                    PythonInput::Dictionary
                },
                signature: tool_signature(tool),
            },
        );
    }
    let namespace = python_tools_namespace(tools.iter().filter_map(|tool| match tool.input {
        CatalogInput::Search | CatalogInput::Call => Some((&tool.input, tool.name.as_str())),
        CatalogInput::Text | CatalogInput::Structured(_) => None,
    }));
    let bootstrap = bootstrap_bindings(bindings)?;
    Ok(match (bootstrap, namespace) {
        (bootstrap, None) => bootstrap,
        (None, Some(namespace)) => Some(namespace),
        (Some(mut bootstrap), Some(namespace)) => {
            bootstrap.source.push_str(&namespace.source);
            bootstrap.bindings.extend(namespace.bindings);
            Some(bootstrap)
        }
    })
}

/// The Python `tools` namespace over the deferred catalog's nested tools,
/// given as `(input, tool name)`: `await tools.search(query)` and
/// `await tools.call(name, args)`, whose `args` dictionary goes as JSON text.
/// `None` when neither is nested.
pub(crate) fn python_tools_namespace<'a>(
    tools: impl Iterator<Item = (&'a CatalogInput, &'a str)>,
) -> Option<PythonBootstrap> {
    use std::fmt::Write as _;

    let mut source = String::new();
    let mut bindings = Vec::new();
    for (input, tool) in tools {
        let (method, call) = match input {
            CatalogInput::Search => (
                "search(self, query=\"\")",
                "_plakous_host_search(query=query)",
            ),
            CatalogInput::Call => (
                "call(self, name, args=None)",
                "_plakous_host_call(name=name, arguments=_plakous_host_json.dumps({} if args is None else args))",
            ),
            CatalogInput::Text | CatalogInput::Structured(_) => continue,
        };
        let _ = write!(
            source,
            "    async def {method}:\n        return await {call}\n"
        );
        bindings.push(PythonBinding {
            function: call.split('(').next().unwrap_or_default().to_owned(),
            tool: tool.to_owned(),
            input: PythonInput::Dictionary,
        });
    }
    (!bindings.is_empty()).then(|| PythonBootstrap {
        source: format!(
            "import json as _plakous_host_json\nclass _plakous_host_Tools:\n{source}tools = _plakous_host_Tools()\n"
        ),
        bindings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool() -> BootstrapTool {
        BootstrapTool {
            tool_name: "tool".into(),
            input_kind: PythonInput::Dictionary,
            signature: "async def tool() -> str".into(),
        }
    }

    #[test]
    fn two_tools_that_normalize_to_one_python_name_are_refused() {
        let named = |name: &str| CatalogTool {
            name: name.to_owned(),
            description: String::new(),
            input: CatalogInput::Text,
            returns: CatalogReturns::Text,
        };
        let Err(refused) = python_bootstrap(&[named("mcp__a-b"), named("mcp__a_b")]) else {
            panic!("two tools that take one Python name were accepted");
        };
        assert_eq!(
            refused,
            "tools mcp__a-b and mcp__a_b both take the Python name mcp__a_b"
        );
        assert!(python_bootstrap(&[named("mcp__a-b"), named("mcp__a_c")]).is_ok());
    }

    #[test]
    fn invalid_exports_cannot_inject_source_or_replace_private_bindings() {
        for name in [
            "",
            "await",
            "1tool",
            "tool-name",
            "tool():\n    print('injected')\nasync def other",
            "_plakous_host_0",
            "_plakous_host_anything",
            "tøøl",
        ] {
            assert!(bootstrap_bindings(BTreeMap::from([(name.into(), tool())])).is_err());
        }
    }

    #[test]
    fn bootstrap_bounds_apply_before_starting_a_worker() {
        let excess = (0..=MAX_BINDINGS)
            .map(|index| (format!("tool_{index}"), tool()))
            .collect();
        assert!(bootstrap_bindings(excess).is_err());
        assert!(
            bootstrap_bindings(BTreeMap::from([("x".repeat(MAX_BOOTSTRAP_BYTES), tool(),)]))
                .is_err()
        );
        let aggregate = (0..MAX_BINDINGS)
            .map(|index| {
                (
                    format!(
                        "tool_{index}_{}",
                        "x".repeat(MAX_BOOTSTRAP_BYTES / MAX_BINDINGS)
                    ),
                    tool(),
                )
            })
            .collect();
        assert!(bootstrap_bindings(aggregate).is_err());
    }

    #[test]
    fn empty_catalog_needs_no_bootstrap() -> Result<(), String> {
        assert_eq!(bootstrap_bindings(BTreeMap::new())?, None);
        Ok(())
    }
}
