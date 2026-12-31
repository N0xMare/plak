//! End-to-end offline tests of `plak mcp` over stdio against a mock HTTP+WS host.
#![allow(clippy::unwrap_used, reason = "integration tests")]

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use plakd_wire_types::notice_remedy::AccountTarget;
use plakd_wire_types::views::transcript::TranscriptRow;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const S1: &str = "11111111-1111-4111-8111-111111111111";
const S2: &str = "22222222-2222-4222-8222-222222222222";
const S3: &str = "33333333-3333-4333-8333-333333333333";
const PROJ_PLAK: &str = "aaaa1111-1111-4111-8111-111111111111";
const PROJ_OTHER: &str = "bbbb2222-2222-4222-8222-222222222222";

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    config: std::path::PathBuf,
    next_id: u64,
}

impl McpClient {
    fn spawn(url: &str, defaults: &str) -> Self {
        let config = std::env::temp_dir().join(format!("plak-mcp-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(
            &config,
            format!("default='h'\n[hosts.h]\nurl='{url}'\n{defaults}"),
        )
        .unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_plak"))
            .env("PLAK_CONFIG", &config)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            config,
            next_id: 1,
        }
    }

    async fn raw(&mut self, line: &Value) -> Value {
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();
        let mut reply = String::new();
        self.stdout.read_line(&mut reply).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let parsed = self.raw(&line).await;
        assert_eq!(parsed["id"], id, "{parsed}");
        parsed
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> (bool, String, Option<Value>) {
        let reply = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        let result = &reply["result"];
        assert!(result.is_object(), "expected tool result, got {reply}");
        let text = result["content"][0]["text"].as_str().unwrap().to_owned();
        let is_error = result["isError"] == true;
        if is_error {
            assert!(!text.contains('\n'), "error must be one line: {text}");
            (true, text, None)
        } else {
            let parsed = serde_json::from_str(&text).unwrap();
            (false, text, Some(parsed))
        }
    }

    async fn close(mut self) {
        drop(self.stdin);
        let status = self.child.wait().await.unwrap();
        assert!(status.success(), "mcp server exited {status}");
        let _ = std::fs::remove_file(&self.config);
    }
}

fn session_row(id: &str, machine: &str, activity: &str, children: u32, processes: u32) -> Value {
    json!({
        "session": id,
        "node": {"tree_id": id, "agent_id": id},
        "title": format!("title {id}"),
        "workspace": "/work",
        "runner": {"name": machine, "runner_id": format!("rid-{machine}")},
        "runner_status": {"status": "ready"},
        "attention": [],
        "cost_root": {"status": "unknown"},
        "cost_tree": {"cost": {"status": "unknown"}, "complete": false},
        "activity_seq": 1,
        "archived": false,
        "superseded_by": null,
        "differences": [],
        "created_at": 1,
        "updated_at": 2,
        "residency": "resident",
        "activity": activity,
        "live_work": {"children": children, "processes": processes, "held_children": 0},
        "environment": "host"
    })
}

fn options_answer() -> Value {
    use plakd_wire_types::v14::{
        AnswerV14, ProfileRole, ProfileRow, ProfilesView, RunnerOptions, RunnerStatus,
        SessionOptions,
    };
    use plakd_wire_types::views::ReadyCatalog;
    use plakd_wire_types::wire::RunnerLabel;

    serde_json::to_value(AnswerV14::Options {
        options: Box::new(SessionOptions {
            runners: vec![RunnerOptions {
                runner: RunnerLabel {
                    name: "box-a".into(),
                    runner_id: "rid-box-a".into(),
                },
                aliases: Vec::new(),
                status: RunnerStatus::Ready,
                checked_at: Some(1),
                blocked_since: None,
                roots: Some(vec!["/work".into()]),
                default_workspace: Some("/work".into()),
                recent_workspaces: Vec::new(),
                discovered_workspaces: Vec::new(),
                discovery_truncated: false,
            }],
            models: ReadyCatalog::default(),
            profiles: ProfilesView {
                current: Some("main".into()),
                rows: vec![ProfileRow {
                    id: "main".into(),
                    differences: Vec::new(),
                    aliases: Vec::new(),
                    root: ProfileRole {
                        label: "root".into(),
                        template: None,
                        account: "claude".into(),
                        model: "claude-sonnet-4".into(),
                        effort: "default".into(),
                        service_tier: None,
                        depth: 0,
                    },
                    cards: Vec::new(),
                    account_kinds: Vec::new(),
                }],
                diagnostics: Vec::new(),
            },
            templates: Vec::new(),
            workspace: None,
            accounts: Vec::new(),
        }),
    })
    .unwrap()
}

async fn write_http(stream: &mut TcpStream, status: u16, body: &Value) {
    let payload = body.to_string();
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        422 => "Unprocessable Entity",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn read_http(stream: &mut TcpStream) -> Option<(String, String, Value)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = headers.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let content_len = lines
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| val.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = if content_len == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap_or(Value::Null)
    };
    Some((method, path, body))
}

async fn is_websocket(stream: &TcpStream) -> bool {
    let mut peek = [0u8; 1024];
    let Ok(n) = stream.peek(&mut peek).await else {
        return false;
    };
    let head = String::from_utf8_lossy(&peek[..n]).to_ascii_lowercase();
    head.contains("upgrade: websocket")
}

async fn ws_send(ws: &mut WebSocketStream<TcpStream>, frame: Value) {
    let _ = ws.send(Message::text(frame.to_string())).await;
}

async fn ws_welcome(ws: &mut WebSocketStream<TcpStream>) {
    let _ = ws.next().await;
    ws_send(
        ws,
        json!({
            "frame": "welcome",
            "proto": 14,
            "binary_id": "test-host",
            "extension": null,
            "host_generation": 1,
            "state_key": "k",
            "caps": ["row_origins", "projects"]
        }),
    )
    .await;
}

async fn ws_ok(ws: &mut WebSocketStream<TcpStream>, id: &Value, answer: Value) {
    ws_send(
        ws,
        json!({"frame": "response", "id": id, "outcome": {"ok": answer}}),
    )
    .await;
}

async fn ws_refuse(ws: &mut WebSocketStream<TcpStream>, id: &Value, refusal: Value) {
    ws_send(
        ws,
        json!({"frame": "response", "id": id, "outcome": {"refused": refusal}}),
    )
    .await;
}

async fn ws_snapshot(ws: &mut WebSocketStream<TcpStream>, revision: u64, items: Vec<Value>) {
    ws_send(
        ws,
        json!({
            "frame": "snapshot",
            "attachment": 1,
            "scope": "root",
            "part": 0,
            "last": true,
            "revision": {"host_generation": 1, "revision": revision, "token": "k"},
            "live_rows": [],
            "has_older": false,
            "older_rows": 0,
            "older_bytes": 0,
            "items": items
        }),
    )
    .await;
}

