//! Freezing the selected tools of one server's listing.

use std::collections::BTreeMap;
use std::sync::Arc;

use plakous_model::{Digest, DigestDomain, ToolName};
use plakous_tools::McpServerName;
use serde_json::Value;

use super::error::{McpError, McpErrorKind};
use super::lowering::lower_input_schema;
use super::naming::exposed_tool_name;
use super::protocol::McpTool;
use super::record::{MAX_DESCRIPTION_BYTES, McpToolRecord};

const DESCRIPTION_CUT_MARKER: &str = " [description truncated]";

/// Which listed tools a template selects from one server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum McpToolSelection {
    /// Every allowed tool; one without a portable schema is omitted with a
    /// notice.
    All,
    /// Exactly these MCP tool names, in this order; any that is missing,
    /// not allowed or not lowerable refuses the bind.
    Named(Vec<String>),
}

/// The frozen selection of one server, with notices for omitted tools.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrozenMcpListing {
    records: Vec<McpToolRecord>,
    notices: Vec<String>,
}

impl FrozenMcpListing {
    /// Filters `tools` by `allowlist` and `selection`, then lowers, names and
    /// freezes each selected tool.
    ///
    /// # Errors
    ///
    /// Refuses a named tool that is missing, disallowed or unlowerable, and
    /// two selected tools whose exposed names collide.
    pub fn freeze(
        server: &McpServerName,
        tools: &[McpTool],
        allowlist: Option<&[String]>,
        selection: &McpToolSelection,
    ) -> Result<Self, McpError> {
        let refuse = |message: String| McpError::new(McpErrorKind::Selection, message);
        let allows = |name: &str| allowlist.is_none_or(|names| names.iter().any(|n| n == name));
        let selected = match selection {
            McpToolSelection::All => tools.iter().filter(|tool| allows(&tool.name)).collect(),
            McpToolSelection::Named(names) => names
                .iter()
                .map(|name| {
                    if !allows(name) {
                        return Err(refuse(format!(
                            "mcp tool {server}/{name} is not in the server's allowlist"
                        )));
                    }
                    tools
                        .iter()
                        .find(|tool| &tool.name == name)
                        .ok_or_else(|| refuse(format!("mcp server {server} has no tool {name}")))
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        let (mut records, mut notices) = (Vec::new(), Vec::new());
        let mut exposed: BTreeMap<ToolName, String> = BTreeMap::new();
        for tool in selected {
            let input_schema = match lower_input_schema(&tool.input_schema) {
                Ok(schema) => schema,
                Err(refusal) => {
                    let line = format!("mcp tool {server}/{}: {refusal}", tool.name);
                    if matches!(selection, McpToolSelection::Named(_)) {
                        return Err(refuse(line));
                    }
                    notices.push(format!("{line}; omitted"));
                    continue;
                }
            };
            let exposed_name = exposed_tool_name(server, &tool.name)?;
            if let Some(previous) = exposed.insert(exposed_name.clone(), tool.name.clone()) {
                return Err(refuse(format!(
                    "mcp tools {server}/{previous} and {server}/{} both expose as {}",
                    tool.name,
                    exposed_name.as_str()
                )));
            }
            let fallback = format!("{} (mcp server {server})", tool.name);
            let description = tool
                .description
                .as_deref()
                .filter(|description| !description.trim().is_empty())
                .unwrap_or(&fallback);
            records.push(McpToolRecord {
                server: server.clone(),
                mcp_name: Arc::from(tool.name.as_str()),
                exposed_name,
                description: Arc::from(bounded_description(description)),
                input_schema,
                annotations: tool.annotations.clone(),
                definition_digest: listed_tool_digest(server, tool)?,
            });
        }
        Ok(Self { records, notices })
    }

    /// Returns the selected tools in presentation order.
    #[must_use]
    pub fn records(&self) -> &[McpToolRecord] {
        &self.records
    }

    /// Returns one operator line per tool a wildcard selection omitted.
    #[must_use]
    pub fn notices(&self) -> &[String] {
        &self.notices
    }
}

/// The digest of one listed tool's name, description and input schema.
pub(crate) fn listed_tool_digest(
    server: &McpServerName,
    tool: &McpTool,
) -> Result<Digest, McpError> {
    let mut document = serde_json::Map::new();
    document.insert("name".into(), Value::String(tool.name.clone()));
    if let Some(description) = &tool.description {
        document.insert("description".into(), Value::String(description.clone()));
    }
    document.insert(
        "inputSchema".into(),
        Value::Object(tool.input_schema.clone()),
    );
    let mut canonical = Vec::new();
    write_canonical(&Value::Object(document), &mut canonical);
    Digest::sha256(
        DigestDomain::ToolDefinition,
        1,
        &[
            b"plakous-mcp/listed-tool",
            server.as_str().as_bytes(),
            &canonical,
        ],
    )
    .map_err(|error| {
        McpError::with_source(
            McpErrorKind::Listing,
            format!("mcp server {server} tool digest failed"),
            error,
        )
    })
}

/// Sorted-key compact JSON, independent of the map's insertion order.
fn write_canonical(value: &Value, output: &mut Vec<u8>) {
    match value {
        Value::Object(object) => {
            output.push(b'{');
            let mut entries = object.iter().collect::<Vec<_>>();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index > 0 {
                    output.push(b',');
                }
                write_canonical(&Value::String(key.clone()), output);
                output.push(b':');
                write_canonical(value, output);
            }
            output.push(b'}');
        }
        Value::Array(values) => {
            output.push(b'[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(b',');
                }
                write_canonical(value, output);
            }
            output.push(b']');
        }
        scalar => output.extend_from_slice(scalar.to_string().as_bytes()),
    }
}

fn bounded_description(description: &str) -> String {
    if description.len() <= MAX_DESCRIPTION_BYTES {
        return description.to_owned();
    }
    let mut end = MAX_DESCRIPTION_BYTES - DESCRIPTION_CUT_MARKER.len();
    while !description.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{DESCRIPTION_CUT_MARKER}", &description[..end])
}
