//! Reusable Dual-Host Black-Box Conformance Suite.
//!
//! Drives REAL `plak-client` (Wire Protocol 14 + HTTP) and raw HTTP/WS security
//! probes against ANY Plak host — `NativeHost` (in-process default or remote
//! Tailnet `plak-host`) OR Cloudflare Workers / local `workerd`:
//!
//! - **Default mode** (`PLAK_CONFORMANCE_URL` unset, runs automatically under
//!   `cargo test -p plakd-native --test dual_host_conformance`):
//!   spawns an in-process `NativeHost` + offline v3 SSE gateway + real paired
//!   `plakd-runner` and executes the complete black-box conformance suite.
//! - **External mode** (`PLAK_CONFORMANCE_URL` set):
//!   targets any running host using environment credentials:
//!   - User auth (one of):
//!     - `PLAK_CONFORMANCE_BEARER` or `PLAK_CONFORMANCE_BEARER_FILE`
//!     - `PLAK_CONFORMANCE_CF_CLIENT_ID` + `PLAK_CONFORMANCE_CF_CLIENT_SECRET`
//!   - Admin auth (one or more of):
//!     - `PLAK_CONFORMANCE_ADMIN_BEARER` or `PLAK_CONFORMANCE_ADMIN_BEARER_FILE`
//!     - `PLAK_CONFORMANCE_ADMIN_CF_CLIENT_ID` + `PLAK_CONFORMANCE_ADMIN_CF_CLIENT_SECRET`
//!     - `PLAK_CONFORMANCE_ADMIN_SOCKET` (native `0600` Unix admin socket)
//!   - Optional runner/turn settings:
//!     - `PLAK_CONFORMANCE_RUNNER` (paired runner name; auto-discovered if unset)
//!     - `PLAK_CONFORMANCE_WORKSPACE` (absolute workspace path; auto-discovered if unset)
//!     - `PLAK_CONFORMANCE_LIVE=1` (submit real turns + FTS5/fork/export/import)
//!     - `PLAK_CONFORMANCE_BOOTSTRAP_PRINCIPAL` (principal to seed if the target
//!       is a brand-new host with `revision = "0"` and `document = null`; defaults
//!       to `local@localhost` on loopback)
//!
//! Every session created, forked, or imported during the suite is tracked and
//! cleanly deleted before exit.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::unwrap_in_result,
    reason = "black-box conformance integration tests"
)]

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::fs;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use futures_util::FutureExt as _;
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::client::conn::http1 as hyper_client_http1;
use hyper::server::conn::http1 as hyper_server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use plak_client::config::HostConfig as ClientHostConfig;
use plak_client::session::{Mode, NewSession, Outcome, Until};
use plak_client::{Connection, Host as ClientHost, routes};
use plakd_core::line::cell_heap::CellHeap;
use plakd_native::auth::AuthRole;
use plakd_native::config::{EndpointOrigin, HostConfig, RunnerEntry, WebOrigin};
use plakd_native::lifecycle::NativeHost;
use plakd_native::ops::{InitHostOptions, init_host_dir, unix_admin_request};
use plakd_runner::machine::Machine;
use plakd_wire_types::hosted_settings::HostedLineTools;
use plakd_wire_types::observation::TurnPhase;
use plakd_wire_types::views::transcript::TranscriptRow;
use plakd_wire_types::wire;
use plakous::runner::protocol::VersionTriple;
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use url::Url;

const GATEWAY_KEY: &str = "dual-host-conformance-gw-key";
const GATEWAY_INSTANCE: &str = "00000000-0000-4000-8000-000000000099";
const GATEWAY_ACCOUNT: &str = "openai";

// ============================================================================
// Raw HTTP(S) and WebSocket black-box transport probes
// ============================================================================

trait ProbeIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ProbeIo for T {}
type ProbeStream = Box<dyn ProbeIo>;

struct ProbeReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ProbeReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn dial_origin(url: &Url) -> ProbeStream {
    let host = url.host_str().expect("url must have host").to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let tcp = TcpStream::connect((host.trim_matches(['[', ']']), port))
        .await
        .unwrap_or_else(|err| panic!("TCP connect to {host}:{port} failed: {err}"));
    let _ = tcp.set_nodelay(true);
    if url.scheme() == "http" {
        return Box::new(tcp);
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
    let server = ServerName::try_from(host).unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(server, tcp)
        .await
        .expect("TLS handshake failed");
    Box::new(tls)
}

async fn raw_http(
    base_url: &Url,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> ProbeReply {
    let stream = dial_origin(base_url).await;
    let (mut sender, conn) = hyper_client_http1::handshake(TokioIo::new(stream))
        .await
        .expect("HTTP/1.1 handshake failed");
    let task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let authority = base_url[url::Position::BeforeHost..url::Position::AfterPort].to_owned();
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header(http::header::HOST, authority);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let payload = body.map_or_else(Bytes::new, Bytes::copy_from_slice);
    let req = builder.body(Full::new(payload)).unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(30), sender.send_request(req))
        .await
        .expect("raw HTTP request timed out")
        .expect("raw HTTP request failed");
    let status = resp.status().as_u16();
    let resp_headers = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    task.abort();
    ProbeReply {
        status,
        headers: resp_headers,
        body: bytes,
    }
}

async fn raw_ws_upgrade_status(base_url: &Url, headers: &[(&str, &str)]) -> u16 {
    let stream = dial_origin(base_url).await;
    let mut ws_url = base_url.clone();
    let _ = ws_url.set_scheme(if base_url.scheme() == "https" {
        "wss"
    } else {
        "ws"
    });
    ws_url.set_path("/wire");
    let mut req = ws_url.as_str().into_client_request().unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            http::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::client_async(req, stream),
    )
    .await
    .expect("raw WS upgrade timed out")
    {
        Ok((mut ws, _resp)) => {
            let _ = ws.close(None).await;
            101
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => resp.status().as_u16(),
        Err(other) => panic!("unexpected WS upgrade failure: {other}"),
    }
}

// ============================================================================
// Admin abstraction (HTTP Bearer / CF Access OR Native Unix Admin Socket)
// ============================================================================

struct AdminBridge {
    base_url: Url,
    http_headers: Option<Vec<(String, String)>>,
    client_host_with_admin: Option<ClientHost>,
    unix_socket: Option<PathBuf>,
}

impl AdminBridge {
    fn available(&self) -> bool {
        self.http_headers.is_some() || self.unix_socket.is_some()
    }

