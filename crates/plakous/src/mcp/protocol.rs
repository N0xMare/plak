//! JSON-RPC 2.0 framing and the MCP messages the client uses.

use serde::Deserialize;
use serde_json::{Map, Value, json};

/// The protocol revision the client offers in `initialize`.
pub const OFFERED_PROTOCOL_VERSION: &str = "2025-06-18";
/// Protocol revisions a server may answer with, newest first. `2025-11-25`
/// keeps the `tools/*` surface the client uses.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// One JSON-RPC request with a numeric id.
pub(crate) fn request(id: u64, method: &str, params: Option<Value>) -> Value {
    let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if let (Some(params), Value::Object(object)) = (params, &mut message) {
        object.insert("params".into(), params);
    }
    message
}

/// One JSON-RPC notification.
pub(crate) fn notification(method: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": method})
}

/// The `initialize` parameters this client sends.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": OFFERED_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "plakous", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// A JSON-RPC error object.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    #[serde(default)]
    pub(crate) message: String,
}

/// One message the server sent.
#[derive(Debug, PartialEq)]
pub(crate) enum Incoming {
    /// The terminal reply to a request, by id.
    Response {
        id: Value,
        outcome: Result<Value, RpcError>,
    },
    /// A request the server sends the client, such as `ping`.
    Request { id: Value, method: String },
    /// A notification, which the client ignores.
    Notification,
}

impl Incoming {
    /// Whether this is the response to request `id`.
    pub(crate) fn answers(&self, id: u64) -> bool {
        matches!(self, Self::Response { id: Value::Number(number), .. } if number.as_u64() == Some(id))
    }
}

/// Parses one frame: a single message or a batch array.
pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<Incoming>, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "a message is not JSON".to_owned())?;
    match value {
        Value::Array(batch) if batch.is_empty() => Err("an empty batch".to_owned()),
        Value::Array(batch) => batch.into_iter().map(classify).collect(),
        single => classify(single).map(|message| vec![message]),
    }
}

fn classify(value: Value) -> Result<Incoming, String> {
    let Value::Object(mut object) = value else {
        return Err("a message is not an object".to_owned());
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err("a message is not JSON-RPC 2.0".to_owned());
    }
    let id = object.remove("id");
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        return Ok(match id {
            Some(id) if !id.is_null() => Incoming::Request {
                id,
                method: method.to_owned(),
            },
            _ => Incoming::Notification,
        });
    }
    let id = id.ok_or("a response has no id")?;
    let outcome = match (object.remove("result"), object.remove("error")) {
        (Some(result), None) => Ok(result),
        (None, Some(error)) => Err(serde_json::from_value::<RpcError>(error)
            .map_err(|_| "a response carries a malformed error".to_owned())?),
        _ => return Err("a response must carry exactly one of result and error".to_owned()),
    };
    Ok(Incoming::Response { id, outcome })
}

/// The client's reply to a server request: `ping` succeeds, anything else
/// is an unknown method. Only the stdio link answers server requests.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn reply_to(id: &Value, method: &str) -> Value {
    if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
    }
}

/// The parts of an `initialize` result the client checks.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResult {
    pub(crate) protocol_version: String,
    #[serde(default)]
    pub(crate) server_info: Option<McpServerInfo>,
}

/// The server's self-description from `initialize`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct McpServerInfo {
    /// The server's implementation name.
    #[serde(default)]
    pub name: String,
    /// The server's implementation version.
    #[serde(default)]
    pub version: String,
}

/// One tool a server lists.
#[derive(Clone, Debug, Deserialize, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    /// The tool's name on the server.
    pub name: String,
    /// The server's description, untrusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The tool's JSON Schema input schema.
    pub input_schema: Map<String, Value>,
    /// The server's annotations, untrusted hints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

/// One `tools/list` page.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolsPage {
    pub(crate) tools: Vec<McpTool>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

/// One content block of a `tools/call` result.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContent {
    /// Text, often JSON a server encoded.
    Text {
        /// The text.
        text: String,
    },
    /// A base64 image.
    #[serde(rename_all = "camelCase")]
    Image {
        /// Base64 bytes.
        data: String,
        /// The declared media type.
        mime_type: String,
    },
    /// Base64 audio, which the client does not forward.
    #[serde(rename_all = "camelCase")]
    Audio {
        /// Base64 bytes.
        data: String,
        /// The declared media type.
        mime_type: String,
    },
    /// A link to a resource.
    ResourceLink {
        /// The resource URI.
        uri: String,
    },
    /// An embedded resource.
    Resource {
        /// The resource contents as sent.
        resource: Value,
    },
    /// Any other block type.
    #[serde(other)]
    Unsupported,
}

/// A completed `tools/call` result.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpCallResult {
    /// The content blocks, in order.
    #[serde(default)]
    pub content: Vec<McpContent>,
    /// The structured result, when the server sent one.
    #[serde(default)]
    pub structured_content: Option<Value>,
    /// Whether the tool reported an error. The call ran.
    #[serde(default)]
    pub is_error: bool,
}

impl McpCallResult {
    /// The text blocks joined by newlines.
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                McpContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The result as JSON: `structuredContent` when present, else the first
    /// text block parsed as JSON, as servers that encode JSON in text send it.
    #[must_use]
    pub fn json(&self) -> Option<Value> {
        self.structured_content.clone().or_else(|| {
            self.content.iter().find_map(|block| match block {
                McpContent::Text { text } => serde_json::from_str(text).ok(),
                _ => None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_and_single_messages_parse_into_typed_messages() -> Result<(), String> {
        let batch = br#"[
            {"jsonrpc":"2.0","id":2,"result":{"ok":true}},
            {"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad"}},
            {"jsonrpc":"2.0","method":"notifications/progress","params":{}},
            {"jsonrpc":"2.0","id":"s1","method":"ping"}
        ]"#;
        let messages = parse(batch)?;
        assert!(messages[0].answers(2));
        assert!(!messages[0].answers(3));
        assert_eq!(
            messages[1],
            Incoming::Response {
                id: json!(3),
                outcome: Err(RpcError {
                    code: -32602,
                    message: "bad".into()
                })
            }
        );
        assert_eq!(messages[2], Incoming::Notification);
        assert_eq!(
            messages[3],
            Incoming::Request {
                id: json!("s1"),
                method: "ping".into()
            }
        );
        assert!(parse(b"[]").is_err());
        assert!(parse(br#"{"jsonrpc":"2.0","id":1,"result":{},"error":{}}"#).is_err());
        assert!(parse(br#"{"id":1,"result":{}}"#).is_err());
        Ok(())
    }
}
