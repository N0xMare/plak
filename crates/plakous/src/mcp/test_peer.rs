//! Deterministic service-pipe peer. The separate executable fixture exercises
//! interoperability with an independent MCP implementation.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};

use crate::mcp::surface::protocol::Tool;

#[derive(Clone, Copy, Debug)]
pub(super) enum Style {
    Initialize,
    Discover,
}

impl Style {
    pub(super) const fn version(self) -> &'static str {
        match self {
            Self::Initialize => "2025-11-25",
            Self::Discover => "2026-07-28",
        }
    }
}

#[derive(Default)]
pub(super) struct Observed {
    calls: Mutex<Vec<String>>,
    cancelled: AtomicUsize,
}

impl Observed {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn cancelled(&self) -> usize {
        self.cancelled.load(Ordering::Acquire)
    }

    fn record(&self, text: impl Into<String>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text.into());
    }
}

pub(super) struct FakeServer {
    style: Style,
    tools: Vec<Tool>,
    resources: bool,
    observed: Arc<Observed>,
}

impl FakeServer {
    pub(super) fn new(style: Style, tools: Vec<Tool>) -> Self {
        Self {
            style,
            tools,
            resources: false,
            observed: Arc::default(),
        }
    }

    pub(super) const fn with_resources(mut self) -> Self {
        self.resources = true;
        self
    }

    pub(super) fn observed(&self) -> Arc<Observed> {
        self.observed.clone()
    }

    pub(super) async fn serve(self, pipe: DuplexStream) -> std::io::Result<()> {
        let (read, mut write) = tokio::io::split(pipe);
        let mut lines = BufReader::new(read).lines();
        let mut hangs = HashSet::new();
        let mut roots_reply = None;
        let server_info = json!({"name": "scripted", "version": "1"});
        let capabilities = if self.resources {
            json!({"tools": {}, "prompts": {}, "resources": {}})
        } else {
            json!({"tools": {}, "prompts": {}})
        };
        while let Some(line) = lines.next_line().await? {
            let request: Value = serde_json::from_str(&line).map_err(std::io::Error::other)?;
            let id = &request["id"];
            let params = &request["params"];
            let result = |result| json!({"jsonrpc": "2.0", "id": id, "result": result});
            let error = |code, message: &str| {
                json!({
                    "jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}
                })
            };
            let name = params["name"].as_str().unwrap_or_default();
            let uri = params["uri"].as_str().unwrap_or_default();
            let arguments = &params["arguments"];
            let response = match request["method"].as_str() {
                Some("server/discover") => match self.style {
                    Style::Initialize => error(-32601, "unknown method"),
                    Style::Discover => result(json!({
                        "resultType": "complete", "supportedVersions": [self.style.version()],
                        "capabilities": capabilities, "ttlMs": 0, "cacheScope": "private",
                    })),
                },
                Some("initialize") => result(json!({
                    "protocolVersion": self.style.version(), "capabilities": capabilities,
                    "serverInfo": server_info,
                })),
                Some("notifications/cancelled") => {
                    if params["requestId"]
                        .as_i64()
                        .is_some_and(|id| hangs.remove(&id))
                    {
                        self.observed.cancelled.fetch_add(1, Ordering::AcqRel);
                    }
                    continue;
                }
                Some("tools/list") => result(json!({"tools": self.tools})),
                Some("tools/call") => {
                    self.observed.record(name);
                    match name {
                        "echo" => result(text(arguments["text"].as_str().unwrap_or_default())),
                        "image" => result(json!({"content": [image()]})),
                        "structured" => result(json!({"structuredContent": {"n": 2, "ok": true}})),
                        "fail" => result(json!({
                            "content": [{"type": "text", "text": "scripted failure"}], "isError": true,
                        })),
                        "rpc_error" => error(-32021, "scripted RPC refusal"),
                        "escaped_result" => result(text("\0".repeat(200_000))),
                        "slow" => {
                            let steps = arguments["steps"].as_u64().unwrap_or(2);
                            let token = &params["_meta"]["progressToken"];
                            if !token.is_null() {
                                for step in 1..=steps {
                                    write_frame(
                                        &mut write,
                                        &json!({
                                            "jsonrpc": "2.0", "method": "notifications/progress",
                                            "params": {"progressToken": token, "progress": step,
                                                       "total": steps, "message": "indexing"},
                                        }),
                                    )
                                    .await?;
                                }
                            }
                            result(text("slow done"))
                        }
                        "hang" => {
                            hangs.extend(id.as_i64());
                            continue;
                        }
                        "exit" => return Ok(()),
                        "big" => result(text("z".repeat(1024 * 1024))),
                        "input" => result(input()),
                        "roots" => {
                            roots_reply = Some(id.clone());
                            json!({"jsonrpc": "2.0", "id": "roots", "method": "roots/list"})
                        }
                        other => result(text(format!("called {other}"))),
                    }
                }
                Some("resources/list") => result(json!({"resources": [
                    {"uri": "fake://readme", "name": "readme", "mimeType": "text/markdown"},
                    {"uri": "fake://logo.png", "name": "logo", "mimeType": "image/png"},
                    {"uri": "fake://data.bin", "name": "data", "mimeType": "application/octet-stream"},
                ]})),
                Some("resources/templates/list") => result(json!({
                    "resourceTemplates": [{"uriTemplate": "fake://item/{id}", "name": "item"}]
                })),
                Some("resources/read") => {
                    self.observed.record(format!("resources/read {uri}"));
                    let blob = |mime, data| json!({"uri": uri, "mimeType": mime, "blob": data});
                    let contents = match uri {
                        "fake://readme" => {
                            json!({"uri": uri, "mimeType": "text/markdown", "text": "# hello resource"})
                        }
                        "fake://logo.png" => blob("image/png", TINY_PNG),
                        "fake://data.bin" => blob("application/octet-stream", "AAAA"),
                        "fake://big" => {
                            json!({"uri": uri, "mimeType": "text/plain", "text": "r".repeat(1024 * 1024)})
                        }
                        "fake://hang" => {
                            hangs.extend(id.as_i64());
                            continue;
                        }
                        "fake://input" => {
                            write_frame(&mut write, &result(input())).await?;
                            continue;
                        }
                        _ => {
                            write_frame(
                                &mut write,
                                &error(-32602, &format!("resource not found: {uri}")),
                            )
                            .await?;
                            continue;
                        }
                    };
                    result(json!({"contents": [contents]}))
                }
                Some("prompts/list") => result(json!({"prompts": [
                    {"name": "review", "description": "Reviews a target.", "arguments": [
                        {"name": "target", "required": true}, {"name": "focus"}
                    ]},
                    {"name": "big", "description": "Expands to 300 KiB."},
                    {"name": "input", "description": "Asks for interactive input."},
                ]})),
                Some("prompts/get") => {
                    self.observed.record(format!("prompts/get {name}"));
                    let argument = |name: &str| arguments[name].as_str().unwrap_or("-");
                    match name {
                        "review" => result(json!({"messages": [
                            {"role": "user", "content": {"type": "text", "text": format!("Review {}.", argument("target"))}},
                            {"role": "assistant", "content": {"type": "text", "text": format!("I will focus on {}.", argument("focus"))}},
                            {"role": "user", "content": image()},
                        ]})),
                        "big" => result(json!({"messages": [
                            {"role": "user", "content": {"type": "text", "text": "p".repeat(300 * 1024)}},
                        ]})),
                        "input" => result(input()),
                        _ => error(-32602, "unknown prompt"),
                    }
                }
                None if id == "roots" => {
                    let root = request["result"]["roots"][0]["uri"]
                        .as_str()
                        .unwrap_or_default();
                    json!({"jsonrpc": "2.0", "id": roots_reply.take(), "result": text(root)})
                }
                _ => continue,
            };
            write_frame(&mut write, &response).await?;
        }
        Ok(())
    }
}