    async fn try_request(
        &self,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<ProbeReply, String> {
        if let Some(auth_headers) = &self.http_headers {
            let mut merged: Vec<(&str, &str)> = auth_headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            merged.extend_from_slice(extra_headers);
            return Ok(raw_http(&self.base_url, method, path, &merged, body).await);
        }
        if let Some(sock) = &self.unix_socket {
            let reply = unix_admin_request(sock, method, path, extra_headers, body)
                .await
                .map_err(|err| format!("unix_admin_request({method} {path}) failed: {err}"))?;
            return Ok(ProbeReply {
                status: reply.status,
                headers: reply.headers,
                body: reply.body,
            });
        }
        Err("admin request called with no admin credentials configured".to_owned())
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> ProbeReply {
        self.try_request(method, path, extra_headers, body)
            .await
            .unwrap_or_else(|err| panic!("{err}"))
    }

    async fn diagnostics(&self) -> Value {
        if let Some(host) = &self.client_host_with_admin {
            return routes::diagnostics(host)
                .await
                .expect("GET /admin/diagnostics via plak-client failed");
        }
        let reply = self.request("GET", "/admin/diagnostics", &[], None).await;
        assert_eq!(
            reply.status,
            200,
            "GET /admin/diagnostics failed: {}",
            reply.body_text()
        );
        serde_json::from_slice(&reply.body).expect("diagnostics must be valid JSON")
    }

    async fn export_session(&self, session_id: &str) -> Result<Vec<u8>, String> {
        if let Some(host) = &self.client_host_with_admin {
            return routes::export(host, session_id)
                .await
                .map_err(|err| format!("GET /admin/sessions/{session_id}/export failed: {err}"));
        }
        let path = format!("/admin/sessions/{session_id}/export");
        let reply = self.try_request("GET", &path, &[], None).await?;
        if reply.status != 200 {
            return Err(format!(
                "GET {path} failed ({}): {}",
                reply.status,
                reply.body_text()
            ));
        }
        Ok(reply.body)
    }

    async fn import_session(&self, doc: Vec<u8>) -> Result<Value, String> {
        if let Some(host) = &self.client_host_with_admin {
            return routes::import(host, doc)
                .await
                .map_err(|err| format!("POST /admin/import failed: {err}"));
        }
        let reply = self
            .try_request(
                "POST",
                "/admin/import",
                &[("content-type", "application/json")],
                Some(&doc),
            )
            .await?;
        if !matches!(reply.status, 200 | 202) {
            return Err(format!(
                "POST /admin/import failed ({}): {}",
                reply.status,
                reply.body_text()
            ));
        }
        serde_json::from_slice(&reply.body)
            .map_err(|err| format!("import response not valid JSON: {err}"))
    }
}

// ============================================================================
// In-process NativeHost + Offline Gateway + Real Runner (default mode)
// ============================================================================

fn private_tempdir(prefix: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap();
    let canonical = fs::canonicalize(dir.path()).unwrap();
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
    (dir, canonical)
}

fn write_private_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn free_loopback_addr() -> SocketAddr {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn os_machine_id() -> String {
    #[cfg(target_os = "linux")]
    let raw = fs::read_to_string("/etc/machine-id").expect("/etc/machine-id must be readable");
    #[cfg(target_os = "macos")]
    let raw = {
        let output = Command::new("/usr/sbin/ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
            .expect("ioreg must succeed on macOS");
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                key.contains("\"IOPlatformUUID\"")
                    .then(|| value.trim().trim_matches('"').to_owned())
            })
            .expect("IOPlatformUUID must be present")
    };
    raw.trim().to_ascii_lowercase()
}

fn init_git_workspace(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("README.md"), "# dual-host conformance\n").unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "conformance@example.test"]);
    run(&["config", "user.name", "Conformance Test"]);
    run(&["add", "README.md"]);
    run(&["commit", "-q", "-m", "initial"]);
}

fn minimal_settings_json(principal: &str) -> String {
    json!({
        "revision": 1,
        "default_profile": { "root": "coder", "working_set": [] },
        "profiles": {},
        "templates": {
            "coder": {
                "account": GATEWAY_ACCOUNT,
                "model": "gpt-5.6-luna",
                "effort": "low",
                "composition": "direct",
                "protocol": "auto",
                "description": "Conformance root agent",
                "max_tier": "mutate",
                "tools": [],
                "spawns": [],
                "may_adopt": false,
                "delegation": "explicit",
                "requires_native_mint": false,
                "show_model": false
            }
        },
        "prompts": { "variant": "parity" },
        "tools": {
            "web_search_max_uses": 1,
            "web_search_allowed_domains": [],
            "web_search_blocked_domains": [],
            "x_search_allowed_handles": []
        },
        "principals": [principal],
        "subagents": false,
        "max_model_rounds": 6,
        "compaction_enabled": false
    })
    .to_string()
}

struct OfflineGatewayState {
    next_id: AtomicU64,
    next_resp: AtomicU64,
    reservations: Mutex<HashMap<String, Value>>,
    transmissions: Mutex<HashMap<String, Vec<String>>>,
    invalid: AtomicU64,
}

struct OfflineGateway {
    addr: SocketAddr,
    state: Arc<OfflineGatewayState>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for OfflineGateway {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

impl OfflineGateway {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(OfflineGatewayState {
            next_id: AtomicU64::new(0),
            next_resp: AtomicU64::new(0),
            reservations: Mutex::new(HashMap::new()),
            transmissions: Mutex::new(HashMap::new()),
            invalid: AtomicU64::new(0),
        });
        let (stop, mut stop_rx) = watch::channel(false);
        let serve_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let _ = stream.set_nodelay(true);
                        let st = Arc::clone(&serve_state);
                        tokio::spawn(async move {
                            let service = service_fn(move |req| {
                                let st = Arc::clone(&st);
                                async move { Ok::<_, Infallible>(handle_gw_req(st, req).await) }
                            });
                            let _ = hyper_server_http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        });
                    }
                }
            }
        });
        Self {
            addr,
            state,
            stop,
            task,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn gw_now_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn gw_account_binding() -> String {
    "11".repeat(32)
}

fn gw_facts_json() -> Value {
    json!({
        "account": GATEWAY_ACCOUNT,
        "instance": GATEWAY_INSTANCE,
        "observed_at_unix_ms": gw_now_ms(),
        "credential": {
            "status": "ready",
            "generation": 1,
            "access_expires_at_unix_ms": null,
            "selection_epoch_digest": null
        },
        "identity": {
            "account_binding": gw_account_binding(),
            "credential_authority": "22".repeat(32),
            "email": null,
            "plan": null
        },
        "wire_identity": { "key_binding": "33".repeat(32) },
        "profile": null,
        "key": {
            "source": "environment",
            "fingerprint": "44".repeat(32),
            "env_var": null
        }
    })
}

fn gw_json(status: StatusCode, value: &Value) -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(value.to_string())).boxed())
        .unwrap()
}

fn gw_empty(status: StatusCode) -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::new()).boxed())
        .unwrap()
}

fn relay_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    let len = u32::try_from(payload.len()).expect("frame fits u32");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn relay_data_frame(seq: u64, offset: u64, bytes: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(16 + bytes.len());
    payload.extend_from_slice(&seq.to_be_bytes());
    payload.extend_from_slice(&offset.to_be_bytes());
    payload.extend_from_slice(bytes);
    relay_frame(2, &payload)
}