async fn ws_event(ws: &mut WebSocketStream<TcpStream>, seq: u64, kind: &str, body: Value) {
    ws_send(
        ws,
        json!({
            "frame": "event",
            "attachment": 1,
            "seq": seq,
            "class": "state",
            "blobs": [],
            "observation": {"kind": kind, "body": body}
        }),
    )
    .await;
}

#[tokio::test]
async fn tools_list_and_strict_argument_refusals() {
    let mut client = McpClient::spawn("http://127.0.0.1:1", "");
    let init = client
        .request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "plak");
    let listed = client.request("tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "plak_run",
            "plak_send",
            "plak_wait",
            "plak_read",
            "plak_inspect",
            "plak_list",
            "plak_stop",
            "plak_catalog"
        ]
    );

    // Strict JSON-RPC 2.0 envelope validation.
    let bad_id_str = "a".repeat(257);
    for bad in [
        json!({"id": 1, "method": "ping"}),
        json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": bad_id_str, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1, "method": 42}),
    ] {
        let reply = client.raw(&bad).await;
        assert_eq!(reply["error"]["code"], -32600, "bad={bad} reply={reply}");
    }
    for bad in [
        json!({"jsonrpc": "2.0", "id": 10, "method": "ping", "params": null}),
        json!({"jsonrpc": "2.0", "id": 11, "method": "ping", "params": "scalar"}),
        json!({"jsonrpc": "2.0", "id": 12, "method": "initialize", "params": {"protocolVersion": 123}}),
        json!({"jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": {"name": "plak_list", "arguments": null}}),
    ] {
        let reply = client.raw(&bad).await;
        assert_eq!(reply["error"]["code"], -32602, "bad={bad} reply={reply}");
    }

    let over_path = "a".repeat(4097);
    let cases = [
        (
            "plak_run",
            json!({"prompt": "hi", "workspace": "/work", "project": "plak"}),
            "not both",
        ),
        (
            "plak_run",
            json!({"prompt": "hi", "project": "  "}),
            "cannot be empty",
        ),
        (
            "plak_run",
            json!({"prompt": "hi", "title": ""}),
            "title cannot be empty",
        ),
        (
            "plak_run",
            json!({"prompt": "hi", "title": "a".repeat(129)}),
            "at most 128",
        ),
        (
            "plak_run",
            json!({"prompt": "hi", "title": "bad\ntitle"}),
            "control characters",
        ),
        (
            "plak_run",
            json!({"prompt": "hi", "wait_seconds": 51}),
            "integer from 0 to 50",
        ),
        (
            "plak_run",
            json!({"prompt": "hi", "wait_seconds": null}),
            "integer from 0 to 50",
        ),
        (
            "plak_send",
            json!({"session": S1, "prompt": "hi", "agent": "  "}),
            "agent cannot be empty",
        ),
        (
            "plak_send",
            json!({"session": S1, "prompt": "hi", "agent": "root"}),
            "not root",
        ),
        (
            "plak_send",
            json!({"session": S1, "prompt": "hi", "agent": "c1", "mode": "steer"}),
            "mode cannot be combined with agent",
        ),
        (
            "plak_send",
            json!({"session": S1, "prompt": "hi", "agent": "c1", "mode": "queue"}),
            "mode cannot be combined with agent",
        ),
        ("plak_wait", json!({}), "give session or sessions"),
        (
            "plak_wait",
            json!({"session": S1, "sessions": [S2]}),
            "not both",
        ),
        (
            "plak_wait",
            json!({"session": S1, "wait_for": "all"}),
            "only used with sessions",
        ),
        (
            "plak_wait",
            json!({"session": S1, "timeout_seconds": 51}),
            "integer from 0 to 50",
        ),
        (
            "plak_wait",
            json!({"session": S1, "timeout_seconds": 1.5}),
            "integer from 0 to 50",
        ),
        (
            "plak_wait",
            json!({"session": S1, "timeout_seconds": null}),
            "integer from 0 to 50",
        ),
        ("plak_wait", json!({"sessions": []}), "1 to 10"),
        (
            "plak_wait",
            json!({"sessions": [S1, S1]}),
            "duplicate session",
        ),
        (
            "plak_inspect",
            json!({"session": S1, "include": []}),
            "at least one",
        ),
        (
            "plak_inspect",
            json!({"session": S1, "include": ["nope"]}),
            "agents, processes or changes",
        ),
        (
            "plak_inspect",
            json!({"session": S1, "diff_path": "../escape"}),
            "relative path",
        ),
        (
            "plak_inspect",
            json!({"session": S1, "diff_path": ".git/HEAD"}),
            ".git or .jj",
        ),
        (
            "plak_inspect",
            json!({"session": S1, "diff_path": "a\nb"}),
            "control characters",
        ),
        (
            "plak_inspect",
            json!({"session": S1, "diff_path": over_path}),
            "at most 4096 bytes",
        ),
        (
            "plak_list",
            json!({"machine": ""}),
            "machine cannot be empty",
        ),
        (
            "plak_stop",
            json!({"session": S1, "mode": "delete"}),
            "interrupt or stop or archive",
        ),
    ];
    for (tool, arguments, expected) in cases {
        let (is_err, text, _) = client.tool(tool, arguments).await;
        assert!(is_err, "{tool} should have refused: {text}");
        assert!(
            text.contains(expected),
            "{tool}: expected {expected:?} in {text:?}"
        );
    }
    client.close().await;
}