async fn write_frame(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    value: &Value,
) -> std::io::Result<()> {
    write.write_all(value.to_string().as_bytes()).await?;
    write.write_all(b"\n").await
}

fn text(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}]})
}

fn input() -> Value {
    json!({"resultType": "input_required", "requestState": "state"})
}

const TINY_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVQI12NgAAIAAAUAAeImBZsAAAAASUVORK5CYII=";

fn image() -> Value {
    json!({"type": "image", "mimeType": "image/png", "data": TINY_PNG})
}

pub(super) fn tool(name: &str, description: &str, schema: Value) -> Tool {
    Tool {
        name: name.to_owned(),
        description: Some(description.to_owned()),
        input_schema: match schema {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        },
        annotations: None,
    }
}

pub(super) fn standard_tools() -> Vec<Tool> {
    let empty = json!({"type": "object"});
    vec![
        tool(
            "echo",
            "Echoes text.",
            json!({
                "type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]
            }),
        ),
        tool("image", "Returns a small image.", empty.clone()),
        tool(
            "structured",
            "Returns structured content only.",
            empty.clone(),
        ),
        tool("fail", "Returns an error result.", empty.clone()),
        tool("rpc_error", "Returns a JSON-RPC error.", empty.clone()),
        tool(
            "escaped_result",
            "Returns text exceeding encoded outcome limits.",
            empty.clone(),
        ),
        tool(
            "slow",
            "Reports progress, then finishes.",
            json!({
                "type": "object", "properties": {"steps": {"anyOf": [{"type": "integer"}, {"type": "null"}]}}
            }),
        ),
        tool("hang", "Never finishes until cancelled.", empty.clone()),
        tool("exit", "Exits the server mid-call.", empty.clone()),
        tool("big", "Returns 1 MiB of text.", empty.clone()),
        tool("input", "Asks for interactive input.", empty.clone()),
        tool("roots", "Lists the client's roots.", empty),
    ]
}