fn extract_item_text(item: &Value) -> String {
    match &item["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

enum GwStep {
    Text(String),
    ToolCall { name: String, args: Value },
}

fn gw_script(body: &Value) -> GwStep {
    let input = body["input"].as_array().cloned().unwrap_or_default();
    let users: Vec<String> = input
        .iter()
        .filter(|item| item["role"].as_str() == Some("user"))
        .map(extract_item_text)
        .collect();
    let prompt = users.last().cloned().unwrap_or_default();

    let last_user_idx = input
        .iter()
        .rposition(|item| item["role"].as_str() == Some("user"))
        .unwrap_or(0);
    let turn_items = &input[last_user_idx..];
    let turn_calls: Vec<&Value> = turn_items
        .iter()
        .filter(|item| item["type"].as_str() == Some("function_call"))
        .collect();
    let output_of = |name: &str| -> Option<String> {
        let call = turn_calls
            .iter()
            .rev()
            .find(|item| item["name"].as_str() == Some(name))?;
        let call_id = call["call_id"].as_str()?;
        let result = turn_items.iter().find(|item| {
            item["type"].as_str() == Some("function_call_output")
                && item["call_id"].as_str() == Some(call_id)
        })?;
        Some(match &result["output"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    };

    if let Some(query) = prompt.strip_prefix("recall ") {
        if turn_calls.is_empty() {
            return GwStep::ToolCall {
                name: "tool_call".to_owned(),
                args: json!({
                    "name": "sessions_search",
                    "arguments": json!({ "query": query.trim() }).to_string()
                }),
            };
        }
        return GwStep::Text(format!(
            "recalled: {}",
            output_of("tool_call").unwrap_or_default()
        ));
    }
    if prompt.starts_with("history") {
        let prior = if users.len() > 1 {
            users[..users.len() - 1].join(" | ")
        } else {
            String::new()
        };
        return GwStep::Text(format!("history: {prior}"));
    }
    GwStep::Text(format!("echo {prompt}"))
}

fn build_sse(resp_num: u64, model: &str, step: &GwStep) -> Vec<String> {
    let id = format!("resp_dh_{resp_num}");
    let mut output = Vec::new();
    let mut stream = vec![json!({
        "type": "response.created",
        "response": { "id": id, "object": "response", "status": "in_progress", "model": model }
    })];
    match step {
        GwStep::Text(text) => {
            let part = json!({ "type": "output_text", "text": text, "annotations": [] });
            let msg_id = format!("msg_{id}");
            let message = json!({
                "type": "message",
                "id": msg_id,
                "role": "assistant",
                "status": "completed",
                "content": [part]
            });
            stream.push(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "message", "id": msg_id, "role": "assistant", "status": "in_progress", "content": [] }
            }));
            stream.push(json!({
                "type": "response.content_part.added",
                "output_index": 0,
                "content_index": 0,
                "item_id": msg_id,
                "part": { "type": "output_text", "text": "", "annotations": [] }
            }));
            stream.push(json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "content_index": 0,
                "item_id": msg_id,
                "delta": text
            }));
            stream.push(json!({
                "type": "response.output_text.done",
                "output_index": 0,
                "content_index": 0,
                "item_id": msg_id,
                "text": text
            }));
            stream.push(json!({
                "type": "response.content_part.done",
                "output_index": 0,
                "content_index": 0,
                "item_id": msg_id,
                "part": part
            }));
            stream.push(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": message
            }));
            output.push(message);
        }
        GwStep::ToolCall { name, args } => {
            let args_str = args.to_string();
            let item_id = format!("fc_{id}");
            let call_id = format!("call_{id}");
            let item = json!({
                "type": "function_call",
                "id": item_id,
                "status": "completed",
                "call_id": call_id,
                "name": name,
                "arguments": args_str
            });
            stream.push(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": item_id,
                    "status": "in_progress",
                    "call_id": call_id,
                    "name": name,
                    "arguments": ""
                }
            }));
            stream.push(json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": item_id,
                "delta": args_str
            }));
            stream.push(json!({
                "type": "response.function_call_arguments.done",
                "output_index": 0,
                "item_id": item_id,
                "arguments": args_str
            }));
            stream.push(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": item
            }));
            output.push(item);
        }
    }
    stream.push(json!({
        "type": "response.completed",
        "response": {
            "id": id,
            "object": "response",
            "status": "completed",
            "model": model,
            "output": output,
            "usage": { "input_tokens": 18, "output_tokens": 9, "total_tokens": 27 }
        }
    }));
    stream
        .into_iter()
        .enumerate()
        .map(|(seq, mut event)| {
            event["sequence_number"] = json!(seq);
            format!("data: {event}\n\n")
        })
        .collect()
}

fn stream_relay(parts: Vec<String>, cursor: u64) -> Response<BoxBody<Bytes, Infallible>> {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    let head = json!({
        "status": 200,
        "headers": [
            ["content-type", b64("text/event-stream")],
            ["x-request-id", b64("req-dh")],
        ]
    });
    let mut frames = vec![relay_frame(1, head.to_string().as_bytes())];
    let mut offset = 0_u64;
    for (idx, part) in parts.into_iter().enumerate() {
        let seq = u64::try_from(idx).unwrap_or(u64::MAX);
        let bytes = part.as_bytes();
        if offset >= cursor {
            frames.push(relay_data_frame(seq, offset, bytes));
        }
        offset += u64::try_from(bytes.len()).unwrap_or(0);
    }
    frames.push(relay_frame(
        4,
        json!({ "outcome": "complete" }).to_string().as_bytes(),
    ));
    let stream = futures_util::stream::iter(
        frames
            .into_iter()
            .map(|chunk| Ok::<Frame<Bytes>, Infallible>(Frame::data(Bytes::from(chunk)))),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(
            http::header::CONTENT_TYPE,
            "application/vnd.plak.relay-frames",
        )
        .header("plak-gateway-cursor", cursor.to_string())
        .body(StreamBody::new(stream).boxed())
        .unwrap()
}

async fn handle_gw_req(
    state: Arc<OfflineGatewayState>,
    req: Request<Incoming>,
) -> Response<BoxBody<Bytes, Infallible>> {
    let key_ok = req
        .headers()
        .get("plak-gateway-key")
        .and_then(|v| v.to_str().ok())
        == Some(GATEWAY_KEY);
    if !key_ok {
        return gw_empty(StatusCode::FORBIDDEN);
    }
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let tx_hdr = req
        .headers()
        .get("plak-gateway-transmission")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if method == Method::GET && path == "/versions" {
        return gw_json(
            StatusCode::OK,
            &json!({ "versions": [2, 3], "instance": GATEWAY_INSTANCE }),
        );
    }
    if method != Method::POST {
        state.invalid.fetch_add(1, Ordering::Relaxed);
        return gw_empty(StatusCode::BAD_REQUEST);
    }
    let Ok(collected) = req.into_body().collect().await else {
        return gw_empty(StatusCode::BAD_REQUEST);
    };
    let bytes = collected.to_bytes();

    match path.as_str() {
        "/v3/admin" => {
            let Ok(call) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            };
            let named = call["accounts"].as_array().cloned().unwrap_or_default();
            let row = json!({ "facts": gw_facts_json(), "last_refresh": null });
            if named.is_empty() || (named.len() == 1 && named[0].as_str() == Some(GATEWAY_ACCOUNT))
            {
                gw_json(
                    StatusCode::OK,
                    &json!({ "response": "status", "rows": [row] }),
                )
            } else {
                gw_json(
                    StatusCode::OK,
                    &json!({ "response": "refused", "refusal": { "reason": "wrong_account_class" } }),
                )
            }
        }
        "/v3/facts" => gw_json(StatusCode::OK, &json!({ "facts": [gw_facts_json()] })),
        "/v3/reserve" => {
            let Ok(reservation) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            };
            let n = state.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("00000000-0000-4000-8000-{n:012}");
            state
                .reservations
                .lock()
                .unwrap()
                .insert(id.clone(), reservation);
            gw_json(
                StatusCode::OK,
                &json!({ "instance": GATEWAY_INSTANCE, "id": id }),
            )
        }
        "/v3/cancel" => {
            if let Ok(token) = serde_json::from_slice::<Value>(&bytes)
                && let Some(id) = token["id"].as_str()
            {
                state.reservations.lock().unwrap().remove(id);
            }
            gw_json(StatusCode::OK, &json!("claimed"))
        }
        "/v3/attach" => {
            let Ok(attach) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            };
            let tx_id = attach["transmission"]["id"].as_str().unwrap_or_default();
            let cursor = attach["cursor"].as_u64().unwrap_or(0);
            let parts = state.transmissions.lock().unwrap().get(tx_id).cloned();
            if let Some(parts) = parts {
                stream_relay(parts, cursor)
            } else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                gw_empty(StatusCode::BAD_REQUEST)
            }
        }
        "/v3/relay" => {
            if bytes.len() < 4 {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            }
            let env_len =
                usize::try_from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                    .unwrap_or(0);
            if 4 + env_len > bytes.len() {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            }
            let Ok(body) = serde_json::from_slice::<Value>(&bytes[4 + env_len..]) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            };
            let Some((seen_instance, tx_id)) = tx_hdr.as_deref().and_then(|h| h.split_once('.'))
            else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            };
            if seen_instance != GATEWAY_INSTANCE
                || state.reservations.lock().unwrap().remove(tx_id).is_none()
            {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty(StatusCode::BAD_REQUEST);
            }
            let resp_num = state.next_resp.fetch_add(1, Ordering::SeqCst) + 1;
            let model = body["model"].as_str().unwrap_or("gpt-5.6-luna");
            let step = gw_script(&body);
            let parts = build_sse(resp_num, model, &step);
            state
                .transmissions
                .lock()
                .unwrap()
                .insert(tx_id.to_owned(), parts.clone());
            stream_relay(parts, 0)
        }
        _ => {
            state.invalid.fetch_add(1, Ordering::Relaxed);
            gw_empty(StatusCode::NOT_FOUND)
        }
    }
}

struct LocalRunnerGuard {
    serve_task: tokio::task::JoinHandle<()>,
    uplink_task: tokio::task::JoinHandle<()>,
    socket_path: PathBuf,
}