#[tokio::test]
async fn run_supports_title_and_project_and_catalog_lists_projects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let ops = Arc::new(Mutex::new(Vec::<Value>::new()));
    let projects_status = Arc::new(Mutex::new(200u16));

    let ops_server = Arc::clone(&ops);
    let projects_flag = Arc::clone(&projects_status);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let ops = Arc::clone(&ops_server);
            let projects_flag = Arc::clone(&projects_flag);
            tokio::spawn(async move {
                if !is_websocket(&stream).await {
                    let Some((method, path, _)) = read_http(&mut stream).await else {
                        return;
                    };
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/api/runners/status") => {
                            write_http(
                                &mut stream,
                                200,
                                &json!({"runners": [{"name": "box-a", "online": true, "roots": ["/work"]}]}),
                            )
                            .await;
                        }
                        ("GET", "/api/projects") => {
                            let status = *projects_flag.lock().unwrap();
                            match status {
                                200 => {
                                    write_http(
                                        &mut stream,
                                        200,
                                        &json!({"projects": [
                                            {"id": PROJ_PLAK, "revision": 1, "name": "Plak",
                                             "repository": "https://github.com/org/plak.git",
                                             "folders": [], "profile": "coder", "needs": [],
                                             "created_at": 1, "updated_at": 1},
                                            {"id": PROJ_OTHER, "revision": 1, "name": "Other",
                                             "repository": "https://github.com/org/other.git",
                                             "folders": [], "profile": null, "needs": [],
                                             "created_at": 1, "updated_at": 1}
                                        ]}),
                                    )
                                    .await;
                                }
                                404 => {
                                    write_http(&mut stream, 404, &json!({"error": "not_found"}))
                                        .await;
                                }
                                status => {
                                    write_http(
                                        &mut stream,
                                        status,
                                        &json!({"error": "projects_down"}),
                                    )
                                    .await;
                                }
                            }
                        }
                        _ => write_http(&mut stream, 404, &json!({"error": "unknown"})).await,
                    }
                    return;
                }

                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws_welcome(&mut ws).await;
                while let Some(Ok(Message::Text(raw))) = ws.next().await {
                    let req: Value = serde_json::from_str(&raw).unwrap();
                    let id = &req["id"];
                    let op = &req["op"];
                    ops.lock().unwrap().push(op.clone());
                    match op["op"].as_str().unwrap_or_default() {
                        "session_options" => ws_ok(&mut ws, id, options_answer()).await,
                        "new_session" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "created", "session": S1,
                                    "node": {"tree_id": S1, "agent_id": S1}, "environment": "host"}),
                            )
                            .await;
                        }
                        "new_project_session" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "created", "session": S2,
                                    "node": {"tree_id": S2, "agent_id": S2}, "environment": "host"}),
                            )
                            .await;
                        }
                        "rename_session" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "renamed", "session": op["session"], "title": op["title"]}),
                            )
                            .await;
                        }
                        "attach" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "attached", "attachment": 1, "transcript": {"mode": "first_page"}}),
                            )
                            .await;
                            ws_snapshot(&mut ws, 1, Vec::new()).await;
                            ws_event(&mut ws, 1, "set_busy", json!(false)).await;
                        }
                        "intent" => {
                            let client_id = op["client_id"].as_str().unwrap();
                            let prompt = op["intent"]["body"]["text"].as_str().unwrap();
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "accepted", "duplicate": false}),
                            )
                            .await;
                            ws_event(&mut ws, 2, "set_busy", json!(true)).await;
                            ws_snapshot(
                                &mut ws,
                                2,
                                vec![
                                    json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                        "origin": {"message": client_id}, "turn": "t1",
                                        "row": {"kind": "user", "text": prompt}}),
                                    json!({"key": {"anchor": 2, "lane": "runtime", "ordinal": 0},
                                        "turn": "t1",
                                        "row": {"kind": "assistant", "text": format!("done: {prompt}")}}),
                                ],
                            )
                            .await;
                            ws_event(
                                &mut ws,
                                3,
                                "turn_lifecycle",
                                json!({"turn_id": "t1", "phase": "completed"}),
                            )
                            .await;
                            ws_event(&mut ws, 4, "set_busy", json!(false)).await;
                        }
                        other => panic!("unexpected op {other}: {op}"),
                    }
                }
            });
        }
    });

    let mut client = McpClient::spawn(&url, "machine='box-a'\nworkspace='/work'\nprofile='main'\n");

    // 1. plak_catalog includes compact projects array when non-empty.
    let (err, text, val) = client.tool("plak_catalog", json!({})).await;
    assert!(!err, "{text}");
    let catalog = val.unwrap();
    assert_eq!(
        catalog["projects"],
        json!([{"id": PROJ_PLAK, "name": "Plak"}, {"id": PROJ_OTHER, "name": "Other"}])
    );

    // 2. plak_run with workspace + title renames before prompt admission.
    let (err, text, val) = client
        .tool("plak_run", json!({"prompt": "hi ws", "title": "WS task"}))
        .await;
    assert!(!err, "{text}");
    let res = val.unwrap();
    assert_eq!(res["session"], S1);
    assert_eq!(res["state"], "idle");
    assert_eq!(res["text"], "done: hi ws");

    // 3. plak_run with project name + title sends NewProjectSession (using project's own default profile) + RenameSession.
    let (err, text, val) = client
        .tool(
            "plak_run",
            json!({"prompt": "hi proj", "project": "Plak", "title": "Project task"}),
        )
        .await;
    assert!(!err, "{text}");
    let res = val.unwrap();
    assert_eq!(res["session"], S2);
    assert_eq!(res["state"], "idle");
    assert_eq!(res["text"], "done: hi proj");

    let recorded = ops.lock().unwrap().clone();
    let renames: Vec<&Value> = recorded
        .iter()
        .filter(|op| op["op"] == "rename_session")
        .collect();
    assert_eq!(renames.len(), 2, "{recorded:?}");
    assert_eq!(renames[0]["title"], "WS task");
    assert_eq!(renames[1]["title"], "Project task");
    let proj_create = recorded
        .iter()
        .find(|op| op["op"] == "new_project_session")
        .unwrap();
    assert_eq!(proj_create["project"], PROJ_PLAK);
    assert!(proj_create.get("profile").is_none(), "{proj_create}");

    // 4. Older host returning 404 on /api/projects still answers plak_catalog cleanly.
    *projects_status.lock().unwrap() = 404;
    let (err, _, val) = client.tool("plak_catalog", json!({})).await;
    assert!(!err);
    let cat = val.unwrap();
    assert!(cat.get("projects").is_none());
    assert!(cat.get("projects_error").is_none());

    // 5. Transient 503 on /api/projects degrades gracefully to projects_error without failing catalog.
    *projects_status.lock().unwrap() = 503;
    let (err, _, val) = client.tool("plak_catalog", json!({})).await;
    assert!(!err);
    let cat = val.unwrap();
    assert!(cat.get("projects").is_none());
    assert!(cat["projects_error"].is_string(), "{cat}");
    assert_eq!(cat["machines"].as_array().unwrap().len(), 1);

    client.close().await;
    server.abort();
}

#[tokio::test]
async fn send_mails_subagents_and_surfaces_refusals() {
    const ROOT_TREE: &str = "99999999-9999-4999-8999-999999999999";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mails = Arc::new(Mutex::new(Vec::<Value>::new()));
    let mails_server = Arc::clone(&mails);

    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mails = Arc::clone(&mails_server);
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws_welcome(&mut ws).await;
                while let Some(Ok(Message::Text(raw))) = ws.next().await {
                    let req: Value = serde_json::from_str(&raw).unwrap();
                    let id = &req["id"];
                    let op = &req["op"];
                    match op["op"].as_str().unwrap_or_default() {
                        "session_lookup" => {
                            let mut row = session_row(S1, "box-a", "busy", 1, 0);
                            row["node"] = json!({"tree_id": ROOT_TREE, "agent_id": ROOT_TREE});
                            ws_ok(&mut ws, id, json!({"answer": "sessions", "rows": [row]})).await;
                        }
                        "attach" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "attached", "attachment": 1, "transcript": {"mode": "first_page"}}),
                            )
                            .await;
                            ws_snapshot(&mut ws, 1, Vec::new()).await;
                            ws_event(&mut ws, 1, "set_busy", json!(true)).await;
                        }
                        "intent" => {
                            let intent = &op["intent"];
                            assert_eq!(intent["kind"], "mail_topology_node", "{op}");
                            assert!(op["client_id"].is_string(), "{op}");
                            mails.lock().unwrap().push(intent["body"].clone());
                            match intent["body"]["agent_id"].as_str().unwrap() {
                                "c1" => {
                                    ws_ok(
                                        &mut ws,
                                        id,
                                        json!({"answer": "accepted", "duplicate": false}),
                                    )
                                    .await;
                                }
                                "missing" => {
                                    ws_refuse(&mut ws, id, json!({"refusal": "unknown_node"}))
                                        .await;
                                }
                                "out_of_reach" => {
                                    ws_refuse(&mut ws, id, json!({"refusal": "out_of_reach"}))
                                        .await;
                                }
                                "closed" => {
                                    ws_refuse(
                                        &mut ws,
                                        id,
                                        json!({"refusal": "mail_refused", "detail": "recipient closed"}),
                                    )
                                    .await;
                                }
                                "drop_conn" => {
                                    // Drop connection mid-flight without replying -> Exit::Unknown.
                                    let _ = ws.close(None).await;
                                    break;
                                }
                                other => panic!("unexpected agent {other}"),
                            }
                        }
                        other => panic!("unexpected op {other}"),
                    }
                }
            });
        }
    });

    let mut client = McpClient::spawn(&url, "");

    // Root tree_id and session ID are rejected before sending any MailTopologyNode intent.
    for root_target in [ROOT_TREE, S1] {
        let (err, text, _) = client
            .tool(
                "plak_send",
                json!({"session": S1, "prompt": "hi", "agent": root_target}),
            )
            .await;
        assert!(err, "root target {root_target} must be refused");
        assert!(text.contains("not the root"), "{text}");
    }
    assert!(mails.lock().unwrap().is_empty());

    // Valid subagent mail omits mode and sends urgent: true.
    let (err, _, val) = client
        .tool(
            "plak_send",
            json!({"session": S1, "prompt": "redirect now", "agent": "c1"}),
        )
        .await;
    assert!(!err);
    assert_eq!(
        val.unwrap(),
        json!({"session": S1, "agent": "c1", "state": "mailed"})
    );

    // Both unknown_node and out_of_reach hint plak_inspect.
    for target in ["missing", "out_of_reach"] {
        let (err, text, _) = client
            .tool(
                "plak_send",
                json!({"session": S1, "prompt": "hello", "agent": target}),
            )
            .await;
        assert!(err);
        assert!(text.contains("plak_inspect"), "{target}: {text}");
    }

    let (err, text, _) = client
        .tool(
            "plak_send",
            json!({"session": S1, "prompt": "hello", "agent": "closed"}),
        )
        .await;
    assert!(err);
    assert!(text.contains("mail_refused"), "{text}");

    // Mid-flight connection drop preserves explicit do-not-resend guidance and plak_inspect hint.
    let (err, text, _) = client
        .tool(
            "plak_send",
            json!({"session": S1, "prompt": "hello", "agent": "drop_conn"}),
        )
        .await;
    assert!(err);
    assert!(text.contains("do not resend"), "{text}");
    assert!(text.contains("plak_inspect"), "{text}");

    let recorded = mails.lock().unwrap().clone();
    assert_eq!(recorded[0]["urgent"], true);

    client.close().await;
    server.abort();
}