impl Drop for LocalRunnerGuard {
    fn drop(&mut self) {
        self.uplink_task.abort();
        self.serve_task.abort();
        let _ = fs::remove_file(&self.socket_path);
    }
}

struct InProcessNativeTarget {
    _dir: tempfile::TempDir,
    gateway: OfflineGateway,
    host: Option<NativeHost>,
    runner: Option<LocalRunnerGuard>,
}

impl InProcessNativeTarget {
    async fn shutdown(mut self) {
        self.runner.take();
        if let Some(host) = self.host.take() {
            host.drain(Duration::from_secs(5), true).await.unwrap();
        }
        assert_eq!(
            self.gateway.state.invalid.load(Ordering::Relaxed),
            0,
            "offline gateway saw unexpected/invalid requests"
        );
        drop(self.gateway);
    }
}

// ============================================================================
// Target Resolver (Default In-Process NativeHost OR External Host via Env)
// ============================================================================

struct ConformanceTarget {
    label: String,
    base_url: Url,
    origin: String,
    client_host: ClientHost,
    user_headers: Vec<(String, String)>,
    uses_cf_access: bool,
    admin: AdminBridge,
    runner_hint: Option<String>,
    workspace_hint: Option<String>,
    /// True in default in-process mode (scripted offline gateway).
    offline_scripted_gateway: bool,
    /// True when submitting model turns is enabled (default mode or `PLAK_CONFORMANCE_LIVE=1`).
    run_turns: bool,
    /// Principal to seed if the target is a blank fresh host (`revision == "0"` and `document == null`).
    /// `None` on non-loopback hosts unless `PLAK_CONFORMANCE_BOOTSTRAP_PRINCIPAL` is explicitly set.
    bootstrap_principal: Option<String>,
    _temp_creds: Option<tempfile::TempDir>,
    in_process: Option<InProcessNativeTarget>,
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        None => false,
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_secret_value(raw_env: &str, file_env: &str) -> Option<String> {
    if let Some(val) = non_empty_env(raw_env) {
        return Some(val);
    }
    if let Some(path) = non_empty_env(file_env) {
        return Some(
            fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("failed to read {file_env}={path}: {err}"))
                .trim()
                .to_owned(),
        );
    }
    None
}