#[tokio::test]
async fn multi_wait_handles_any_all_timeout_waiting_errors_and_prefix_duplicates() {
    #[derive(Clone, Copy)]
    enum Behavior {
        AlreadyIdle(&'static str),
        LargeIdle(usize),
        FinishAfterMs(u64, &'static str),
        StayBusy,
        WaitingLogin,
        RefuseAttach,
    }

    let behaviors = Arc::new(Mutex::new(HashMap::<String, Behavior>::new()));
    let list_calls = Arc::new(Mutex::new(0usize));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let map = Arc::clone(&behaviors);
    let list_counter = Arc::clone(&list_calls);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let map = Arc::clone(&map);
            let list_counter = Arc::clone(&list_counter);
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws_welcome(&mut ws).await;
                while let Some(Ok(Message::Text(raw))) = ws.next().await {
                    let req: Value = serde_json::from_str(&raw).unwrap();
                    let id = &req["id"];
                    let op = &req["op"];
                    match op["op"].as_str().unwrap_or_default() {
                        "list_sessions" => {
                            *list_counter.lock().unwrap() += 1;
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "sessions", "rows": [
                                    session_row(S1, "box-a", "busy", 0, 0),
                                    session_row(S2, "box-a", "busy", 0, 0),
                                    session_row(S3, "box-a", "idle", 0, 0)
                                ]}),
                            )
                            .await;
                        }
                        "attach" => {
                            let s = op["node"]["tree_id"].as_str().unwrap().to_owned();
                            let mode = *map.lock().unwrap().get(&s).unwrap();
                            if matches!(mode, Behavior::RefuseAttach) {
                                ws_refuse(&mut ws, id, json!({"refusal": "unknown_node"})).await;
                                continue;
                            }
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "attached", "attachment": 1, "transcript": {"mode": "first_page"}}),
                            )
                            .await;
                            match mode {
                                Behavior::AlreadyIdle(answer) => {
                                    ws_snapshot(
                                        &mut ws,
                                        1,
                                        vec![
                                            json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                                "row": {"kind": "user", "text": "q"}}),
                                            json!({"key": {"anchor": 2, "lane": "runtime", "ordinal": 0},
                                                "row": {"kind": "assistant", "text": answer}}),
                                        ],
                                    )
                                    .await;
                                    ws_event(&mut ws, 1, "set_busy", json!(false)).await;
                                }
                                Behavior::LargeIdle(bytes) => {
                                    ws_snapshot(
                                        &mut ws,
                                        1,
                                        vec![
                                            json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                                "row": {"kind": "user", "text": "q"}}),
                                            json!({"key": {"anchor": 2, "lane": "runtime", "ordinal": 0},
                                                "row": {"kind": "assistant", "text": "z".repeat(bytes)}}),
                                        ],
                                    )
                                    .await;
                                    ws_event(&mut ws, 1, "set_busy", json!(false)).await;
                                }
                                Behavior::FinishAfterMs(ms, answer) => {
                                    ws_snapshot(
                                        &mut ws,
                                        1,
                                        vec![json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                            "turn": "t1",
                                            "row": {"kind": "user", "text": "q"}})],
                                    )
                                    .await;
                                    ws_event(&mut ws, 1, "set_busy", json!(true)).await;
                                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                                    ws_snapshot(
                                        &mut ws,
                                        2,
                                        vec![
                                            json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                                "turn": "t1",
                                                "row": {"kind": "user", "text": "q"}}),
                                            json!({"key": {"anchor": 2, "lane": "runtime", "ordinal": 0},
                                                "turn": "t1",
                                                "row": {"kind": "assistant", "text": answer}}),
                                        ],
                                    )
                                    .await;
                                    ws_event(
                                        &mut ws,
                                        2,
                                        "turn_lifecycle",
                                        json!({"turn_id": "t1", "phase": "completed"}),
                                    )
                                    .await;
                                    ws_event(&mut ws, 3, "set_busy", json!(false)).await;
                                }
                                Behavior::StayBusy => {
                                    ws_snapshot(&mut ws, 1, Vec::new()).await;
                                    ws_event(&mut ws, 1, "set_busy", json!(true)).await;
                                }
                                Behavior::WaitingLogin => {
                                    let row = TranscriptRow::prompt_waiting(
                                        "claude needs a sign-in",
                                        Some(AccountTarget::Claude),
                                    );
                                    ws_snapshot(
                                        &mut ws,
                                        1,
                                        vec![json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                            "row": serde_json::to_value(row).unwrap()})],
                                    )
                                    .await;
                                    ws_event(&mut ws, 1, "set_busy", json!(false)).await;
                                }
                                Behavior::RefuseAttach => unreachable!(),
                            }
                        }
                        other => panic!("unexpected op {other}"),
                    }
                }
            });
        }
    });

    let mut client = McpClient::spawn(&url, "");

    // 1. wait_for: "any" returns immediately once one session settles, using a single directory snapshot.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::StayBusy);
        map.insert(S2.into(), Behavior::FinishAfterMs(60, "s2 done"));
    }
    let before = *list_calls.lock().unwrap();
    let (err, _, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "timeout_seconds": 10}),
        )
        .await;
    assert!(!err);
    assert_eq!(*list_calls.lock().unwrap() - before, 1);
    let res = val.unwrap();
    assert_eq!(res["timed_out"], false);
    assert_eq!(res["running"], json!([S1]));
    assert_eq!(res["settled"].as_array().unwrap().len(), 1);
    assert_eq!(res["settled"][0]["session"], S2);
    assert_eq!(res["settled"][0]["text"], "s2 done");

    // 2. wait_for: "any" does NOT treat a per-session attach error as settled; keeps watching S2.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::RefuseAttach);
        map.insert(S2.into(), Behavior::FinishAfterMs(80, "s2 after err"));
    }
    let (err, _, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "wait_for": "any", "timeout_seconds": 10}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["timed_out"], false);
    assert_eq!(res["running"], json!([]));
    assert_eq!(res["settled"].as_array().unwrap().len(), 1);
    assert_eq!(res["settled"][0]["session"], S2);
    assert_eq!(res["settled"][0]["text"], "s2 after err");
    assert_eq!(res["errors"].as_array().unwrap().len(), 1);
    assert_eq!(res["errors"][0]["session"], S1);
    assert!(
        res["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("unknown_node")
    );

    // 3. wait_for: "any" with one error and one busy session reports timed_out: true.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::RefuseAttach);
        map.insert(S2.into(), Behavior::StayBusy);
    }
    let (err, _, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "wait_for": "any", "timeout_seconds": 1}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["timed_out"], true);
    assert_eq!(res["settled"], json!([]));
    assert_eq!(res["running"], json!([S2]));
    assert_eq!(res["errors"][0]["session"], S1);

    // 4. wait_for: "all" waits for both and preserves input order.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::AlreadyIdle("s1 idle"));
        map.insert(S2.into(), Behavior::FinishAfterMs(50, "s2 finished"));
    }
    let (err, _, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "wait_for": "all", "timeout_seconds": 10}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["timed_out"], false);
    assert_eq!(res["running"], json!([]));
    assert_eq!(res["settled"][0]["session"], S1);
    assert_eq!(res["settled"][0]["text"], "s1 idle");
    assert_eq!(res["settled"][1]["session"], S2);
    assert_eq!(res["settled"][1]["text"], "s2 finished");

    // 5. timeout_seconds: 0 polls promptly and separates already-idle from busy.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::AlreadyIdle("s1 instant"));
        map.insert(S2.into(), Behavior::StayBusy);
    }
    let (err, _, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "wait_for": "all", "timeout_seconds": 0}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["timed_out"], true);
    assert_eq!(res["running"], json!([S2]));
    assert_eq!(res["settled"][0]["session"], S1);
    assert_eq!(res["settled"][0]["text"], "s1 instant");

    // 6. wait_for: "any" where none settles surfaces waiting notice.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::StayBusy);
        map.insert(S2.into(), Behavior::WaitingLogin);
    }
    let (err, _, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "wait_for": "any", "timeout_seconds": 1}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["timed_out"], true);
    assert_eq!(res["settled"], json!([]));
    assert_eq!(res["running"], json!([S1, S2]));
    assert!(
        res["waiting"][S2]
            .as_str()
            .unwrap()
            .contains("claude needs a sign-in")
    );

    // 7. Large settled answers stay <= 20 KB and preserve true pre-truncation totals.
    {
        let mut map = behaviors.lock().unwrap();
        map.insert(S1.into(), Behavior::LargeIdle(30_000));
        map.insert(S2.into(), Behavior::LargeIdle(30_000));
    }
    let (err, raw_text, val) = client
        .tool(
            "plak_wait",
            json!({"sessions": [S1, S2], "wait_for": "all", "timeout_seconds": 5}),
        )
        .await;
    assert!(!err);
    assert!(
        raw_text.len() <= 20_000,
        "multi-wait len {}",
        raw_text.len()
    );
    let res = val.unwrap();
    for entry in res["settled"].as_array().unwrap() {
        let note = entry["text_cut"].as_str().unwrap();
        assert!(
            note.contains("of 30000 bytes"),
            "expected true 30000-byte total in {note}"
        );
    }

    // 8. Prefix aliasing the same session is refused as duplicate.
    let (err, text, _) = client
        .tool("plak_wait", json!({"sessions": [&S1[..8], S1]}))
        .await;
    assert!(err);
    assert!(text.contains("duplicate session"), "{text}");

    client.close().await;
    server.abort();
}

fn mock_node(
    agent_id: &str,
    parent: Option<&str>,
    template: Option<&str>,
    description: &str,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "runner".into(),
        json!({"name": "box-a", "runner_id": "rid-box-a"}),
    );
    obj.insert("agent_id".into(), agent_id.into());
    obj.insert("parent_agent_id".into(), json!(parent));
    obj.insert("depth".into(), u8::from(parent.is_some()).into());
    obj.insert("status".into(), "running".into());
    obj.insert("attempt_status".into(), json!(parent.map(|_| "running")));
    obj.insert("attempt_seq".into(), json!(parent.map(|_| 1)));
    obj.insert("attempt_id".into(), json!(parent.map(|_| "a1")));
    obj.insert(
        "attempts".into(),
        json!(if parent.is_some() { vec![1] } else { vec![] }),
    );
    obj.insert("tier".into(), Value::Null);
    obj.insert("description".into(), description.into());
    obj.insert("prompt".into(), "".into());
    obj.insert("workspace_path".into(), "/work".into());
    obj.insert("workspace_mode".into(), "inherit".into());
    obj.insert("workspace_status".into(), Value::Null);
    obj.insert("candidate_id".into(), Value::Null);
    obj.insert("blocked".into(), Value::Null);
    obj.insert("usage".into(), Value::Null);
    obj.insert("active_turn".into(), true.into());
    obj.insert("live_progress".into(), Value::Null);
    obj.insert("unread_mail".into(), 0.into());
    obj.insert("has_session".into(), true.into());
    obj.insert("template".into(), json!(template));
    obj.insert("model_account".into(), "claude".into());
    obj.insert("model_tuple".into(), "claude-sonnet-4".into());
    obj.insert("model_effort".into(), Value::Null);
    obj.insert("turns".into(), 1.into());
    obj.insert("started_at_unix".into(), Value::Null);
    obj.insert("ended_at_unix".into(), Value::Null);
    obj.insert("fault".into(), Value::Null);
    obj.insert("recovery_abandoned".into(), false.into());
    obj.insert("waiting_on".into(), Value::Null);
    obj.insert(
        "dormancy".into(),
        json!({"parked": false, "conversation_retired": false, "workspace_reclaimed": false, "closed": false}),
    );
    obj.insert("interrupt_cause".into(), Value::Null);
    obj.insert("continuation".into(), Value::Null);
    Value::Object(obj)
}