async fn wait_for_unix_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if UnixStream::connect(path).await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for runner daemon socket {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_until(timeout: Duration, label: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

impl ConformanceTarget {
    async fn resolve() -> Self {
        if let Some(url_str) = non_empty_env("PLAK_CONFORMANCE_URL") {
            Self::from_external_env(&url_str)
        } else {
            Self::start_in_process_native().await
        }
    }

    fn from_external_env(url_str: &str) -> Self {
        let base_url = Url::parse(url_str)
            .unwrap_or_else(|err| panic!("invalid PLAK_CONFORMANCE_URL {url_str:?}: {err}"));
        let origin = base_url.origin().ascii_serialization();
        let (cred_dir, cred_root) = private_tempdir("plak-dh-creds-");

        let mut host_cfg = ClientHostConfig {
            url: origin.clone(),
            ..ClientHostConfig::default()
        };
        let mut user_headers = Vec::new();
        let uses_cf_access;

        if let (Some(cf_id), Some(cf_secret)) = (
            non_empty_env("PLAK_CONFORMANCE_CF_CLIENT_ID"),
            non_empty_env("PLAK_CONFORMANCE_CF_CLIENT_SECRET"),
        ) {
            let access_file = cred_root.join("user-access.cred");
            write_private_file(&access_file, &format!("{cf_id}\n{cf_secret}\n"));
            host_cfg.access_file = Some(access_file);
            user_headers.push(("cf-access-client-id".to_owned(), cf_id));
            user_headers.push(("cf-access-client-secret".to_owned(), cf_secret));
            uses_cf_access = true;
        } else if let Some(bearer) =
            read_secret_value("PLAK_CONFORMANCE_BEARER", "PLAK_CONFORMANCE_BEARER_FILE")
        {
            let bearer_file = cred_root.join("user-bearer.cred");
            write_private_file(&bearer_file, &format!("{bearer}\n"));
            host_cfg.bearer_file = Some(bearer_file);
            user_headers.push(("authorization".to_owned(), format!("Bearer {bearer}")));
            uses_cf_access = false;
        } else {
            panic!(
                "PLAK_CONFORMANCE_URL is set, so set either PLAK_CONFORMANCE_BEARER(_FILE) \
                 or PLAK_CONFORMANCE_CF_CLIENT_ID + PLAK_CONFORMANCE_CF_CLIENT_SECRET"
            );
        }

        let mut admin_http_headers = None;
        if let (Some(cf_id), Some(cf_secret)) = (
            non_empty_env("PLAK_CONFORMANCE_ADMIN_CF_CLIENT_ID"),
            non_empty_env("PLAK_CONFORMANCE_ADMIN_CF_CLIENT_SECRET"),
        ) {
            let admin_file = cred_root.join("admin-access.cred");
            write_private_file(&admin_file, &format!("{cf_id}\n{cf_secret}\n"));
            host_cfg.admin_file = Some(admin_file);
            admin_http_headers = Some(vec![
                ("cf-access-client-id".to_owned(), cf_id),
                ("cf-access-client-secret".to_owned(), cf_secret),
            ]);
        } else if let Some(admin_bearer) = read_secret_value(
            "PLAK_CONFORMANCE_ADMIN_BEARER",
            "PLAK_CONFORMANCE_ADMIN_BEARER_FILE",
        ) {
            let admin_file = cred_root.join("admin-bearer.cred");
            write_private_file(&admin_file, &format!("{admin_bearer}\n"));
            host_cfg.admin_file = Some(admin_file);
            admin_http_headers = Some(vec![(
                "authorization".to_owned(),
                format!("Bearer {admin_bearer}"),
            )]);
        }

        let unix_socket = non_empty_env("PLAK_CONFORMANCE_ADMIN_SOCKET").map(PathBuf::from);
        let client_host = ClientHost::new("conformance-external".to_owned(), host_cfg)
            .expect("valid external ClientHost");
        let client_host_with_admin = admin_http_headers.as_ref().map(|_| client_host.clone());

        let run_turns = non_empty_env("PLAK_CONFORMANCE_LIVE")
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"));
        let bootstrap_principal = non_empty_env("PLAK_CONFORMANCE_BOOTSTRAP_PRINCIPAL")
            .or_else(|| is_loopback_url(&base_url).then(|| "local@localhost".to_owned()));

        Self {
            label: format!("external({origin})"),
            base_url: base_url.clone(),
            origin,
            client_host,
            user_headers,
            uses_cf_access,
            admin: AdminBridge {
                base_url,
                http_headers: admin_http_headers,
                client_host_with_admin,
                unix_socket,
            },
            runner_hint: non_empty_env("PLAK_CONFORMANCE_RUNNER"),
            workspace_hint: non_empty_env("PLAK_CONFORMANCE_WORKSPACE"),
            offline_scripted_gateway: false,
            run_turns,
            bootstrap_principal,
            _temp_creds: Some(cred_dir),
            in_process: None,
        }
    }

    async fn start_in_process_native() -> Self {
        let (dir, root) = private_tempdir("plak-dh-native-");
        let workspace = root.join("workspace");
        init_git_workspace(&workspace);
        let gateway = OfflineGateway::start().await;

        let bootstrap_listen = free_loopback_addr();
        let init = init_host_dir(&InitHostOptions {
            state_dir: root.join("state"),
            config_dir: root.join("config"),
            listen: bootstrap_listen.to_string(),
            web_origin: format!("http://{bootstrap_listen}"),
            admin_socket: None,
            generate_relay_token: true,
            overwrite_config: false,
        })
        .unwrap();
        let gw_key_file = root.join("config").join("gateway.key");
        write_private_file(&gw_key_file, &format!("{GATEWAY_KEY}\n"));
        let relay_token = fs::read_to_string(init.runner_relay_token_path.as_ref().unwrap())
            .unwrap()
            .trim()
            .to_owned();
        let host_edge_pub = init.runner_edge_public_key.clone();

        let first_cfg = HostConfig::load(&init.config_path).unwrap();
        let first_host = NativeHost::start(first_cfg).await.unwrap();
        let home_id = first_host.home_id().to_owned();
        first_host
            .drain(Duration::from_secs(3), true)
            .await
            .unwrap();

        let machine_id = os_machine_id();
        let machine_hex = sha256_hex(machine_id.as_bytes());
        let listen = free_loopback_addr();
        let web_origin = format!("http://{listen}");
        let relay_path = format!("/v1/local/{machine_hex}/{home_id}");
        let relay_ws_url = format!("ws://{listen}{relay_path}");

        let runner_home_dir = root.join("rhome");
        fs::create_dir_all(&runner_home_dir).unwrap();
        fs::set_permissions(&runner_home_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let runner_edge_key = runner_home_dir.join("edge.key");
        let mut pub_out = Vec::new();
        plakd_runner::edge::key_command(&runner_edge_key, Some(false), &mut pub_out).unwrap();
        let runner_pub = String::from_utf8(pub_out).unwrap().trim().to_owned();

        let runner_relay_token_file = runner_home_dir.join("relay.token");
        write_private_file(&runner_relay_token_file, &format!("{relay_token}\n"));

        let runner_machine = Machine {
            home: runner_home_dir,
            version: VersionTriple::current("native", "native"),
            host_instance: uuid::Uuid::new_v4().to_string(),
        };
        let runner_id = runner_machine.runner_home().runner_id().unwrap();
        let runner_toml = format!(
            "roots = [{}]\nidle_exit_seconds = 300\n\n[edge]\nurl = {}\nkey_file = {}\ntoken_file = {}\n",
            serde_json::to_string(&workspace.display().to_string()).unwrap(),
            serde_json::to_string(&relay_ws_url).unwrap(),
            serde_json::to_string(&runner_edge_key.display().to_string()).unwrap(),
            serde_json::to_string(&runner_relay_token_file.display().to_string()).unwrap(),
        );
        write_private_file(&runner_machine.runner_home().config_path(), &runner_toml);

        let mut allow_out = Vec::new();
        plakd_runner::machine::allow(
            &runner_machine,
            &home_id,
            Some(&host_edge_pub),
            &mut allow_out,
        )
        .unwrap();

        let mut runners = BTreeMap::new();
        runners.insert(
            "devbox".to_owned(),
            RunnerEntry {
                relay: relay_ws_url.clone(),
                runner_key: runner_pub.clone(),
                runner_id: runner_id.clone(),
                machine_id: machine_id.clone(),
                os: Some(std::env::consts::OS.to_owned()),
            },
        );
        let host_cfg = HostConfig {
            state_dir: root.join("state"),
            config_dir: root.join("config"),
            listen,
            admin_socket: root.join("state").join("admin.sock"),
            web_origin: WebOrigin::parse(&web_origin).unwrap(),
            gateway_url: Some(EndpointOrigin::parse(&gateway.url(), false).unwrap()),
            gateway_key_file: Some(gw_key_file),
            runner_edge_key_file: root.join("config").join("runner-edge.key"),
            runner_relay_token_file: root.join("config").join("runner-relay.token"),
            tokens_file: root.join("config").join("tokens.toml"),
            cookie_key_file: root.join("config").join("cookie.key"),
            runners_file: root.join("state").join("runners.toml"),
            assets_dir: None,
            line_warm_ms: 60_000,
            max_open_actors: 32,
            worker_shards: 2,
            code_mode_heap_mib: CellHeap::default(),
            line_tools: HostedLineTools::default(),
            runners,
        };
        let host = NativeHost::start(host_cfg).await.unwrap();

        let user_token = host
            .token_auth()
            .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
            .unwrap()
            .as_str()
            .to_owned();
        let owner_token = host
            .token_auth()
            .add_token("ops", "ops@example.test", AuthRole::Owner, 1_700_000_001)
            .unwrap()
            .as_str()
            .to_owned();

        let bearer_file = root.join("client-bearer.token");
        let admin_file = root.join("client-admin.token");
        write_private_file(&bearer_file, &format!("{user_token}\n"));
        write_private_file(&admin_file, &format!("{owner_token}\n"));

        let socket_path = plakd_runner::machine::checked_socket(&runner_machine.runner_home())
            .expect("runner socket path");
        let serve_machine = runner_machine.clone();
        let serve_task = tokio::spawn(async move {
            let _ = plakd_runner::machine::serve(&serve_machine).await;
        });
        wait_for_unix_socket(&socket_path, Duration::from_secs(10)).await;
        let uplink_machine = runner_machine.clone();
        let uplink_task = tokio::spawn(async move {
            let _ = plakd_runner::edge::uplink(&uplink_machine).await;
        });

        let runner_link = Arc::clone(host.runner_link().expect("runner_link configured"));
        wait_until(Duration::from_secs(10), "runner uplink online", || {
            runner_link
                .runner_presence("local", &machine_hex, &home_id)
                .online
        })
        .await;

        let pair_resp = unix_admin_request(
            host.admin_socket(),
            "POST",
            "/admin/runners/devbox/pair",
            &[("content-type", "application/json")],
            Some(
                json!({
                    "relay": relay_ws_url,
                    "runner_key": runner_pub,
                })
                .to_string()
                .as_bytes(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(pair_resp.status, 200, "pair failed: {:?}", pair_resp.body);

        let put_resp = unix_admin_request(
            host.admin_socket(),
            "PUT",
            "/admin/settings",
            &[("if-match", "\"0\""), ("content-type", "application/json")],
            Some(minimal_settings_json("alice@example.test").as_bytes()),
        )
        .await
        .unwrap();
        assert_eq!(put_resp.status, 204);

        let base_url = Url::parse(&web_origin).unwrap();
        let admin_socket = host.admin_socket().to_path_buf();
        let client_host = ClientHost::new(
            "conformance-native".to_owned(),
            ClientHostConfig {
                url: web_origin.clone(),
                bearer_file: Some(bearer_file),
                admin_file: Some(admin_file),
                machine: Some("devbox".to_owned()),
                workspace: Some(workspace.display().to_string()),
                ..ClientHostConfig::default()
            },
        )
        .unwrap();

        Self {
            label: format!("in-process-native({web_origin})"),
            base_url: base_url.clone(),
            origin: web_origin,
            client_host: client_host.clone(),
            user_headers: vec![("authorization".to_owned(), format!("Bearer {user_token}"))],
            uses_cf_access: false,
            admin: AdminBridge {
                base_url,
                http_headers: Some(vec![(
                    "authorization".to_owned(),
                    format!("Bearer {owner_token}"),
                )]),
                client_host_with_admin: Some(client_host),
                unix_socket: Some(admin_socket),
            },
            runner_hint: Some("devbox".to_owned()),
            workspace_hint: Some(workspace.display().to_string()),
            offline_scripted_gateway: true,
            run_turns: true,
            bootstrap_principal: Some("alice@example.test".to_owned()),
            _temp_creds: None,
            in_process: Some(InProcessNativeTarget {
                _dir: dir,
                gateway,
                host: Some(host),
                runner: Some(LocalRunnerGuard {
                    serve_task,
                    uplink_task,
                    socket_path,
                }),
            }),
        }
    }

    async fn shutdown(self) {
        if let Some(in_process) = self.in_process {
            in_process.shutdown().await;
        }
    }
}

// ============================================================================
// Black-Box Conformance Phases (Identical Across NativeHost & Cloudflare/workerd)
// ============================================================================

async fn run_prompt_and_settle(
    conn: &mut Connection,
    view: &mut plak_client::session::View,
    text: &str,
) -> Result<String, String> {
    let sent = conn
        .submit(view, Mode::Prompt, text.to_owned(), Vec::new())
        .await
        .map_err(|err| format!("submit prompt {text:?} failed: {err}"))?;
    let finished = conn
        .wait(
            view,
            Some((sent, Until::Ended)),
            Some(Instant::now() + Duration::from_secs(60)),
            &mut |_| {},
        )
        .await
        .map_err(|err| format!("wait for turn end ({text:?}) failed: {err}"))?;
    if !matches!(
        finished.outcome,
        Outcome::Ended {
            phase: TurnPhase::Completed,
            ..
        }
    ) {
        return Err(format!(
            "expected Completed turn for {text:?}, got {:?}",
            finished.outcome
        ));
    }
    let settled = conn.settle(view, &finished).await;
    settled
        .text
        .ok_or_else(|| format!("expected settled assistant text for {text:?}"))
}

fn is_auth_refusal(status: u16, uses_cf_access: bool) -> bool {
    matches!(status, 401 | 403) || (uses_cf_access && status == 302)
}

async fn phase_a_auth_roles_and_csrf(target: &ConformanceTarget) {
    let user_hdrs: Vec<(&str, &str)> = target
        .user_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    // 1. Unauthenticated / wrong-token refusals on browser and admin routes.
    //    (On Cloudflare Access-protected hosts, Access may answer 302 to login.)
    for path in [
        "/api/settings",
        "/api/gateway/status",
        "/admin/settings",
        "/admin/diagnostics",
    ] {
        let resp = raw_http(&target.base_url, "GET", path, &[], None).await;
        assert!(
            is_auth_refusal(resp.status, target.uses_cf_access),
            "{}: unauthenticated GET {path} must be refused, got {}",
            target.label,
            resp.status
        );
    }

    let bogus_bearer = raw_http(
        &target.base_url,
        "GET",
        "/api/settings",
        &[(
            "authorization",
            "Bearer invalid-conformance-token-000000000000000",
        )],
        None,
    )
    .await;
    assert!(
        is_auth_refusal(bogus_bearer.status, target.uses_cf_access),
        "{}: bogus bearer on /api/settings must be refused, got {}",
        target.label,
        bogus_bearer.status
    );

    // 2. Role isolation: user credential refused on `/admin/*`.
    for path in ["/admin/settings", "/admin/diagnostics"] {
        let resp = raw_http(&target.base_url, "GET", path, &user_hdrs, None).await;
        assert!(
            is_auth_refusal(resp.status, target.uses_cf_access),
            "{}: user credential must be refused on {path}, got {}",
            target.label,
            resp.status
        );
    }

    // 3. Role isolation: owner HTTP credential (when distinct) refused on `/api/settings`.
    if let Some(admin_hdrs_owned) = &target.admin.http_headers
        && *admin_hdrs_owned != target.user_headers
    {
        let admin_hdrs: Vec<(&str, &str)> = admin_hdrs_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let owner_on_api =
            raw_http(&target.base_url, "GET", "/api/settings", &admin_hdrs, None).await;
        assert!(
            is_auth_refusal(owner_on_api.status, target.uses_cf_access),
            "{}: owner credential must be refused on /api/settings, got {}",
            target.label,
            owner_on_api.status
        );

        // Admin routes MUST refuse any `Origin` header (`plakd_core::ingress::decide`).
        let mut admin_with_origin = admin_hdrs.clone();
        admin_with_origin.push(("origin", target.origin.as_str()));
        let admin_origin_resp = raw_http(
            &target.base_url,
            "GET",
            "/admin/settings",
            &admin_with_origin,
            None,
        )
        .await;
        assert_eq!(
            admin_origin_resp.status, 403,
            "{}: /admin/settings with Origin header must be refused with 403",
            target.label
        );
    }

    // 4. CSRF `Origin` enforcement on mutating browser API (`POST /api/gateway/status`).
    let missing_origin = raw_http(
        &target.base_url,
        "POST",
        "/api/gateway/status",
        &user_hdrs,
        Some(b"{}"),
    )
    .await;
    assert_eq!(
        missing_origin.status, 403,
        "{}: POST /api/gateway/status without Origin must be 403",
        target.label
    );

    let mut foreign_hdrs = user_hdrs.clone();
    foreign_hdrs.push(("origin", "https://evil.example"));
    let foreign_origin = raw_http(
        &target.base_url,
        "POST",
        "/api/gateway/status",
        &foreign_hdrs,
        Some(b"{}"),
    )
    .await;
    assert_eq!(
        foreign_origin.status, 403,
        "{}: POST /api/gateway/status with foreign Origin must be 403",
        target.label
    );

    // 5. WebSocket `/wire` upgrade auth & CSRF enforcement.
    let unauth_ws =
        raw_ws_upgrade_status(&target.base_url, &[("origin", target.origin.as_str())]).await;
    assert!(
        is_auth_refusal(unauth_ws, target.uses_cf_access),
        "{}: unauthenticated /wire upgrade must be refused, got {unauth_ws}",
        target.label
    );

    let missing_origin_ws = raw_ws_upgrade_status(&target.base_url, &user_hdrs).await;
    assert_eq!(
        missing_origin_ws, 403,
        "{}: /wire upgrade without Origin must be 403, got {missing_origin_ws}",
        target.label
    );

    let foreign_origin_ws = raw_ws_upgrade_status(&target.base_url, &foreign_hdrs).await;
    assert_eq!(
        foreign_origin_ws, 403,
        "{}: /wire upgrade with foreign Origin must be 403, got {foreign_origin_ws}",
        target.label
    );

    // 6. Browser method refusal: `DELETE /api/settings` -> 405.
    //    On Cloudflare Access hosts, present user credentials so the request crosses
    //    Access to reach the Worker; on non-Access hosts, verify unauthenticated 405.
    let method_hdrs: &[(&str, &str)] = if target.uses_cf_access {
        &user_hdrs
    } else {
        &[]
    };
    let bad_method = raw_http(
        &target.base_url,
        "DELETE",
        "/api/settings",
        method_hdrs,
        None,
    )
    .await;
    assert_eq!(
        bad_method.status, 405,
        "{}: DELETE /api/settings must return 405",
        target.label
    );
}

async fn phase_b_http_settings_etag_and_admin(target: &ConformanceTarget) {
    // Bootstrap a brand-new blank host (e.g. freshly started `deploy/cloudflare/host/local/run.sh`)
    // ONLY on loopback hosts or when `PLAK_CONFORMANCE_BOOTSTRAP_PRINCIPAL` is explicitly set.
    if target.admin.available() {
        let initial = target
            .admin
            .request("GET", "/admin/settings", &[], None)
            .await;
        assert_eq!(
            initial.status,
            200,
            "{}: GET /admin/settings failed: {}",
            target.label,
            initial.body_text()
        );
        let etag = initial.header("etag").unwrap_or_default().to_owned();
        let doc: Value = serde_json::from_slice(&initial.body).unwrap();
        if etag == "\"0\"" && doc.is_null() {
            let principal = target.bootstrap_principal.as_deref().unwrap_or_else(|| {
                panic!(
                    "{}: target host has blank settings (revision \"0\"); \
                     refusing to auto-seed non-loopback host without \
                     PLAK_CONFORMANCE_BOOTSTRAP_PRINCIPAL",
                    target.label
                )
            });
            let seeded = minimal_settings_json(principal);
            let put = target
                .admin
                .request(
                    "PUT",
                    "/admin/settings",
                    &[("if-match", "\"0\""), ("content-type", "application/json")],
                    Some(seeded.as_bytes()),
                )
                .await;
            assert_eq!(
                put.status,
                204,
                "{}: bootstrap PUT /admin/settings failed: {}",
                target.label,
                put.body_text()
            );
            assert_eq!(put.header("etag"), Some("\"1\""));
        }
    }

    // 1. `GET /api/settings` via real `plak-client`.
    let api_settings = routes::settings(&target.client_host)
        .await
        .unwrap_or_else(|err| panic!("{}: GET /api/settings failed: {err}", target.label));
    let rev_num: u64 = api_settings["revision"]
        .as_u64()
        .or_else(|| {
            api_settings["revision"]
                .as_str()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or_else(|| {
            panic!(
                "{}: settings.revision must be u64 or numeric string: {api_settings}",
                target.label
            )
        });
    assert!(
        rev_num >= 1,
        "{}: expected initialized settings revision >= 1: {api_settings}",
        target.label
    );
    let current_doc = api_settings["document"].clone();
    assert!(
        current_doc.is_object(),
        "{}: settings.document must be JSON object: {api_settings}",
        target.label
    );

    // 2. Settings ETag optimistic concurrency (`412` on stale, `204` + bumped ETag on match).
    let stale_err = routes::put_settings(&target.client_host, "0", &current_doc).await;
    assert!(
        matches!(stale_err, Err(plak_client::Error::Http { status: 412, .. })),
        "{}: stale If-Match=\"0\" on PUT /api/settings must return 412, got {stale_err:?}",
        target.label
    );
    let new_rev = routes::put_settings(&target.client_host, &rev_num.to_string(), &current_doc)
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{}: valid ETag PUT /api/settings failed: {err}",
                target.label
            )
        });
    let expected_next = (rev_num + 1).to_string();
    assert_eq!(
        new_rev, expected_next,
        "{}: PUT /api/settings must increment ETag from {rev_num} to {expected_next}",
        target.label
    );
    let after_settings = routes::settings(&target.client_host).await.unwrap();
    let after_rev: u64 = after_settings["revision"]
        .as_u64()
        .or_else(|| {
            after_settings["revision"]
                .as_str()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or_else(|| {
            panic!(
                "{}: unexpected after_settings: {after_settings}",
                target.label
            )
        });
    assert_eq!(after_rev, rev_num + 1);

    // 3. Admin diagnostics, settings parity, and negative export/import validation.
    if target.admin.available() {
        let admin_settings = target
            .admin
            .request("GET", "/admin/settings", &[], None)
            .await;
        assert_eq!(admin_settings.status, 200);
        assert_eq!(
            admin_settings.header("etag"),
            Some(format!("\"{}\"", rev_num + 1).as_str()),
            "{}: /admin/settings ETag must agree with /api/settings",
            target.label
        );

        let diag = target.admin.diagnostics().await;
        assert!(
            diag.is_object(),
            "{}: /admin/diagnostics must return a JSON object: {diag}",
            target.label
        );

        let missing_id = uuid::Uuid::new_v4();
        let missing_export = target
            .admin
            .request(
                "GET",
                &format!("/admin/sessions/{missing_id}/export"),
                &[],
                None,
            )
            .await;
        assert_eq!(
            missing_export.status,
            404,
            "{}: exporting unknown session must return 404, got {} ({})",
            target.label,
            missing_export.status,
            missing_export.body_text()
        );

        let bad_import = target
            .admin
            .request(
                "POST",
                "/admin/import",
                &[("content-type", "application/json")],
                Some(br#"{"format":"invalid","version":999,"kind":"none"}"#),
            )
            .await;
        assert!(
            matches!(bad_import.status, 400 | 422),
            "{}: invalid export document on POST /admin/import must return 400/422, got {} ({})",
            target.label,
            bad_import.status,
            bad_import.body_text()
        );
    }

    // 4. Gateway and runner status surfaces.
    let gw_status = routes::get(&target.client_host, "/api/gateway/status")
        .await
        .unwrap_or_else(|err| panic!("{}: GET /api/gateway/status failed: {err}", target.label));
    let gw_state = gw_status["gateway"]
        .as_str()
        .expect("/api/gateway/status must include string `gateway` field");
    let gw_accounts = routes::get(&target.client_host, "/api/gateway/accounts")
        .await
        .unwrap_or_else(|err| panic!("{}: GET /api/gateway/accounts failed: {err}", target.label));
    assert_eq!(
        gw_accounts["gateway"].as_str(),
        Some(gw_state),
        "{}: /api/gateway/accounts must agree with /api/gateway/status",
        target.label
    );

    let runners = routes::get(&target.client_host, "/api/runners/status")
        .await
        .unwrap_or_else(|err| panic!("{}: GET /api/runners/status failed: {err}", target.label));
    assert!(
        runners["runners"].is_array(),
        "{}: /api/runners/status must include `runners` array: {runners}",
        target.label
    );
}

async fn phase_c_and_d_wire14_and_session_lifecycle(target: &ConformanceTarget) {
    // Phase C: Wire Protocol 14 handshake, session options, directory, and watch.
    let mut conn = Connection::open(&target.client_host, "dual-host-conformance")
        .await
        .unwrap_or_else(|err| panic!("{}: Wire 14 Connection::open failed: {err}", target.label));
    assert_eq!(conn.welcome().proto, 14);
    assert!(
        conn.welcome().state_key.starts_with("hosted:"),
        "{}: expected hosted:* state_key in Welcome, got {:?}",
        target.label,
        conn.welcome().state_key
    );

    let options = conn
        .options()
        .await
        .unwrap_or_else(|err| panic!("{}: session_options failed: {err}", target.label));
    assert!(
        !options.templates.is_empty(),
        "{}: expected at least one configured template in session_options",
        target.label
    );

    let _listed = conn.sessions(false).await.expect("list_sessions(false)");
    let _listed_all = conn.sessions(true).await.expect("list_sessions(true)");
    let watch_attachment = conn.watch(false).await.expect("watch_sessions(false)");
    assert!(watch_attachment > 0);

    // Phase D: Discover paired runner + workspace (always present in default mode;
    // optional in external mode when targeting hosts without paired runners such as
    // standalone `local/run.sh`).
    let runner_choice =
        if let Some(name) = &target.runner_hint {
            Some(conn.runner(name).await.unwrap_or_else(|err| {
                panic!("{}: runner {name:?} not paired: {err}", target.label)
            }))
        } else {
            let runners_json = routes::get(&target.client_host, "/api/runners/status")
                .await
                .unwrap();
            let online_name = runners_json["runners"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["online"].as_bool() == Some(true))
                .and_then(|r| r["name"].as_str())
                .map(str::to_owned);
            match online_name {
                Some(name) => conn.runner(&name).await.ok(),
                None => None,
            }
        };

    let Some(runner_label) = runner_choice else {
        eprintln!(
            "dual_host_conformance [{}]: Phases A-C passed; no online paired runner for Phase D session turns",
            target.label
        );
        return;
    };

    let workspace = if let Some(ws) = &target.workspace_hint {
        ws.clone()
    } else {
        let dirs = routes::post(
            &target.client_host,
            &format!("/api/runners/{}/dirs", runner_label.name),
            &json!({}),
        )
        .await
        .expect("POST /api/runners/<name>/dirs");
        dirs["roots"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .expect("paired runner must expose at least one root")
            .to_owned()
    };

    let created_sessions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sessions_for_run = Arc::clone(&created_sessions);
    let lifecycle_outcome = AssertUnwindSafe(run_phase_d_sessions(
        target,
        &mut conn,
        runner_label,
        workspace,
        sessions_for_run,
    ))
    .catch_unwind()
    .await;

    // Clean deletion of EVERY session created, forked, or imported by the suite,
    // even if a check or unexpected panic occurred inside Phase D.
    let to_delete = created_sessions.lock().unwrap().clone();
    let mut delete_errors = Vec::new();
    let mut cleanup_conn = if lifecycle_outcome.is_ok() {
        Some(conn)
    } else {
        Connection::open(&target.client_host, "dual-host-cleanup")
            .await
            .ok()
    };
    if let Some(ref mut c) = cleanup_conn {
        for id in &to_delete {
            match c
                .call(wire::Op::DeleteSession {
                    session: id.clone(),
                    abandon_children: false,
                    abandon_jobs: false,
                })
                .await
            {
                Ok(plak_client::Answer::Wire(wire::Answer::Deleted { .. })) => {}
                other => delete_errors.push(format!("DeleteSession({id}) -> {other:?}")),
            }
        }
    } else if !to_delete.is_empty() {
        delete_errors.push(format!(
            "failed to open cleanup connection for sessions {to_delete:?}"
        ));
    }

    match lifecycle_outcome {
        Err(panic_payload) => {
            let msg = panic_payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic_payload.downcast_ref::<&str>().copied())
                .unwrap_or("non-string panic payload");
            panic!(
                "{}: Phase D panicked (cleanup errors: {delete_errors:?}): {msg}",
                target.label
            );
        }
        Ok(Err(err)) => {
            panic!(
                "{}: Phase D failed (cleanup errors: {delete_errors:?}): {err}",
                target.label
            );
        }
        Ok(Ok(())) => {}
    }
    assert!(
        delete_errors.is_empty(),
        "{}: session cleanup errors: {delete_errors:?}",
        target.label
    );

    let mut verify_conn = cleanup_conn.expect("cleanup connection present on Ok");
    let remaining = verify_conn.sessions(true).await.unwrap();
    for id in &to_delete {
        assert!(
            !remaining.iter().any(|r| r.session == *id),
            "{}: deleted session {id} still appears in directory",
            target.label
        );
    }

    eprintln!(
        "dual_host_conformance [{}]: ALL Phases A-D passed ({} sessions created & cleanly deleted)",
        target.label,
        to_delete.len()
    );
}

async fn run_phase_d_sessions(
    target: &ConformanceTarget,
    conn: &mut Connection,
    runner_label: wire::RunnerLabel,
    workspace: String,
    created_sessions: Arc<Mutex<Vec<String>>>,
) -> Result<(), String> {
    let record_session = |id: &str| {
        let mut guard = created_sessions.lock().unwrap();
        if !guard.iter().any(|existing| existing == id) {
            guard.push(id.to_owned());
        }
    };

    // Create session and attach.
    let (session_id, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace,
            profile: None,
            template: None,
            model: None,
            accounts: Vec::new(),
        })
        .await
        .map_err(|err| format!("new_session failed: {err}"))?;
    record_session(&session_id);

    let listed_after_create = conn
        .sessions(false)
        .await
        .map_err(|err| format!("list_sessions after create failed: {err}"))?;
    if !listed_after_create.iter().any(|r| r.session == session_id) {
        return Err(format!(
            "newly created session {session_id} missing from directory"
        ));
    }

    let mut view = conn
        .attach(&node)
        .await
        .map_err(|err| format!("attach root node failed: {err}"))?;
    if view.busy != Some(false) {
        return Err(format!("expected idle root node, got busy={:?}", view.busy));
    }

    // Verify workspace read API works on the attached session.
    let files_list = routes::post(
        &target.client_host,
        &format!("/api/sessions/{session_id}/files/list"),
        &json!({ "path": "" }),
    )
    .await
    .map_err(|err| format!("files/list on new session failed: {err}"))?;
    if !files_list["entries"].is_array() {
        return Err(format!("files/list missing entries array: {files_list}"));
    }

    if target.run_turns {
        let beacon = format!(
            "dhbeacon{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let prompt_text = if target.offline_scripted_gateway {
            format!("hello {beacon}")
        } else {
            format!("Reply with only this exact token and nothing else: {beacon}")
        };
        let answer = run_prompt_and_settle(conn, &mut view, &prompt_text).await?;
        if answer.trim().is_empty() {
            return Err("expected non-empty settled answer".to_owned());
        }
        if target.offline_scripted_gateway {
            let expected = format!("echo hello {beacon}");
            if answer != expected {
                return Err(format!("expected {expected:?}, got {answer:?}"));
            }
            // FTS5 history indexing & `sessions_search` recall.
            let recalled =
                run_prompt_and_settle(conn, &mut view, &format!("recall {beacon}")).await?;
            if !recalled.contains(&format!("echo hello [{beacon}]")) {
                return Err(format!(
                    "expected FTS5 sessions_search recall, got: {recalled}"
                ));
            }
        }

        // Verify persistence across fresh Wire 14 reconnect + reattach.
        let mut fresh_conn = Connection::open(&target.client_host, "dual-host-reattach")
            .await
            .map_err(|err| format!("fresh Connection::open failed: {err}"))?;
        let fresh_view = fresh_conn
            .attach(&node)
            .await
            .map_err(|err| format!("fresh attach failed: {err}"))?;
        let saw_assistant = fresh_view
            .rows()
            .any(|r| matches!(&r.row, TranscriptRow::Assistant { text } if !text.is_empty()));
        if !saw_assistant {
            return Err("expected settled assistant row on fresh attach".to_owned());
        }
        drop(fresh_conn);

        // Native seeded fork (carry canonical history to new session).
        let fork_node = conn
            .fork(&view)
            .await
            .map_err(|err| format!("fork session failed: {err}"))?;
        let sessions_with_fork = conn
            .sessions(false)
            .await
            .map_err(|err| format!("list_sessions after fork failed: {err}"))?;
        let fork_session_id = sessions_with_fork
            .iter()
            .find(|r| r.node.tree_id == fork_node.tree_id)
            .map(|r| r.session.clone())
            .ok_or_else(|| {
                format!(
                    "forked session for tree_id {} missing from directory",
                    fork_node.tree_id
                )
            })?;
        record_session(&fork_session_id);
        if fork_node.tree_id == node.tree_id {
            return Err("forked session returned same tree_id as source".to_owned());
        }
        let mut fork_view = conn
            .attach(&fork_node)
            .await
            .map_err(|err| format!("attach forked session failed: {err}"))?;
        if target.offline_scripted_gateway {
            let fork_history = run_prompt_and_settle(conn, &mut fork_view, "history").await?;
            if !fork_history.contains(&beacon) {
                return Err(format!(
                    "forked session must carry canonical history, got: {fork_history}"
                ));
            }
        }

        // Export -> Import round-trip via `/admin/sessions/<id>/export` & `/admin/import`.
        if target.admin.available() {
            let exported = target.admin.export_session(&session_id).await?;
            let export_json: Value = serde_json::from_slice(&exported)
                .map_err(|err| format!("exported archive not JSON: {err}"))?;
            if export_json["kind"] != "portable_session" {
                return Err(format!("unexpected export kind: {export_json}"));
            }

            let imported = target.admin.import_session(exported).await?;
            // Record the imported session ID immediately before validating remaining fields
            // so any subsequent error still cleans it up.
            if let Some(id) = imported["session"].as_str() {
                record_session(id);
            }
            if imported["kind"] != "created" {
                return Err(format!("expected import kind=created: {imported}"));
            }
            let imported_session_id = imported["session"]
                .as_str()
                .ok_or_else(|| format!("missing imported session id: {imported}"))?
                .to_owned();
            let imported_tree_id = imported["tree_id"]
                .as_str()
                .ok_or_else(|| format!("missing imported tree_id: {imported}"))?
                .to_owned();
            if imported_session_id == session_id {
                return Err("imported session reused source session id".to_owned());
            }

            let listed_after_import = conn
                .sessions(false)
                .await
                .map_err(|err| format!("list_sessions after import failed: {err}"))?;
            if !listed_after_import
                .iter()
                .any(|r| r.session == imported_session_id)
            {
                return Err(format!(
                    "imported session {imported_session_id} missing from directory"
                ));
            }
            let imported_node = wire::NodeAddress {
                tree_id: imported_tree_id.clone(),
                agent_id: imported_tree_id,
            };
            let mut imported_view = conn
                .attach(&imported_node)
                .await
                .map_err(|err| format!("attach imported session failed: {err}"))?;
            if target.offline_scripted_gateway {
                let imp_history =
                    run_prompt_and_settle(conn, &mut imported_view, "history").await?;
                if !imp_history.contains(&beacon) {
                    return Err(format!(
                        "imported session must carry exported history, got: {imp_history}"
                    ));
                }
            }
        }
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dual_host_black_box_conformance() {
    let target = ConformanceTarget::resolve().await;
    phase_a_auth_roles_and_csrf(&target).await;
    phase_b_http_settings_etag_and_admin(&target).await;
    phase_c_and_d_wire14_and_session_lifecycle(&target).await;
    target.shutdown().await;
}