#[tokio::test]
async fn inspect_reads_agents_processes_changes_diffs_and_handles_outages() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let fail_all = Arc::new(Mutex::new(false));
    let fail_flag = Arc::clone(&fail_all);

    let sha = "a".repeat(64);
    let status_body = json!({
        "repository": {
            "workspace": "/work",
            "toplevel": "/work",
            "git_dir": "/work/.git",
            "common_dir": "/work/.git",
            "identity": sha,
            "git_view": true
        },
        "observation": {
            "head": "b".repeat(40),
            "index": sha
        },
        "base": "HEAD",
        "git_view": true,
        "entries": [
            {
                "path": "src/lib.rs",
                "state": ".M",
                "head_object": "c".repeat(40),
                "index_object": "c".repeat(40),
                "content": {"state": "file", "size": 24, "digest": sha}
            },
            {
                "path": "new.txt",
                "state": "??",
                "head_object": null,
                "index_object": null,
                "content": {"state": "file", "size": 12, "digest": sha}
            },
            {
                "path": "bad.bin",
                "state": "??",
                "head_object": null,
                "index_object": null,
                "content": {"state": "file", "size": 3, "digest": sha}
            },
            {
                "path": "paged.txt",
                "state": "??",
                "head_object": null,
                "index_object": null,
                "content": {"state": "file", "size": 100_000, "digest": sha}
            }
        ],
        "truncated": false
    });
    let diff_text = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let fail_flag = Arc::clone(&fail_flag);
            let status_body = status_body.clone();
            tokio::spawn(async move {
                if !is_websocket(&stream).await {
                    let Some((method, path, body)) = read_http(&mut stream).await else {
                        return;
                    };
                    let outage = *fail_flag.lock().unwrap();
                    assert_eq!(
                        method, "POST",
                        "session reads must be POST: {method} {path}"
                    );
                    match path.as_str() {
                        p if p == format!("/api/sessions/{S1}/processes") => {
                            if outage {
                                write_http(
                                    &mut stream,
                                    503,
                                    &json!({"error": "runner_unavailable"}),
                                )
                                .await;
                            } else {
                                write_http(
                                    &mut stream,
                                    200,
                                    &json!({"processes": [
                                        {"id": "p2", "command": "cargo test", "owner": "c1",
                                         "started_at": 100, "elapsed_ms": 500,
                                         "status": {"exited": 0}, "output": "ok"},
                                        {"id": "p1", "command": "npm run dev", "owner": "root",
                                         "started_at": 200, "elapsed_ms": 10,
                                         "status": "running", "output": "listening"}
                                    ]}),
                                )
                                .await;
                            }
                        }
                        p if p == format!("/api/sessions/{S1}/changes/status") => {
                            if outage {
                                write_http(&mut stream, 422, &json!({"error": "not_a_repository"}))
                                    .await;
                            } else {
                                write_http(&mut stream, 200, &status_body).await;
                            }
                        }
                        p if p == format!("/api/sessions/{S1}/changes/diff") => {
                            assert_eq!(body["entry"]["path"], "src/lib.rs");
                            write_http(
                                &mut stream,
                                200,
                                &json!({"bytes_b64": STANDARD.encode(diff_text), "binary": false}),
                            )
                            .await;
                        }
                        p if p == format!("/api/sessions/{S1}/files/read") => {
                            let (size, bytes, next): (usize, Vec<u8>, Value) =
                                match body["path"].as_str().unwrap() {
                                    "new.txt" => (12, b"hello\nworld\n".to_vec(), Value::Null),
                                    "bad.bin" => (3, vec![0xff, 0xfe, 0x01], Value::Null),
                                    "paged.txt" => {
                                        // Trailing split `é` (first byte 0xc3) on a non-final page
                                        // must decode the valid UTF-8 prefix rather than binary.
                                        (100_000, b"first page\ncaf\xc3".to_vec(), json!(65536))
                                    }
                                    other => panic!("unexpected files/read path {other}"),
                                };
                            write_http(
                                &mut stream,
                                200,
                                &json!({
                                    "revision": {"byte_len": size, "digest": "sha256:v1:abc"},
                                    "size": size,
                                    "offset": 0,
                                    "bytes_b64": STANDARD.encode(&bytes),
                                    "next": next
                                }),
                            )
                            .await;
                        }
                        _ => write_http(&mut stream, 404, &json!({"error": "unknown"})).await,
                    }
                    return;
                }

                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws_welcome(&mut ws).await;
                while let Some(Ok(Message::Text(raw))) = ws.next().await {
                    let req: Value = serde_json::from_str(&raw).unwrap();
                    let id = &req["id"];
                    let op = &req["op"];
                    let outage = *fail_flag.lock().unwrap();
                    match op["op"].as_str().unwrap_or_default() {
                        "session_lookup" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "sessions", "rows": [session_row(S1, "box-a", "busy", 1, 1)]}),
                            )
                            .await;
                        }
                        "attach" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "attached", "attachment": 1, "transcript": {"mode": "first_page"}}),
                            )
                            .await;
                            ws_snapshot(&mut ws, 1, Vec::new()).await;
                            ws_event(&mut ws, 1, "set_busy", json!(true)).await;
                        }
                        "intent" => {
                            assert_eq!(op["intent"]["kind"], "refresh_topology_tree");
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "accepted", "duplicate": false}),
                            )
                            .await;
                            if outage {
                                ws_event(
                                    &mut ws,
                                    2,
                                    "topology_navigator_unavailable",
                                    json!({"reason": "runner offline"}),
                                )
                                .await;
                            } else {
                                let tree = json!({
                                    "tree_id": S1,
                                    "revision": 1,
                                    "state": "live",
                                    "solicited": true,
                                    "nodes": [
                                        mock_node(S1, None, None, "root task"),
                                        mock_node("c1", Some(S1), Some("coder"), "write tests")
                                    ]
                                });
                                ws_event(&mut ws, 2, "topology_navigator_snapshot", tree).await;
                            }
                        }
                        other => panic!("unexpected op {other}"),
                    }
                }
            });
        }
    });

    let mut client = McpClient::spawn(&url, "");

    // 1. Default inspect returns agents, processes (running first) and changes.
    let (err, _, val) = client.tool("plak_inspect", json!({"session": S1})).await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["agents"][0]["agent"], S1);
    assert_eq!(res["agents"][0]["state"], "busy");
    assert_eq!(res["agents"][1]["agent"], "c1");
    assert_eq!(res["agents"][1]["template"], "coder");
    assert_eq!(res["agents"][1]["parent"], S1);
    assert_eq!(res["processes"][0]["id"], "p1");
    assert_eq!(res["processes"][0]["state"], "running");
    assert!(res["processes"][0].get("owner").is_none());
    assert_eq!(res["processes"][1]["id"], "p2");
    assert_eq!(res["processes"][1]["exit"], 0);
    assert_eq!(res["processes"][1]["owner"], "c1");
    assert_eq!(
        res["changes"],
        json!([
            {"status": ".M", "path": "src/lib.rs"},
            {"status": "??", "path": "new.txt"},
            {"status": "??", "path": "bad.bin"},
            {"status": "??", "path": "paged.txt"}
        ])
    );

    // 2. Tracked file diff via changes/diff.
    let (err, _, val) = client
        .tool(
            "plak_inspect",
            json!({"session": S1, "include": ["changes"], "diff_path": "src/lib.rs"}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert!(res.get("agents").is_none());
    assert!(res.get("processes").is_none());
    assert_eq!(res["diff_path"], "src/lib.rs");
    assert_eq!(res["diff"], diff_text);
    assert!(res.get("diff_synthetic").is_none());

    // 3. Untracked UTF-8 file diff via files/read with include: [] sets diff_synthetic: true.
    let (err, _, val) = client
        .tool(
            "plak_inspect",
            json!({"session": S1, "include": [], "diff_path": "new.txt"}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert!(res.get("changes").is_none());
    assert_eq!(res["diff_synthetic"], true);
    assert!(res["diff"].as_str().unwrap().contains("+hello\n+world\n"));

    // 3b. Untracked non-UTF-8 bytes (without NUL) are treated as binary.
    let (err, _, val) = client
        .tool(
            "plak_inspect",
            json!({"session": S1, "include": [], "diff_path": "bad.bin"}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["diff_binary"], true);
    assert!(res.get("diff").is_none());

    // 3c. Untracked file truncated mid-UTF-8-char by host page cap stays text (not binary)
    // and reports diff_synthetic + diff_cut.
    let (err, _, val) = client
        .tool(
            "plak_inspect",
            json!({"session": S1, "include": [], "diff_path": "paged.txt"}),
        )
        .await;
    assert!(!err);
    let res = val.unwrap();
    assert_eq!(res["diff_synthetic"], true);
    assert!(res.get("diff_binary").is_none(), "{res}");
    assert!(res["diff"].as_str().unwrap().contains("+caf"), "{res}");
    assert!(
        res["diff_cut"]
            .as_str()
            .unwrap()
            .contains("truncated by host"),
        "{res}"
    );

    // 4. Outages degrade gracefully to non-fatal *_error fields.
    *fail_all.lock().unwrap() = true;
    let (err, _, val) = client.tool("plak_inspect", json!({"session": S1})).await;
    assert!(!err);
    let res = val.unwrap();
    assert!(
        res["agents_error"]
            .as_str()
            .unwrap()
            .contains("runner offline")
    );
    assert_eq!(res["processes_error"], "runner_unavailable");
    assert_eq!(res["changes_error"], "not_a_repository");

    client.close().await;
    server.abort();
}

#[tokio::test]
async fn list_filters_and_stop_archive_respects_running_state() {
    #[derive(Clone, Copy)]
    enum ProcessReply {
        Empty,
        Live,
        Unavailable,
    }
    #[derive(Clone, Copy)]
    enum ViewReply {
        Idle,
        Waiting,
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let archived_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let attached_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let process_reply = Arc::new(Mutex::new(ProcessReply::Empty));
    let view_reply = Arc::new(Mutex::new(ViewReply::Idle));

    let archived_server = Arc::clone(&archived_calls);
    let attached_server = Arc::clone(&attached_calls);
    let proc_server = Arc::clone(&process_reply);
    let view_server = Arc::clone(&view_reply);

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let archived_calls = Arc::clone(&archived_server);
            let attached_calls = Arc::clone(&attached_server);
            let proc_server = Arc::clone(&proc_server);
            let view_server = Arc::clone(&view_server);
            tokio::spawn(async move {
                if !is_websocket(&stream).await {
                    let Some((method, path, _)) = read_http(&mut stream).await else {
                        return;
                    };
                    assert_eq!(method, "POST", "processes check must be POST: {path}");
                    let reply = *proc_server.lock().unwrap();
                    match reply {
                        ProcessReply::Empty => {
                            write_http(&mut stream, 200, &json!({"processes": []})).await;
                        }
                        ProcessReply::Live => {
                            write_http(
                                &mut stream,
                                200,
                                &json!({"processes": [
                                    {"id": "p1", "command": "sleep 60", "owner": "root",
                                     "started_at": 1, "elapsed_ms": 100,
                                     "status": "running", "output": ""}
                                ]}),
                            )
                            .await;
                        }
                        ProcessReply::Unavailable => {
                            write_http(&mut stream, 503, &json!({"error": "runner_unavailable"}))
                                .await;
                        }
                    }
                    return;
                }

                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws_welcome(&mut ws).await;
                while let Some(Ok(Message::Text(raw))) = ws.next().await {
                    let req: Value = serde_json::from_str(&raw).unwrap();
                    let id = &req["id"];
                    let op = &req["op"];
                    match op["op"].as_str().unwrap_or_default() {
                        "list_sessions" => {
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "sessions", "rows": [
                                    session_row(S1, "box-a", "busy", 2, 1),
                                    session_row(S2, "box-a", "idle", 0, 0),
                                    session_row(S3, "box-b", "idle", 0, 2)
                                ]}),
                            )
                            .await;
                        }
                        "session_lookup" => {
                            let s = op["session"].as_str().unwrap();
                            let row = match s {
                                S1 => session_row(S1, "box-a", "busy", 2, 1),
                                S3 => {
                                    let mut dormant = session_row(S3, "box-b", "idle", 0, 0);
                                    dormant["residency"] = "dormant".into();
                                    dormant
                                }
                                _ => session_row(S2, "box-a", "idle", 0, 0),
                            };
                            ws_ok(&mut ws, id, json!({"answer": "sessions", "rows": [row]})).await;
                        }
                        "attach" => {
                            let s = op["node"]["tree_id"].as_str().unwrap().to_owned();
                            attached_calls.lock().unwrap().push(s);
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "attached", "attachment": 1, "transcript": {"mode": "first_page"}}),
                            )
                            .await;
                            let view_mode = *view_server.lock().unwrap();
                            match view_mode {
                                ViewReply::Idle => {
                                    ws_snapshot(&mut ws, 1, Vec::new()).await;
                                    ws_event(&mut ws, 1, "set_busy", json!(false)).await;
                                }
                                ViewReply::Waiting => {
                                    let row = TranscriptRow::prompt_waiting(
                                        "waiting on sign-in",
                                        Some(AccountTarget::Claude),
                                    );
                                    ws_snapshot(
                                        &mut ws,
                                        1,
                                        vec![json!({"key": {"anchor": 1, "lane": "runtime", "ordinal": 0},
                                            "row": serde_json::to_value(row).unwrap()})],
                                    )
                                    .await;
                                    ws_event(&mut ws, 1, "set_busy", json!(false)).await;
                                }
                            }
                        }
                        "archive_session" => {
                            let s = op["session"].as_str().unwrap().to_owned();
                            assert_eq!(op["archived"], true);
                            archived_calls.lock().unwrap().push(s.clone());
                            ws_ok(
                                &mut ws,
                                id,
                                json!({"answer": "archive_updated", "session": s, "archived": true}),
                            )
                            .await;
                        }
                        other => panic!("unexpected op {other}"),
                    }
                }
            });
        }
    });

    let mut client = McpClient::spawn(&url, "");

    // Filtered list with machine + active_only + live_work counts.
    let (err, _, val) = client
        .tool(
            "plak_list",
            json!({"machine": "box-a", "active_only": true}),
        )
        .await;
    assert!(!err);
    let listed = val.unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session"], S1);
    assert_eq!(sessions[0]["children"], 2);
    assert_eq!(sessions[0]["processes"], 1);

    // 1. Archiving a directory-busy session is refused before sending ArchiveSession.
    let (err, text, _) = client
        .tool("plak_stop", json!({"session": S1, "mode": "archive"}))
        .await;
    assert!(err);
    assert!(text.contains("refusal busy"), "{text}");
    assert!(text.contains("plak_stop with mode stop"), "{text}");
    assert!(archived_calls.lock().unwrap().is_empty());

    // 2. Directory-idle session with a live background process is refused.
    *process_reply.lock().unwrap() = ProcessReply::Live;
    let (err, text, _) = client
        .tool("plak_stop", json!({"session": S2, "mode": "archive"}))
        .await;
    assert!(err);
    assert!(text.contains("running background processes"), "{text}");
    assert!(text.contains("refusal busy"), "{text}");
    assert!(archived_calls.lock().unwrap().is_empty());

    // 3. Unreachable /processes endpoint fails closed and refuses archive.
    *process_reply.lock().unwrap() = ProcessReply::Unavailable;
    let (err, text, _) = client
        .tool("plak_stop", json!({"session": S2, "mode": "archive"}))
        .await;
    assert!(err);
    assert!(
        text.contains("could not verify background processes"),
        "{text}"
    );
    assert!(text.contains("runner_unavailable"), "{text}");
    assert!(archived_calls.lock().unwrap().is_empty());

    // 4. Directory-idle resident session with a waiting prompt (!view.idle()) is refused.
    *process_reply.lock().unwrap() = ProcessReply::Empty;
    *view_reply.lock().unwrap() = ViewReply::Waiting;
    let (err, text, _) = client
        .tool("plak_stop", json!({"session": S2, "mode": "archive"}))
        .await;
    assert!(err);
    assert!(text.contains("active or waiting work"), "{text}");
    assert!(text.contains("refusal busy"), "{text}");
    assert!(archived_calls.lock().unwrap().is_empty());

    // 5. Resident idle session with no live processes and view.idle() archives cleanly.
    *view_reply.lock().unwrap() = ViewReply::Idle;
    let (err, _, val) = client
        .tool("plak_stop", json!({"session": S2, "mode": "archive"}))
        .await;
    assert!(!err);
    assert_eq!(
        val.unwrap(),
        json!({"session": S2, "state": "archived", "archived": true})
    );
    assert_eq!(*archived_calls.lock().unwrap(), vec![S2.to_owned()]);

    // 6. Dormant idle session with no live processes archives without attaching.
    attached_calls.lock().unwrap().clear();
    let (err, _, val) = client
        .tool("plak_stop", json!({"session": S3, "mode": "archive"}))
        .await;
    assert!(!err);
    assert_eq!(
        val.unwrap(),
        json!({"session": S3, "state": "archived", "archived": true})
    );
    assert!(attached_calls.lock().unwrap().is_empty());
    assert_eq!(
        *archived_calls.lock().unwrap(),
        vec![S2.to_owned(), S3.to_owned()]
    );

    client.close().await;
    server.abort();
}
