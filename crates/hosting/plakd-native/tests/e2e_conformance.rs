//! Real End-to-End Native Host Conformance & Crash/Drain Verification Suite (M9).
//!
//! Drives REAL workspace components against [`NativeHost`] with zero toy mocks
//! for client or runner and zero external network calls:
//! - Real `plak-client` (Wire Protocol 14 + HTTP `--bearer-file` & `--admin-file`)
//! - Real `NativeHost` (sharded `LocalSet` supervisor, SQLite stores, `0600` Unix admin socket)
//! - Real `plakd-runner` daemon (`machine::serve`) + edge uplink (`edge::uplink`)
//!   over loopback `ws://127.0.0.1` + 1-line Bearer token + RFC 7250 Ed25519 TLS 1.3
//! - Faithful offline v3 credential gateway stub (`/versions`, `/v3/admin`,
//!   `/v3/facts`, `/v3/reserve`, `/v3/cancel`, `/v3/attach`, streaming `/v3/relay`)
//!
//! Scenarios verified deterministically:
//! 1. Runner pairing over loopback `ws://`, `/api/runners/status`,
//!    `/api/runners/<name>/dirs`, live SSE text delta streaming over `/wire`,
//!    settled turn commit across `Line <-> Tree <-> Home`, usage rollups, and
//!    Home SQLite FTS5 history search (`sessions_search`).
//! 2. Real coding tool execution (`write` + `read`) over paired `RunnerLink`
//!    and workspace read APIs (`files/list`, `files/read`, `changes/status`).
//! 3. Native seeded fork (`open_seeded_hosted_sqlite` + `export_hosted_line`),
//!    offline session export/import (`GET /admin/sessions/<id>/export` ->
//!    `POST /admin/import`), and session deletion with full disk & lockfile
//!    reclamation (`trees/<id>.sqlite3` and `lines/<id>/`).
//! 4. Mid-turn graceful `drain` (`POST /_host/drain` -> `1012 Service Restart`,
//!    shard quiescence wait, `wal_checkpoint(TRUNCATE)`, and `host.lock` release)
//!    with cold restart recovery of settings, directory, and transcripts.
//! 5. Security & auth conformance: Option 2b token revocation invalidating both
//!    Bearer and `HttpOnly` cookies, `Owner` refused on `/auth/login`, `User`
//!    refused on `/admin/*`, CSRF `Origin` enforcement, and secret-free
//!    `POST /_host/backup` snapshots.
//! 6. Code Mode execution (`code-mode-js` with `exec` -> yield -> `wait` and
//!    `code-mode-py`) invoking nested runner tools (`write`, `read`, `bash`)
//!    with persisted nested transcript rows (`parent_call_id` + `cell_id`).
//! 7. Subagent tree spawn & runner delegation (`spawn_agent`, child `write` +
//!    `read` + `submit_result`, `wait_agents`), verifying `TreeView` projection,
//!    child line SQLite persistence, usage rollup, and full delete reclamation.
//! 8. Real `jj` VCS workspace detection (`is_jj: true` for colocated and
//!    non-colocated repos), workspace read/diff APIs (`files/list`, `files/read`,
//!    `changes/status`, `changes/diff`), and real `jj` fork/mint/seal/adopt/unmint.
//! 9. A usage limit in the watched session list until the next prompt, and a
//!    resync and an attach during a held reply.
//! 10. Projects over a local bare remote and a scripted `gh`: the machine's
//!     clones and folder state, a session cloned at its start, and a clone
//!     that fails.
//! 11. A machine's live readings, its processes' sessions, and the
//!     `list_machines` tool in a root, a child and a cell.
//! 12. A session whose account reached its limit: what a client is shown, and
//!     one resubmission at the reset, across a host restart (`accounts.rs`).
//! 13. A limited session that moves to another account while a sub-agent runs,
//!     with a queued follow-up and its image, and a restart after it.
//! 14. A session with a background process, which moves once that is stopped.
//! 15. A root's and a sub-agent's turn whose runner restarts under a command:
//!     what is shown, a recovery, and the next message (`recovery.rs`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::unwrap_in_result,
    reason = "end-to-end integration tests"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::fs;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use http::header::{COOKIE, SET_COOKIE};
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
use plakd_native::auth::{AuthRole, SESSION_COOKIE_NAME};
use plakd_native::config::{EndpointOrigin, HostConfig, RunnerEntry, WebOrigin};
use plakd_native::holder::HostLock;
use plakd_native::lifecycle::NativeHost;
use plakd_native::ops::{
    BackupReply, DrainReply, InitHostOptions, init_host_dir, unix_admin_request,
};
use plakd_runner::machine::Machine;
use plakd_wire_types::hosted_settings::HostedLineTools;
use plakd_wire_types::observation::TurnPhase;
use plakd_wire_types::topology::WorkspaceMode;
use plakd_wire_types::v14::{AttentionReason, HostFrame, HostFrameV14, SessionRow};
use plakd_wire_types::views::transcript::{TranscriptRow, TranscriptScope};
use plakd_wire_types::wire;
use plakous::runner::protocol::VersionTriple;
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

#[path = "e2e_conformance/accounts.rs"]
mod accounts;
#[path = "e2e_conformance/machines.rs"]
mod machines;
#[path = "e2e_conformance/projects.rs"]
mod projects;
#[path = "e2e_conformance/recovery.rs"]
mod recovery;
#[path = "e2e_conformance/subagents.rs"]
mod subagents;
#[path = "e2e_conformance/ui_core.rs"]
mod ui_core;
#[path = "e2e_conformance/waits.rs"]
mod waits;

const GATEWAY_KEY: &str = "offline-e2e-gateway-key";
const GATEWAY_INSTANCE: &str = "00000000-0000-0000-0000-000000000002";
const GATEWAY_ACCOUNT: &str = "openai";

// ============================================================================
// Tempdir, OS identity, git, and HTTP test helpers
// ============================================================================

/// Creates a canonicalized, mode-`0700` temp directory under `/tmp` so macOS
/// `/var -> /private/var` resolution and 104-byte Unix socket path limits are
/// always satisfied.
fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("plak-e2e-")
        .tempdir_in("/tmp")
        .unwrap();
    let canonical = fs::canonicalize(dir.path()).unwrap();
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
    (dir, canonical)
}

fn free_loopback_addr() -> SocketAddr {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn write_private_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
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

/// Reads the same physical-machine identity that `plakd-runner` reads
/// (`/etc/machine-id` on Linux, `IOPlatformUUID` via `ioreg` on macOS).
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
    fs::write(dir.join("README.md"), "# e2e workspace\n").unwrap();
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
    run(&["config", "user.email", "e2e@example.test"]);
    run(&["config", "user.name", "E2E Test"]);
    run(&["add", "README.md"]);
    run(&["commit", "-q", "-m", "initial"]);
}

/// Extracts numeric semver components from a directory name like `0.48.0` or `jj-0.48.0`
/// so `.dev-tools/jj` candidates sort by version number rather than lexicographically.
fn semver_sort_key(path: &Path) -> (Vec<u64>, String) {
    let label = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned();
    let trimmed = label.trim_start_matches(|c: char| !c.is_ascii_digit());
    let nums = trimmed
        .split(['.', '-'])
        .map_while(|part| part.parse::<u64>().ok())
        .collect();
    (nums, label)
}

/// Resolves the `jj` binary following `AGENTS.md` precedence:
/// `PLAK_TEST_JJ`, then `PATH`, then the newest pinned binary under `.dev-tools/jj`.
fn find_jj_binary() -> PathBuf {
    if let Some(env_jj) = std::env::var_os("PLAK_TEST_JJ").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_jj);
    }
    if Command::new("jj")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        return PathBuf::from("jj");
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest_dir.ancestors() {
        let jj_root = ancestor.join(".dev-tools").join("jj");
        if let Ok(entries) = fs::read_dir(&jj_root) {
            let mut candidates: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().join("jj"))
                .filter(|path| path.is_file())
                .collect();
            candidates.sort_by_key(|p| semver_sort_key(p));
            if let Some(newest) = candidates.pop() {
                return newest;
            }
        }
    }
    panic!("jj binary not found via PLAK_TEST_JJ, PATH, or .dev-tools/jj");
}

fn run_jj(jj: &Path, dir: &Path, args: &[&str]) {
    let out = Command::new(jj)
        .args(["--no-pager"])
        .args(args)
        .env("JJ_CONFIG", "/dev/null")
        .current_dir(dir)
        .output()
        .expect("jj invocation must succeed");
    assert!(
        out.status.success(),
        "jj {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_jj_workspaces(parent_root: &Path) -> (PathBuf, PathBuf) {
    let jj = find_jj_binary();
    fs::create_dir_all(parent_root).unwrap();

    // Colocated jj repo: has both `.jj/` and `.git/`, supports `changes/status`,
    // `changes/diff`, `files/*`, AND native `jj` fork/mint/seal/adopt!
    let colocated = parent_root.join("jj-repo");
    fs::create_dir_all(&colocated).unwrap();
    run_jj(&jj, &colocated, &["git", "init", "--colocate"]);
    let git_cfg = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&colocated)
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
    git_cfg(&["config", "user.email", "e2e@example.test"]);
    git_cfg(&["config", "user.name", "E2E Test"]);
    run_jj(
        &jj,
        &colocated,
        &["config", "set", "--repo", "user.name", "E2E Test"],
    );
    run_jj(
        &jj,
        &colocated,
        &["config", "set", "--repo", "user.email", "e2e@example.test"],
    );
    fs::write(
        colocated.join("README.md"),
        "# jj e2e workspace\nline two\n",
    )
    .unwrap();
    run_jj(&jj, &colocated, &["commit", "-m", "initial"]);

    // Non-colocated jj repo: has `.jj/` only (`is_jj: true, is_git: false`).
    let jj_only = parent_root.join("jj-only");
    fs::create_dir_all(&jj_only).unwrap();
    run_jj(&jj, &jj_only, &["git", "init", "--no-colocate"]);

    (colocated, jj_only)
}

fn template_json(description: &str, composition: &str, spawns: &[&str], may_adopt: bool) -> Value {
    json!({
        "account": GATEWAY_ACCOUNT,
        "model": "gpt-5.6-luna",
        "effort": "low",
        "composition": composition,
        "protocol": "auto",
        "description": description,
        "max_tier": "mutate",
        "tools": [],
        "spawns": spawns,
        "may_adopt": may_adopt,
        "delegation": "explicit",
        "requires_native_mint": false,
        "show_model": false
    })
}

fn e2e_settings_json(principals: &[&str]) -> String {
    json!({
        "revision": 1,
        "default_profile": { "root": "coder", "working_set": [] },
        "profiles": {},
        "templates": {
            "coder": template_json("Root coding agent", "direct", &[], false)
        },
        "prompts": { "variant": "parity" },
        "tools": {
            "web_search_max_uses": 1,
            "web_search_allowed_domains": [],
            "web_search_blocked_domains": [],
            "x_search_allowed_handles": []
        },
        "principals": principals,
        "subagents": false,
        "max_model_rounds": 6,
        "compaction_enabled": false
    })
    .to_string()
}

fn code_mode_settings_json(principals: &[&str]) -> String {
    json!({
        "revision": 1,
        "default_profile": { "root": "coder-js", "working_set": [] },
        "profiles": {},
        "templates": {
            "coder-js": template_json("JS Code Mode coding agent", "code-mode-js", &[], false),
            "coder-py": template_json("Python Code Mode coding agent", "code-mode-py", &[], false)
        },
        "prompts": { "variant": "parity" },
        "tools": {
            "web_search_max_uses": 1,
            "web_search_allowed_domains": [],
            "web_search_blocked_domains": [],
            "x_search_allowed_handles": []
        },
        "principals": principals,
        "subagents": false,
        "max_model_rounds": 10,
        "compaction_enabled": false
    })
    .to_string()
}

fn subagents_settings_json(principals: &[&str], may_adopt: bool) -> String {
    json!({
        "revision": 1,
        "default_profile": { "root": "coder", "working_set": ["helper"] },
        "profiles": {
            "main": { "root": "coder", "working_set": ["helper"], "display_name": "Main" }
        },
        "templates": {
            "coder": template_json("Root delegating agent", "direct", &["helper"], may_adopt),
            "helper": template_json("Delegated worker agent", "direct", &[], false)
        },
        "prompts": { "variant": "parity" },
        "tools": {
            "web_search_max_uses": 1,
            "web_search_allowed_domains": [],
            "web_search_blocked_domains": [],
            "x_search_allowed_handles": []
        },
        "principals": principals,
        "subagents": true,
        "max_model_rounds": 16,
        "compaction_enabled": false
    })
    .to_string()
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn raw_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpReply {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper_client_http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header(http::header::HOST, addr.to_string());
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let payload = body.map_or_else(Bytes::new, |s| Bytes::from(s.to_owned()));
    let req = builder.body(Full::new(payload)).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status().as_u16();
    let resp_headers = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    task.abort();
    HttpReply {
        status,
        headers: resp_headers,
        body,
    }
}

// ============================================================================
// Faithful Offline Gateway v3 Server (OpenAI Platform Responses over SSE)
// ============================================================================

struct GatewayHold {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
    entered_flag: AtomicBool,
    released_flag: AtomicBool,
}

impl GatewayHold {
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
            entered_flag: AtomicBool::new(false),
            released_flag: AtomicBool::new(false),
        }
    }

    fn arm(&self) {
        self.entered_flag.store(false, Ordering::SeqCst);
        self.released_flag.store(false, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    async fn wait_entered(&self) {
        let notified = self.entered.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.entered_flag.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }

    fn release_now(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.released_flag.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }

    /// Answers whether it held.
    async fn wait_if_armed(&self) -> bool {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return false;
        }
        let notified = self.release.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        self.entered_flag.store(true, Ordering::SeqCst);
        self.entered.notify_waiters();
        if !self.released_flag.load(Ordering::SeqCst) {
            notified.await;
        }
        true
    }
}

struct TestGatewayState {
    next_id: AtomicU64,
    next_resp: AtomicU64,
    reservations: Mutex<HashMap<String, Value>>,
    transmissions: Mutex<HashMap<String, Vec<String>>>,
    tool_calls: Mutex<Vec<String>>,
    dispatches: AtomicU64,
    invalid: AtomicU64,
    hold: GatewayHold,
    /// While armed, the provider's connection breaks where `hold` stops a
    /// reply, and the request sent again waits here before its first byte.
    again: GatewayHold,
    accounts: accounts::Accounts,
}

struct TestGateway {
    addr: SocketAddr,
    state: Arc<TestGatewayState>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

impl TestGateway {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(TestGatewayState {
            next_id: AtomicU64::new(0),
            next_resp: AtomicU64::new(0),
            reservations: Mutex::new(HashMap::new()),
            transmissions: Mutex::new(HashMap::new()),
            tool_calls: Mutex::new(Vec::new()),
            dispatches: AtomicU64::new(0),
            invalid: AtomicU64::new(0),
            hold: GatewayHold::new(),
            again: GatewayHold::new(),
            accounts: accounts::Accounts::default(),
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
                                async move { Ok::<_, Infallible>(handle_gateway_req(st, req).await) }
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

    fn shutdown(&self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

fn gw_now_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn gw_account_binding(account: &str) -> String {
    if account == GATEWAY_ACCOUNT {
        "11".repeat(32)
    } else {
        sha256_hex(account.as_bytes())
    }
}

fn gw_facts_json(account: &str) -> Value {
    json!({
        "account": account,
        "instance": GATEWAY_INSTANCE,
        "observed_at_unix_ms": gw_now_ms(),
        "credential": {
            "status": "ready",
            "generation": 1,
            "access_expires_at_unix_ms": null,
            "selection_epoch_digest": null
        },
        "identity": {
            "account_binding": gw_account_binding(account),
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

fn gw_json_resp(status: StatusCode, value: &Value) -> Response<BoxBody<Bytes, Infallible>> {
    let body = Bytes::from(value.to_string());
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(body).boxed())
        .unwrap()
}

fn gw_empty_resp(status: StatusCode) -> Response<BoxBody<Bytes, Infallible>> {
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

enum ScriptStep {
    Text(String),
    ToolCall {
        text: Option<String>,
        name: String,
        args: Value,
    },
    CustomToolCall {
        text: Option<String>,
        name: String,
        input: String,
    },
    /// The account's usage limit is reached.
    Quota,
}

impl ScriptStep {
    fn tool_name(&self) -> Option<&str> {
        match self {
            Self::Text(_) | Self::Quota => None,
            Self::ToolCall { name, .. } | Self::CustomToolCall { name, .. } => Some(name.as_str()),
        }
    }
}

fn extract_item_text(item: &Value) -> String {
    match &item["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn extract_cell_id(output: &str) -> Option<String> {
    let rest = output.split("cell ID ").nth(1)?;
    let id = rest
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '.' | ';' | ')' | ']' | '"'))
        .next()?;
    (!id.is_empty()).then(|| id.to_owned())
}

fn parse_spawned_agent_id(raw: &str) -> String {
    let outer: Value = serde_json::from_str(raw)
        .unwrap_or_else(|err| panic!("spawn_agent output must be valid JSON ({err}): {raw}"));
    if let Some(id) = outer["agent_id"].as_str() {
        return id.to_owned();
    }
    if let Some(inner_str) = outer["result"].as_str()
        && let Ok(inner) = serde_json::from_str::<Value>(inner_str)
        && let Some(id) = inner["agent_id"].as_str()
    {
        return id.to_owned();
    }
    panic!("spawn_agent output missing agent_id: {raw}");
}

fn script_step(body: &Value) -> ScriptStep {
    let input = body["input"].as_array().cloned().unwrap_or_default();
    let users: Vec<String> = input
        .iter()
        .filter(|item| item["role"].as_str() == Some("user"))
        .map(extract_item_text)
        .collect();
    let all_user_text = users.join("\n");
    let prompt = users.last().cloned().unwrap_or_default();

    let last_user_idx = input
        .iter()
        .rposition(|item| item["role"].as_str() == Some("user"))
        .unwrap_or(0);
    let turn_items = &input[last_user_idx..];
    let turn_calls: Vec<&Value> = turn_items
        .iter()
        .filter(|item| {
            matches!(
                item["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            )
        })
        .collect();

    let output_of = |name: &str| -> Option<String> {
        let call = turn_calls
            .iter()
            .rev()
            .find(|item| item["name"].as_str() == Some(name))?;
        let call_id = call["call_id"].as_str()?;
        let result = turn_items.iter().find(|item| {
            matches!(
                item["type"].as_str(),
                Some("function_call_output" | "custom_tool_call_output")
            ) && item["call_id"].as_str() == Some(call_id)
        })?;
        Some(match &result["output"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    };

    let tool_names: Vec<&str> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str())
        .collect();
    let write_name = if tool_names.contains(&"write") {
        "write"
    } else {
        "write_file"
    };
    let read_name = if tool_names.contains(&"read") {
        "read"
    } else {
        "read_file"
    };
    let exec_is_custom = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|t| t["name"].as_str() == Some("exec") && t["type"].as_str() == Some("custom"));

    if let Some(step) = subagents::script(&all_user_text, &prompt, turn_calls.len()) {
        return step;
    }
    if let Some(step) = recovery::script(&all_user_text, &prompt, turn_calls.len()) {
        return step;
    }
    let task = ["survey the machines", prompt.as_str()]
        .into_iter()
        .find(|task| all_user_text.contains(task))
        .unwrap_or_default();
    let last = turn_calls.last().and_then(|call| call["name"].as_str());
    if let Some(step) = machines::script(task, &turn_calls, last.and_then(output_of)) {
        return step;
    }

    // Child subagent turn (delegated with structured Result schema).
    if all_user_text.contains("Result schema:") {
        if all_user_text.contains("jj-child-edit") {
            if turn_calls.is_empty() {
                return ScriptStep::ToolCall {
                    text: None,
                    name: write_name.to_owned(),
                    args: json!({
                        "path": "jj-child.txt",
                        "content": "landed from jj forked subagent\n"
                    }),
                };
            }
            if turn_calls.len() == 1 {
                return ScriptStep::ToolCall {
                    text: None,
                    name: "submit_result".to_owned(),
                    args: json!({ "answer": "jj-child-ready" }),
                };
            }
            return ScriptStep::Text("jj child submitted".to_owned());
        }
        // Standard delegated subagent: write a file on the runner, read it back,
        // and return the verified content via `submit_result`.
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: None,
                name: write_name.to_owned(),
                args: json!({
                    "path": "child-output.txt",
                    "content": "written by delegated subagent\n"
                }),
            };
        }
        if turn_calls.len() == 1 {
            return ScriptStep::ToolCall {
                text: None,
                name: read_name.to_owned(),
                args: json!({ "path": "child-output.txt" }),
            };
        }
        if turn_calls.len() == 2 {
            let read_out = output_of(read_name).unwrap_or_default();
            return ScriptStep::ToolCall {
                text: None,
                name: "submit_result".to_owned(),
                args: json!({ "answer": format!("child-verified: {}", read_out.trim()) }),
            };
        }
        return ScriptStep::Text("submitted".to_owned());
    }

    // Code Mode JS scenario: exec cell with nested runner write/read/bash that yields
    // and is continued through `wait`.
    if prompt.starts_with("codemode-js") {
        if turn_calls.is_empty() {
            let code = [
                "// @exec: {\"yield_time_ms\": 50}",
                "await tools.write({ path: \"codemode-js.txt\", content: \"written from js code mode\\n\" });",
                "const body = await tools.read({ path: \"codemode-js.txt\" });",
                "const ran = await tools.bash({ command: \"sleep 0.25 && printf 'js-yield-ok'\" });",
                "text(`js-ok: ${String(body).trim()} | ${String(ran.output ?? '').trim()}`);",
            ]
            .join("\n");
            return if exec_is_custom {
                ScriptStep::CustomToolCall {
                    text: None,
                    name: "exec".to_owned(),
                    input: code,
                }
            } else {
                ScriptStep::ToolCall {
                    text: None,
                    name: "exec".to_owned(),
                    args: json!({ "code": code, "yield_time_ms": 50 }),
                }
            };
        }
        let last_name = turn_calls
            .last()
            .and_then(|c| c["name"].as_str())
            .unwrap_or("exec");
        let last_out = output_of(last_name).unwrap_or_default();
        if let Some(cell_id) = extract_cell_id(&last_out) {
            return ScriptStep::ToolCall {
                text: None,
                name: "wait".to_owned(),
                args: json!({ "cell_id": cell_id, "yield_time_ms": 15000 }),
            };
        }
        return ScriptStep::Text(format!("codemode-js done: {last_out}"));
    }

    // Code Mode Python scenario: exec cell calling nested runner write + read.
    if prompt.starts_with("codemode-py") {
        if turn_calls.is_empty() {
            let code = [
                "await write(path=\"codemode-py.txt\", content=\"written from py code mode\\n\")",
                "body = await read(path=\"codemode-py.txt\")",
                "print(f\"py-ok: {str(body).strip()}\")",
            ]
            .join("\n");
            return if exec_is_custom {
                ScriptStep::CustomToolCall {
                    text: None,
                    name: "exec".to_owned(),
                    input: code,
                }
            } else {
                ScriptStep::ToolCall {
                    text: None,
                    name: "exec".to_owned(),
                    args: json!({ "code": code }),
                }
            };
        }
        let last_name = turn_calls
            .last()
            .and_then(|c| c["name"].as_str())
            .unwrap_or("exec");
        let last_out = output_of(last_name).unwrap_or_default();
        if let Some(cell_id) = extract_cell_id(&last_out) {
            return ScriptStep::ToolCall {
                text: None,
                name: "wait".to_owned(),
                args: json!({ "cell_id": cell_id, "yield_time_ms": 15000 }),
            };
        }
        return ScriptStep::Text(format!("codemode-py done: {last_out}"));
    }

    // Subagent delegation scenario: spawn helper, wait for settlement, return result.
    if prompt.starts_with("delegate-file") {
        let schema = json!({
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"]
        })
        .to_string();
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: Some("Spawning helper agent.".to_owned()),
                name: "spawn_agent".to_owned(),
                args: json!({
                    "template": "helper",
                    "description": "runner-helper",
                    "prompt": "Write child-output.txt on the runner, read it back, and submit the result.",
                    "tier": "mutate",
                    "output_schema": schema
                }),
            };
        }
        let spawned_raw = output_of("spawn_agent")
            .unwrap_or_else(|| panic!("expected spawn_agent output in delegate-file turn"));
        let child_id = parse_spawned_agent_id(&spawned_raw);
        if turn_calls.len() == 1 {
            return ScriptStep::ToolCall {
                text: None,
                name: "wait_agents".to_owned(),
                args: json!({ "agent_ids": [child_id], "timeout_ms": 30000 }),
            };
        }
        let waited = output_of("wait_agents").unwrap_or_default();
        return ScriptStep::Text(format!("delegation complete: {waited}"));
    }

    // jj VCS scenario: mutate tracked README.md in the colocated jj workspace.
    if prompt.starts_with("mutate-readme") {
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: None,
                name: write_name.to_owned(),
                args: json!({
                    "path": "README.md",
                    "content": "# jj e2e workspace\nline two\nmutated-in-jj-turn\n"
                }),
            };
        }
        let write_out = output_of(write_name).unwrap_or_default();
        return ScriptStep::Text(format!("readme mutated: {write_out}"));
    }

    // jj VCS fork stage 1: spawn forked child (real `jj workspace add`) and wait
    // until it seals, returning the child agent_id so the test can assert root
    // isolation and minted workspace presence BEFORE adopt runs.
    if prompt.starts_with("jj-fork-spawn") {
        let schema = json!({
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"]
        })
        .to_string();
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: None,
                name: "spawn_agent".to_owned(),
                args: json!({
                    "template": "helper",
                    "description": "jj-fork-helper",
                    "prompt": "jj-child-edit: write jj-child.txt in your forked jj workspace",
                    "tier": "mutate",
                    "workspace": "fork",
                    "output_schema": schema
                }),
            };
        }
        let spawned_raw = output_of("spawn_agent")
            .unwrap_or_else(|| panic!("expected spawn_agent output in jj-fork-spawn turn"));
        let child_id = parse_spawned_agent_id(&spawned_raw);
        if turn_calls.len() == 1 {
            return ScriptStep::ToolCall {
                text: None,
                name: "wait_agents".to_owned(),
                args: json!({ "agent_ids": [child_id], "timeout_ms": 30000 }),
            };
        }
        return ScriptStep::Text(format!("jj-fork-sealed:{child_id}"));
    }

    // jj VCS fork stage 2: adopt the sealed child's candidate into the root repo
    // and return the exact `apply_agent_changes` JSON payload.
    if let Some(child_id) = prompt.strip_prefix("jj-fork-adopt ") {
        let child_id = child_id.trim();
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: None,
                name: "apply_agent_changes".to_owned(),
                args: json!({ "agent_id": child_id, "action": "adopt" }),
            };
        }
        let adopted = output_of("apply_agent_changes")
            .unwrap_or_else(|| panic!("expected apply_agent_changes output in jj-fork-adopt turn"));
        return ScriptStep::Text(adopted);
    }

    // Scenario 1: History FTS5 recall via deferred `tool_call` -> `sessions_search`.
    if let Some(query) = prompt.strip_prefix("recall ") {
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: None,
                name: "tool_call".to_owned(),
                args: json!({
                    "name": "sessions_search",
                    "arguments": json!({ "query": query.trim() }).to_string()
                }),
            };
        }
        let raw = output_of("tool_call").unwrap_or_default();
        return ScriptStep::Text(format!("recalled: {raw}"));
    }

    // Scenario 2: Real coding tools (`write` then `read`) on the paired runner.
    if prompt.starts_with("writefile") {
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: Some("Writing file on runner.".to_owned()),
                name: write_name.to_owned(),
                args: json!({
                    "path": "hello-e2e.txt",
                    "content": "written by real runner tool\n"
                }),
            };
        }
        if turn_calls.len() == 1 {
            return ScriptStep::ToolCall {
                text: None,
                name: read_name.to_owned(),
                args: json!({
                    "path": "hello-e2e.txt"
                }),
            };
        }
        let read_out = output_of(read_name).unwrap_or_default();
        return ScriptStep::Text(format!("file verified: {read_out}"));
    }

    // Scenario 2c: Real `bash` process tool execution on the paired runner.
    if prompt.starts_with("runbash") {
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: Some("Running bash command on runner.".to_owned()),
                name: "bash".to_owned(),
                args: json!({
                    "command": "printf 'runner-exec-ok\\n' && cat hello-e2e.txt"
                }),
            };
        }
        let bash_out = output_of("bash").unwrap_or_default();
        return ScriptStep::Text(format!("bash verified: {bash_out}"));
    }

    // Scenario 2d: Long-running foreground `bash` command interrupted mid-turn
    // to prove `terminate_unpromoted_awaited` cleans up the real runner child.
    if prompt.starts_with("sleepbash") {
        if turn_calls.is_empty() {
            return ScriptStep::ToolCall {
                text: None,
                name: "bash".to_owned(),
                args: json!({
                    "command": "printf '%s\\n' \"$$\" > sleep-started.tmp && mv sleep-started.tmp sleep-started.flag && exec sleep 30"
                }),
            };
        }
        let bash_out = output_of("bash").unwrap_or_default();
        return ScriptStep::Text(format!("sleep finished: {bash_out}"));
    }

    if let Some(step) = accounts::script(&prompt, &turn_calls, output_of) {
        return step;
    }

    if let Some(tag) = prompt.strip_prefix("follow ") {
        return ui_core::script(tag, turn_calls.is_empty());
    }

    // Scenario 3: Echo all prior user prompts received in canonical history.
    if prompt.starts_with("history") {
        let prior = if users.len() > 1 {
            users[..users.len() - 1].join(" | ")
        } else {
            String::new()
        };
        return ScriptStep::Text(format!("history: {prior}"));
    }

    if prompt.starts_with("quota") {
        return ScriptStep::Quota;
    }

    // Default: multi-chunk streamed echo.
    ScriptStep::Text(format!("echo {prompt}"))
}

fn build_sse_events(resp_num: u64, model: &str, step: &ScriptStep) -> Vec<String> {
    let id = format!("resp_e2e_{resp_num}");
    let mut output = Vec::new();
    let mut stream = vec![json!({
        "type": "response.created",
        "response": { "id": id, "object": "response", "status": "in_progress", "model": model }
    })];

    if let Some(item) = accounts::reasoning(step, &id) {
        for event in ["response.output_item.added", "response.output_item.done"] {
            stream.push(json!({"type": event, "output_index": 0, "item": item}));
        }
        output.push(item);
    }

    let text_opt = match step {
        ScriptStep::Text(text) => Some(text.as_str()),
        ScriptStep::ToolCall { text, .. } | ScriptStep::CustomToolCall { text, .. } => {
            text.as_deref()
        }
        ScriptStep::Quota => None,
    };
    if let Some(text) = text_opt {
        let part = json!({ "type": "output_text", "text": text, "annotations": [] });
        let msg_id = format!("msg_{id}");
        let message = json!({
            "type": "message",
            "id": msg_id,
            "role": "assistant",
            "status": "completed",
            "content": [part]
        });
        let index = output.len();
        let split_at = text.floor_char_boundary(text.len().min(5));
        let (head, tail) = text.split_at(split_at);
        stream.push(json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": { "type": "message", "id": msg_id, "role": "assistant", "status": "in_progress", "content": [] }
        }));
        stream.push(json!({
            "type": "response.content_part.added",
            "output_index": index,
            "content_index": 0,
            "item_id": msg_id,
            "part": { "type": "output_text", "text": "", "annotations": [] }
        }));
        if !head.is_empty() {
            stream.push(json!({
                "type": "response.output_text.delta",
                "output_index": index,
                "content_index": 0,
                "item_id": msg_id,
                "delta": head
            }));
        }
        if !tail.is_empty() {
            stream.push(json!({
                "type": "response.output_text.delta",
                "output_index": index,
                "content_index": 0,
                "item_id": msg_id,
                "delta": tail
            }));
        }
        stream.push(json!({
            "type": "response.output_text.done",
            "output_index": index,
            "content_index": 0,
            "item_id": msg_id,
            "text": text
        }));
        stream.push(json!({
            "type": "response.content_part.done",
            "output_index": index,
            "content_index": 0,
            "item_id": msg_id,
            "part": part
        }));
        stream.push(json!({
            "type": "response.output_item.done",
            "output_index": index,
            "item": message
        }));
        output.push(message);
    }

    if let ScriptStep::ToolCall { name, args, .. } = step {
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
        let index = output.len();
        stream.push(json!({
            "type": "response.output_item.added",
            "output_index": index,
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
            "output_index": index,
            "item_id": item_id,
            "delta": args_str
        }));
        stream.push(json!({
            "type": "response.function_call_arguments.done",
            "output_index": index,
            "item_id": item_id,
            "arguments": args_str
        }));
        stream.push(json!({
            "type": "response.output_item.done",
            "output_index": index,
            "item": item
        }));
        output.push(item);
    }

    if let ScriptStep::CustomToolCall { name, input, .. } = step {
        let item_id = format!("ctc_{id}");
        let call_id = format!("call_{id}");
        let item = json!({
            "type": "custom_tool_call",
            "id": item_id,
            "status": "completed",
            "call_id": call_id,
            "name": name,
            "input": input
        });
        let index = output.len();
        stream.push(json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": {
                "type": "custom_tool_call",
                "id": item_id,
                "status": "in_progress",
                "call_id": call_id,
                "name": name,
                "input": ""
            }
        }));
        stream.push(json!({
            "type": "response.custom_tool_call_input.delta",
            "output_index": index,
            "item_id": item_id,
            "delta": input
        }));
        stream.push(json!({
            "type": "response.custom_tool_call_input.done",
            "output_index": index,
            "item_id": item_id,
            "input": input
        }));
        stream.push(json!({
            "type": "response.output_item.done",
            "output_index": index,
            "item": item
        }));
        output.push(item);
    }

    stream.push(if matches!(step, ScriptStep::Quota) {
        json!({
            "type": "response.failed",
            "response": {
                "id": id,
                "object": "response",
                "status": "failed",
                "model": model,
                "output": output,
                "error": { "code": "insufficient_quota", "message": "fixture quota" }
            }
        })
    } else {
        json!({
            "type": "response.completed",
            "response": {
                "id": id,
                "object": "response",
                "status": "completed",
                "model": model,
                "output": output,
                "usage": {
                    "input_tokens": 24,
                    "output_tokens": 12,
                    "total_tokens": 36
                }
            }
        })
    });

    stream
        .into_iter()
        .enumerate()
        .map(|(seq, mut event)| {
            event["sequence_number"] = json!(seq);
            format!("data: {event}\n\n")
        })
        .collect()
}

fn stream_relay_response(
    status: u16,
    parts: Vec<String>,
    cursor: u64,
    state: Arc<TestGatewayState>,
    may_hold: bool,
) -> Response<BoxBody<Bytes, Infallible>> {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    let head_json = json!({
        "status": status,
        "headers": [
            ["content-type", b64("text/event-stream")],
            ["x-request-id", b64("req-e2e")],
        ]
    });
    let mut frames = vec![relay_frame(1, head_json.to_string().as_bytes())];
    let mut offset = 0_u64;
    for (idx, part) in parts.into_iter().enumerate() {
        let seq = u64::try_from(idx).unwrap_or(u64::MAX);
        let bytes = part.as_bytes();
        if offset >= cursor {
            frames.push(relay_data_frame(seq, offset, bytes));
        }
        offset += u64::try_from(bytes.len()).unwrap_or(0);
    }
    let done_json = json!({ "outcome": "complete" });
    frames.push(relay_frame(4, done_json.to_string().as_bytes()));

    let stream = futures_util::stream::unfold(
        (frames.into_iter().enumerate(), state, may_hold),
        |(mut iter, state, may_hold)| async move {
            let (idx, mut chunk) = iter.next()?;
            // A model thinks first, so clients know the turn before its text.
            if may_hold && idx == 0 && state.hold.armed.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if may_hold && idx == 1 && !state.hold.armed.load(Ordering::SeqCst) {
                state.again.wait_if_armed().await;
            }
            // Hold after frame 4 (status + created + output_item + content_part + first text delta)
            // so the client has already observed live streaming deltas mid-turn!
            if may_hold
                && idx == 5
                && state.hold.wait_if_armed().await
                && state.again.armed.load(Ordering::SeqCst)
            {
                let broken = json!({ "outcome": "upstream_failed", "phase": "response_body",
                    "transmission": "may_have_transmitted", "kind": "io", "timeout": false });
                chunk = relay_frame(4, broken.to_string().as_bytes());
                iter = Vec::new().into_iter().enumerate();
            }
            Some((
                Ok::<Frame<Bytes>, Infallible>(Frame::data(Bytes::from(chunk))),
                (iter, state, may_hold),
            ))
        },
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

async fn handle_gateway_req(
    state: Arc<TestGatewayState>,
    req: Request<Incoming>,
) -> Response<BoxBody<Bytes, Infallible>> {
    let key_ok = req
        .headers()
        .get("plak-gateway-key")
        .and_then(|v| v.to_str().ok())
        == Some(GATEWAY_KEY);
    if !key_ok {
        return gw_empty_resp(StatusCode::FORBIDDEN);
    }

    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let transmission_hdr = req
        .headers()
        .get("plak-gateway-transmission")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if method == Method::GET && path == "/versions" {
        return gw_json_resp(
            StatusCode::OK,
            &json!({ "versions": [2, 3], "instance": GATEWAY_INSTANCE }),
        );
    }
    if method != Method::POST {
        state.invalid.fetch_add(1, Ordering::Relaxed);
        return gw_empty_resp(StatusCode::BAD_REQUEST);
    }

    let Ok(collected) = req.into_body().collect().await else {
        return gw_empty_resp(StatusCode::BAD_REQUEST);
    };
    let bytes = collected.to_bytes();

    match path.as_str() {
        "/v3/admin" => {
            let Ok(call) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            let named = call["accounts"].as_array().cloned().unwrap_or_default();
            let mut served = state.accounts.served();
            if let [name] = &named[..] {
                served.retain(|account| name.as_str() == Some(account));
            }
            if named.len() <= 1 && !served.is_empty() {
                let rows: Vec<Value> = served
                    .iter()
                    .map(|account| json!({ "facts": gw_facts_json(account), "last_refresh": null }))
                    .collect();
                gw_json_resp(
                    StatusCode::OK,
                    &json!({ "response": "status", "rows": rows }),
                )
            } else {
                gw_json_resp(
                    StatusCode::OK,
                    &json!({ "response": "refused", "refusal": { "reason": "wrong_account_class" } }),
                )
            }
        }
        "/v3/facts" => {
            let Ok(call) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            let accounts = call["accounts"].as_array().cloned().unwrap_or_default();
            let served = state.accounts.served();
            let account = served
                .iter()
                .find(|served| accounts.len() == 1 && accounts[0].as_str() == Some(served));
            let Some(account) = account else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            gw_json_resp(
                StatusCode::OK,
                &json!({ "facts": [gw_facts_json(account)] }),
            )
        }
        "/v3/reserve" => {
            let Ok(reservation) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            let n = state.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("00000000-0000-4000-8000-{n:012}");
            state
                .reservations
                .lock()
                .unwrap()
                .insert(id.clone(), reservation);
            gw_json_resp(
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
            gw_json_resp(StatusCode::OK, &json!("claimed"))
        }
        "/v3/attach" => {
            let Ok(attach) = serde_json::from_slice::<Value>(&bytes) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            let tx_id = attach["transmission"]["id"].as_str().unwrap_or_default();
            let cursor = attach["cursor"].as_u64().unwrap_or(0);
            let parts = state.transmissions.lock().unwrap().get(tx_id).cloned();
            if let Some(parts) = parts {
                stream_relay_response(200, parts, cursor, state, false)
            } else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                gw_empty_resp(StatusCode::BAD_REQUEST)
            }
        }
        "/v3/relay" => {
            if bytes.len() < 4 {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            }
            let env_len =
                usize::try_from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                    .unwrap_or(0);
            if 4 + env_len > bytes.len() {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            }
            let Ok(envelope) = serde_json::from_slice::<Value>(&bytes[4..4 + env_len]) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            let Ok(body) = serde_json::from_slice::<Value>(&bytes[4 + env_len..]) else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            let account = envelope["account"].as_str().unwrap_or_default();
            if !state
                .accounts
                .served()
                .iter()
                .any(|served| served == account)
                || envelope["expected"]["account_binding"].as_str()
                    != Some(gw_account_binding(account).as_str())
                || envelope["url"].as_str() != Some("https://api.openai.com/v1/responses")
                || body["stream"].as_bool() != Some(true)
                || body["store"].as_bool() != Some(false)
            {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            }
            let Some((seen_instance, tx_id)) = transmission_hdr
                .as_deref()
                .and_then(|hdr| hdr.split_once('.'))
            else {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            };
            if seen_instance != GATEWAY_INSTANCE
                || state.reservations.lock().unwrap().remove(tx_id).is_none()
            {
                state.invalid.fetch_add(1, Ordering::Relaxed);
                return gw_empty_resp(StatusCode::BAD_REQUEST);
            }
            state.dispatches.fetch_add(1, Ordering::SeqCst);
            if let Some(refusal) = state.accounts.relayed(account, &body) {
                return stream_relay_response(429, vec![refusal], 0, state, false);
            }
            let resp_num = state.next_resp.fetch_add(1, Ordering::SeqCst) + 1;
            let model = body["model"].as_str().unwrap_or("gpt-5.6-luna");
            let step = script_step(&body);
            if let Some(tool_name) = step.tool_name() {
                state.tool_calls.lock().unwrap().push(tool_name.to_owned());
            }
            let parts = build_sse_events(resp_num, model, &step);
            state
                .transmissions
                .lock()
                .unwrap()
                .insert(tx_id.to_owned(), parts.clone());
            stream_relay_response(200, parts, 0, state, true)
        }
        _ => {
            state.invalid.fetch_add(1, Ordering::Relaxed);
            gw_empty_resp(StatusCode::NOT_FOUND)
        }
    }
}

// ============================================================================
// Full Stack Test Harness (NativeHost + Real plakd-runner + TestGateway + Client)
// ============================================================================

struct RealRunner {
    machine: Machine,
    serve_task: tokio::task::JoinHandle<()>,
    uplink_task: tokio::task::JoinHandle<()>,
    socket_path: PathBuf,
}

impl Drop for RealRunner {
    fn drop(&mut self) {
        self.uplink_task.abort();
        self.serve_task.abort();
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl RealRunner {
    fn stop(self) {
        drop(self);
    }

    /// Ends the runner under whatever it runs and starts it again, as another
    /// process of the same machine.
    async fn restart(&mut self) {
        for task in [&mut self.uplink_task, &mut self.serve_task] {
            task.abort();
            let _ = task.await;
        }
        let _ = fs::remove_file(&self.socket_path);
        self.machine.host_instance = uuid::Uuid::new_v4().to_string();
        let machine = self.machine.clone();
        self.serve_task = tokio::spawn(async move {
            let _ = plakd_runner::machine::serve(&machine).await;
        });
        wait_for_unix_socket(&self.socket_path, Duration::from_secs(10)).await;
        self.uplink_task = Self::uplink(self.machine.clone());
    }

    fn uplink(machine: Machine) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let _ = plakd_runner::edge::uplink(&machine).await;
        })
    }

    /// Dials the relay again. A host that ends takes its sockets with it; one
    /// that only drained in this process keeps the old leg open.
    async fn redial(&mut self) {
        self.uplink_task.abort();
        let _ = (&mut self.uplink_task).await;
        self.uplink_task = Self::uplink(self.machine.clone());
    }
}

impl Drop for E2eStack {
    fn drop(&mut self) {
        self.runner.take();
    }
}

enum WorkspaceInit {
    Git,
    ColocatedJj,
    Projects,
}

struct E2eStack {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    jj_only_workspace: Option<PathBuf>,
    gateway: TestGateway,
    host: Option<NativeHost>,
    host_cfg: HostConfig,
    runner: Option<RealRunner>,
    client_host: ClientHost,
    home_id: String,
}

impl E2eStack {
    async fn start() -> Self {
        Self::start_with(
            WorkspaceInit::Git,
            e2e_settings_json(&["alice@example.test"]),
        )
        .await
    }

    async fn start_with(workspace_init: WorkspaceInit, settings_json: String) -> Self {
        let (dir, root) = private_tempdir();
        let (runner_root, workspace, jj_only_workspace) = match workspace_init {
            WorkspaceInit::Git => {
                let ws = root.join("workspace");
                init_git_workspace(&ws);
                (ws.clone(), ws, None)
            }
            WorkspaceInit::Projects => {
                let code = root.join("code");
                (code.clone(), projects::init(&code), None)
            }
            WorkspaceInit::ColocatedJj => {
                let parent_root = root.join("workspaces");
                let (colocated, jj_only) = init_jj_workspaces(&parent_root);
                (parent_root, colocated, Some(jj_only))
            }
        };

        let gateway = TestGateway::start().await;

        // Phase 1: initialize host dir & mint stable `home_id`.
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

        // Phase 2: prepare real `plakd-runner` home, keypair, `runner.toml`, and edge consent.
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
            home: runner_home_dir.clone(),
            version: VersionTriple::current("native", "native"),
            host_instance: uuid::Uuid::new_v4().to_string(),
        };
        let runner_id = runner_machine.runner_home().runner_id().unwrap();

        let runner_toml_path = runner_machine.runner_home().config_path();
        let runner_toml = format!(
            "roots = [{}]\nidle_exit_seconds = 300\n\n[edge]\nurl = {}\nkey_file = {}\ntoken_file = {}\n",
            serde_json::to_string(&runner_root.display().to_string()).unwrap(),
            serde_json::to_string(&relay_ws_url).unwrap(),
            serde_json::to_string(&runner_edge_key.display().to_string()).unwrap(),
            serde_json::to_string(&runner_relay_token_file.display().to_string()).unwrap(),
        );
        write_private_file(&runner_toml_path, &runner_toml);

        let mut allow_out = Vec::new();
        plakd_runner::machine::allow(
            &runner_machine,
            &home_id,
            Some(&host_edge_pub),
            &mut allow_out,
        )
        .unwrap();

        // Phase 3: boot real `NativeHost` with configured runner & v3 Test Gateway.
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
        let host = NativeHost::start(host_cfg.clone()).await.unwrap();
        assert_eq!(host.home_id(), home_id);

        // Add User & Owner tokens and write `0600` bearer/admin files for real `plak-client`.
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

        let client_host = ClientHost::new(
            "native-e2e".to_owned(),
            ClientHostConfig {
                url: web_origin,
                bearer_file: Some(bearer_file),
                admin_file: Some(admin_file),
                machine: Some("devbox".to_owned()),
                workspace: Some(workspace.display().to_string()),
                ..ClientHostConfig::default()
            },
        )
        .unwrap();

        // Phase 4: start real `plakd-runner` daemon + real edge uplink.
        let socket_path = plakd_runner::machine::checked_socket(&runner_machine.runner_home())
            .expect("runner socket path must fit platform sockaddr_un");
        let serve_machine = runner_machine.clone();
        let serve_task = tokio::spawn(async move {
            let _ = plakd_runner::machine::serve(&serve_machine).await;
        });
        wait_for_unix_socket(&socket_path, Duration::from_secs(10)).await;

        let uplink_task = RealRunner::uplink(runner_machine.clone());

        let runner_link = Arc::clone(host.runner_link().expect("runner_link configured"));
        wait_until(Duration::from_secs(10), "runner uplink online", || {
            let presence = runner_link.runner_presence("local", &machine_hex, &home_id);
            presence.online
        })
        .await;

        // Phase 5: pair the runner via Unix admin socket POST /admin/runners/devbox/pair
        // and configure settings via PUT /admin/settings.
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
        assert_eq!(
            pair_resp.status,
            200,
            "pair failed: {}",
            pair_resp.body_text().unwrap_or_default()
        );
        let paired: Value = serde_json::from_slice(&pair_resp.body).unwrap();
        assert_eq!(paired["runner_id"], runner_id);
        assert_eq!(paired["pin"]["machine"], machine_id);

        let put_resp = unix_admin_request(
            host.admin_socket(),
            "PUT",
            "/admin/settings",
            &[("if-match", "\"0\""), ("content-type", "application/json")],
            Some(settings_json.as_bytes()),
        )
        .await
        .unwrap();
        assert_eq!(
            put_resp.status,
            204,
            "put settings failed: {}",
            put_resp.body_text().unwrap_or_default()
        );
        assert_eq!(put_resp.header("etag"), Some("\"1\""));

        Self {
            _dir: dir,
            workspace,
            jj_only_workspace,
            gateway,
            host: Some(host),
            host_cfg,
            runner: Some(RealRunner {
                machine: runner_machine,
                serve_task,
                uplink_task,
                socket_path,
            }),
            client_host,
            home_id,
        }
    }

    async fn shutdown(mut self) {
        if let Some(runner) = self.runner.take() {
            runner.stop();
        }
        if let Some(host) = self.host.take() {
            host.drain(Duration::from_secs(5), true).await.unwrap();
        }
        self.gateway.shutdown();
    }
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

async fn run_prompt_and_settle(
    conn: &mut Connection,
    view: &mut plak_client::session::View,
    text: &str,
) -> String {
    let sent = conn
        .submit(view, Mode::Prompt, text.to_owned(), Vec::new())
        .await
        .expect("submit prompt");
    let deadline = Instant::now() + Duration::from_secs(30);
    let finished = conn
        .wait(
            view,
            Some((sent, Until::Ended)),
            Some(deadline),
            &mut |_| {},
        )
        .await
        .expect("wait for turn end");
    assert!(
        matches!(
            finished.outcome,
            Outcome::Ended {
                phase: TurnPhase::Completed,
                ..
            }
        ),
        "expected Completed turn for {text:?}, got {:?}",
        finished.outcome
    );
    let settled = conn.settle(view, &finished).await;
    settled.text.expect("expected settled assistant text")
}

// ============================================================================
// Scenario 1 + 2: Real Client + Real Runner + v3 Gateway + Streaming +
//                 Usage + History FTS + Coding Tools + Workspace Read APIs
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_real_client_runner_gateway_streaming_tools_workspace_reads_usage_and_history_fts() {
    let stack = E2eStack::start().await;

    // 1a. Verify GET /api/runners/status via real plak-client reports `devbox` online.
    let runner_status = routes::get(&stack.client_host, "/api/runners/status")
        .await
        .unwrap();
    let runners = runner_status["runners"].as_array().unwrap();
    assert_eq!(runners.len(), 1, "{runner_status}");
    assert_eq!(runners[0]["name"], "devbox");
    assert_eq!(runners[0]["online"], true);

    // 1b. Verify POST /api/runners/devbox/dirs lists our allowed workspace root.
    let dirs = routes::post(&stack.client_host, "/api/runners/devbox/dirs", &json!({}))
        .await
        .unwrap();
    let roots: Vec<&str> = dirs["roots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let workspace_str = stack.workspace.display().to_string();
    assert!(
        roots.contains(&workspace_str.as_str()),
        "expected {workspace_str} in runner roots {dirs}"
    );

    // 1c. Verify GET /api/gateway/status via real plak-client sees our v3 test gateway.
    let gw_status = routes::get(&stack.client_host, "/api/gateway/status")
        .await
        .unwrap();
    assert_eq!(gw_status["gateway"], "reachable", "{gw_status}");
    assert_eq!(gw_status["accounts"][0]["account"], GATEWAY_ACCOUNT);
    assert_eq!(gw_status["accounts"][0]["ready"], true);

    // 1d. Connect real Wire Protocol 14 plak-client, create session on `devbox`, and attach.
    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let runner_label = conn.runner("devbox").await.unwrap();
    let (session_id, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace: workspace_str.clone(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();

    // 1e. Submit prompt with gateway hold armed after the first SSE text delta so
    //     we deterministically prove live streaming text deltas arrive over /wire
    //     before the model finishes, then release the hold and assert clean settle.
    stack.gateway.state.hold.arm();
    let sent = conn
        .submit(
            &mut view,
            Mode::Prompt,
            "hello alpha-beacon-99".to_owned(),
            Vec::new(),
        )
        .await
        .unwrap();
    let mut saw_partial_live_delta = false;
    let hold_gw = Arc::clone(&stack.gateway.state);
    let finished = conn
        .wait(
            &mut view,
            Some((sent, Until::Ended)),
            Some(Instant::now() + Duration::from_secs(30)),
            &mut |v| {
                for row in v.rows() {
                    if row.key.anchor >= (1_u64 << 63)
                        && let TranscriptRow::Assistant { text } = &row.row
                        && text == "echo "
                    {
                        saw_partial_live_delta = true;
                        hold_gw.hold.release_now();
                    }
                }
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            finished.outcome,
            Outcome::Ended {
                phase: TurnPhase::Completed,
                ..
            }
        ),
        "expected Completed first turn, got {:?}",
        finished.outcome
    );
    assert!(
        saw_partial_live_delta,
        "expected partial live streaming text delta (\"echo \") over /wire before settlement"
    );
    let settled = conn.settle(&mut view, &finished).await;
    assert_eq!(settled.text.as_deref(), Some("echo hello alpha-beacon-99"));

    // 1f. Verify Home usage rollup recorded the settled turn.
    let usage_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_usage = false;
    while Instant::now() < usage_deadline {
        let status = routes::get(&stack.client_host, "/api/gateway/status")
            .await
            .unwrap();
        if let Some(d30) = status["usage"]["30d"].as_object()
            && d30.contains_key(GATEWAY_ACCOUNT)
        {
            saw_usage = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_usage,
        "expected Home usage rollup for account '{GATEWAY_ACCOUNT}'"
    );

    // 1g. Verify Home SQLite FTS5 history indexing & `sessions_search` tool works end-to-end.
    let recall_answer = run_prompt_and_settle(&mut conn, &mut view, "recall alpha-beacon-99").await;
    assert!(
        recall_answer.contains("echo hello [alpha-beacon-99]"),
        "expected FTS5 history search to recall earlier assistant answer, got: {recall_answer}"
    );

    // 2a. Real coding tool execution (`write` + `read`) over paired RunnerLink on real runner.
    let tool_answer = run_prompt_and_settle(&mut conn, &mut view, "writefile").await;
    assert!(
        tool_answer.contains("written by real runner tool"),
        "expected read tool result in settled answer, got: {tool_answer}"
    );
    let written_path = stack.workspace.join("hello-e2e.txt");
    assert_eq!(
        fs::read_to_string(&written_path).expect("runner must have written real file on disk"),
        "written by real runner tool\n"
    );

    // 2b. Workspace read APIs via real plak-client: files/list, files/read, changes/status.
    let list_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/files/list"),
        &json!({ "path": "" }),
    )
    .await
    .unwrap();
    let entries = list_resp["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["path"] == "hello-e2e.txt"),
        "expected hello-e2e.txt in files/list: {list_resp}"
    );

    let read_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/files/read"),
        &json!({ "path": "hello-e2e.txt", "offset": 0, "max_bytes": 4096 }),
    )
    .await
    .unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(read_resp["bytes_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        "written by real runner tool\n"
    );

    let changes_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/changes/status"),
        &json!({}),
    )
    .await
    .unwrap();
    let changed_entries = changes_resp["entries"].as_array().unwrap();
    assert!(
        changed_entries.iter().any(|e| e["path"] == "hello-e2e.txt"),
        "expected hello-e2e.txt in changes/status: {changes_resp}"
    );

    // 2c. Real `bash` process tool execution over paired RunnerLink on the real runner
    //     (proves awaited runner process sessions work end-to-end on native hosts).
    let bash_answer = run_prompt_and_settle(&mut conn, &mut view, "runbash").await;
    assert!(
        bash_answer.contains("runner-exec-ok")
            && bash_answer.contains("written by real runner tool"),
        "expected real bash stdout in settled answer, got: {bash_answer}"
    );

    // 2d. Real foreground `bash` interrupted mid-turn: proves turn-end cleanup awaits
    //     termination on the runner cleanly (Cancelled, not OutcomeUnknown) and leaves
    //     the session healthy for subsequent turns.
    let sleep_flag = stack.workspace.join("sleep-started.flag");
    let cancel_sent = conn
        .submit(&mut view, Mode::Prompt, "sleepbash".to_owned(), Vec::new())
        .await
        .expect("submit sleepbash");
    wait_until(Duration::from_secs(15), "runner bash child started", || {
        sleep_flag.exists()
    })
    .await;
    let raw_pid: i32 = fs::read_to_string(&sleep_flag)
        .expect("sleep-started.flag must contain child pid")
        .trim()
        .parse()
        .expect("sleep-started.flag must hold an integer pid");
    let child_pid = Pid::from_raw(raw_pid).expect("child pid must be positive");
    assert!(
        test_kill_process(child_pid).is_ok(),
        "expected foreground sleep child pid {raw_pid} to be alive before interrupt"
    );
    conn.control(&view, plakd_wire_types::SessionIntent::Interrupt)
        .await
        .expect("interrupt running bash turn");
    let cancel_finished = conn
        .wait(
            &mut view,
            Some((cancel_sent, Until::Ended)),
            Some(Instant::now() + Duration::from_secs(15)),
            &mut |_| {},
        )
        .await
        .expect("wait for cancelled turn end");
    assert!(
        matches!(
            cancel_finished.outcome,
            Outcome::Ended {
                phase: TurnPhase::Cancelled,
                ..
            }
        ),
        "expected Cancelled turn after interrupting foreground bash, got {:?}",
        cancel_finished.outcome
    );
    let dead_deadline = Instant::now() + Duration::from_secs(2);
    let mut child_dead = false;
    while Instant::now() < dead_deadline {
        if test_kill_process(child_pid) == Err(rustix::io::Errno::SRCH) {
            child_dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        child_dead,
        "foreground sleep child pid {raw_pid} did not exit (expected ESRCH) after TurnPhase::Cancelled"
    );
    let after_cancel = run_prompt_and_settle(&mut conn, &mut view, "after-cancel").await;
    assert_eq!(after_cancel, "echo after-cancel");

    assert_eq!(
        stack.gateway.state.invalid.load(Ordering::Relaxed),
        0,
        "gateway received unexpected/invalid requests"
    );

    stack.shutdown().await;
}

// ============================================================================
// Scenario 3: Native Seeded Fork + Offline Export/Import + Delete Reclamation
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_native_seeded_fork_export_import_and_delete_disk_reclamation() {
    let stack = E2eStack::start().await;

    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let runner_label = conn.runner("devbox").await.unwrap();
    let (session_id, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace: stack.workspace.display().to_string(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();

    // Settle an initial turn so canonical history is populated.
    let first_answer = run_prompt_and_settle(&mut conn, &mut view, "seed-marker-77").await;
    assert_eq!(first_answer, "echo seed-marker-77");

    // Record the exact tree_id and persisted line directory of S1 before fork/import.
    let s1_tree_id = node.tree_id.clone();
    let s1_tree_db = stack
        .host_cfg
        .state_dir
        .join("trees")
        .join(format!("{s1_tree_id}.sqlite3"));
    assert!(s1_tree_db.exists(), "S1 tree store must exist");
    let s1_lines: Vec<String> = fs::read_dir(stack.host_cfg.state_dir.join("lines"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        s1_lines.len(),
        1,
        "expected exactly 1 root line for S1: {s1_lines:?}"
    );
    let s1_line_id = s1_lines[0].clone();
    let s1_line_dir = stack.host_cfg.state_dir.join("lines").join(&s1_line_id);
    assert!(s1_line_dir.join("session.sqlite3").exists());

    // 3a. Native Seeded Fork over `/wire` (exercises `open_seeded_hosted_sqlite`
    //     + `export_hosted_line` + `create_seeded_hosted_line` across Home <-> Tree <-> Line!).
    let fork_node = conn.fork(&view).await.unwrap();
    assert_ne!(fork_node.tree_id, s1_tree_id);
    let mut fork_view = conn.attach(&fork_node).await.unwrap();
    let fork_history = run_prompt_and_settle(&mut conn, &mut fork_view, "history").await;
    assert!(
        fork_history.contains("seed-marker-77"),
        "forked session must carry canonical history, got: {fork_history}"
    );

    // 3b. Offline Export (`GET /admin/sessions/<id>/export`) & Restore (`POST /admin/import`).
    let exported = routes::export(&stack.client_host, &session_id)
        .await
        .unwrap();
    assert!(
        !exported.is_empty(),
        "exported session archive must be non-empty"
    );

    let imported = routes::import(&stack.client_host, exported).await.unwrap();
    assert_eq!(imported["kind"], "created", "{imported}");
    let imported_session_id = imported["session"].as_str().unwrap().to_owned();
    let imported_tree_id = imported["tree_id"].as_str().unwrap().to_owned();
    assert_ne!(imported_session_id, session_id);

    // Confirm restored session lists in directory, opens, and carries exported history!
    let listed = conn.sessions(false).await.unwrap();
    assert!(
        listed.iter().any(|row| row.session == imported_session_id),
        "imported session {imported_session_id} must appear in directory"
    );
    let imported_node = wire::NodeAddress {
        tree_id: imported_tree_id.clone(),
        agent_id: imported_tree_id,
    };
    let mut imported_view = conn.attach(&imported_node).await.unwrap();
    let imported_history = run_prompt_and_settle(&mut conn, &mut imported_view, "history").await;
    assert!(
        imported_history.contains("seed-marker-77"),
        "imported session must carry exported canonical history, got: {imported_history}"
    );

    // 3c. Delete S1 (`DeleteSession` -> `closeForDelete` -> `forget`) and verify
    //     `<state_dir>/trees/<id>.sqlite3` and `<state_dir>/lines/<id>/` + lockfiles are erased!
    let delete_ans = conn
        .call(wire::Op::DeleteSession {
            session: session_id.clone(),
            abandon_children: false,
            abandon_jobs: false,
        })
        .await
        .unwrap();
    assert!(
        matches!(
            delete_ans,
            plak_client::Answer::Wire(wire::Answer::Deleted { .. })
        ),
        "expected Deleted answer, got {delete_ans:?}"
    );

    // Verify S1 is gone from directory immediately.
    let remaining = conn.sessions(true).await.unwrap();
    assert!(
        !remaining.iter().any(|row| row.session == session_id),
        "deleted session {session_id} must be removed from directory"
    );

    // Wait for Tree/Line forget alarm to reclaim disk files and sidecar lockfiles.
    wait_until(
        Duration::from_secs(15),
        "deleted tree and line disk reclamation",
        || {
            !s1_tree_db.exists()
                && !stack
                    .host_cfg
                    .state_dir
                    .join("trees")
                    .join(format!("{s1_tree_id}.sqlite3.lock"))
                    .exists()
                && !s1_line_dir.exists()
        },
    )
    .await;

    // Double-check no stray sidecar files remain for S1's tree.
    for suffix in ["", "-wal", "-shm", ".lock"] {
        let candidate = stack
            .host_cfg
            .state_dir
            .join("trees")
            .join(format!("{s1_tree_id}.sqlite3{suffix}"));
        assert!(
            !candidate.exists(),
            "stray tree file after delete: {}",
            candidate.display()
        );
    }
    assert!(!s1_line_dir.exists(), "deleted line directory still exists");

    stack.shutdown().await;
}

// ============================================================================
// Scenario 4: Mid-Turn Live Graceful Drain (1012 Service Restart) +
//             WAL Checkpoint + Cold Restart Recovery
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_mid_turn_graceful_drain_1012_wal_checkpoint_and_cold_restart() {
    let mut stack = E2eStack::start().await;
    let host = stack.host.take().unwrap();
    let admin_socket = host.admin_socket().to_path_buf();

    // Drive the host through the real production `run_until_shutdown()` loop!
    let host_task = tokio::spawn(async move { host.run_until_shutdown().await });

    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let runner_label = conn.runner("devbox").await.unwrap();
    let (session_id, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace: stack.workspace.display().to_string(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();

    // Turn 1 settles before drain.
    let t1 = run_prompt_and_settle(&mut conn, &mut view, "before-drain").await;
    assert_eq!(t1, "echo before-drain");

    // Arm the gateway mid-stream hold gate and submit Turn 2 so it is genuinely mid-flight!
    stack.gateway.state.hold.arm();
    let _sent = conn
        .submit(
            &mut view,
            Mode::Prompt,
            "during-drain".to_owned(),
            Vec::new(),
        )
        .await
        .unwrap();

    // Wait until the gateway has emitted the first SSE text delta and paused mid-stream.
    tokio::time::timeout(
        Duration::from_secs(15),
        stack.gateway.state.hold.wait_entered(),
    )
    .await
    .expect("turn 2 must enter mid-stream hold");

    // Trigger POST /_host/drain over the 0600 Unix admin socket while Turn 2 is live!
    let drain_resp = unix_admin_request(
        &admin_socket,
        "POST",
        "/_host/drain",
        &[("content-type", "application/json")],
        Some(br#"{"timeout_ms":10000,"cut":false}"#),
    )
    .await
    .unwrap();
    assert_eq!(drain_resp.status, 200);
    let reply: DrainReply = serde_json::from_slice(&drain_resp.body).unwrap();
    assert_eq!(reply.status, "draining");

    // Release the held stream shortly after drain begins so `drain()` waits for
    // the in-flight Line turn to quiesce and settle cleanly!
    let gw_state = Arc::clone(&stack.gateway.state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        gw_state.hold.release_now();
    });

    // Verify active `/wire` client receives `1012 Service Restart`!
    let mut saw_1012 = false;
    let close_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < close_deadline {
        match tokio::time::timeout(Duration::from_secs(5), conn.next()).await {
            Ok(Err(plak_client::Error::Closed(reason))) => {
                assert!(
                    reason.starts_with("1012 "),
                    "expected 1012 Service Restart close frame, got: {reason}"
                );
                saw_1012 = true;
                break;
            }
            Ok(Ok(_)) => {}
            other => panic!("unexpected /wire close result during drain: {other:?}"),
        }
    }
    assert!(saw_1012, "client must receive 1012 Service Restart");

    // Wait for `run_until_shutdown()` -> `drain()` to finish cleanly.
    tokio::time::timeout(Duration::from_secs(15), host_task)
        .await
        .expect("drain must complete within 15s")
        .unwrap()
        .unwrap();

    // Stop the old runner uplink (pointing to old port) cleanly.
    if let Some(runner) = stack.runner.take() {
        runner.stop();
    }

    // Verify WAL checkpointed (absent or 0 bytes), admin.sock removed, host.lock released!
    assert!(
        !admin_socket.exists(),
        "admin.sock must be removed on drain"
    );
    let home_wal = stack.host_cfg.state_dir.join("home.sqlite3-wal");
    if home_wal.exists() {
        assert_eq!(
            fs::metadata(&home_wal).unwrap().len(),
            0,
            "home.sqlite3-wal must be truncated to 0 bytes"
        );
    }
    let tree_wal = stack
        .host_cfg
        .state_dir
        .join("trees")
        .join(format!("{}.sqlite3-wal", node.tree_id));
    if tree_wal.exists() {
        assert_eq!(
            fs::metadata(&tree_wal).unwrap().len(),
            0,
            "tree WAL must be truncated to 0 bytes"
        );
    }
    let lines_root = stack.host_cfg.state_dir.join("lines");
    let line_dirs: Vec<PathBuf> = fs::read_dir(&lines_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert!(
        !line_dirs.is_empty(),
        "expected at least one line store directory under {}",
        lines_root.display()
    );
    for line_dir in &line_dirs {
        for wal_name in ["line.sqlite3-wal", "session.sqlite3-wal"] {
            let wal = line_dir.join(wal_name);
            if wal.exists() {
                assert_eq!(
                    fs::metadata(&wal).unwrap().len(),
                    0,
                    "line WAL {} must be truncated to 0 bytes",
                    wal.display()
                );
            }
        }
    }
    let lock = HostLock::acquire(&stack.host_cfg.state_dir).expect("host.lock must be released");
    drop(lock);

    // Cold-restart a fresh `NativeHost::start` on the exact same `state_dir`!
    let listen2 = free_loopback_addr();
    let web_origin2 = format!("http://{listen2}");
    let mut cfg2 = stack.host_cfg.clone();
    cfg2.listen = listen2;
    cfg2.web_origin = WebOrigin::parse(&web_origin2).unwrap();

    let host2 = NativeHost::start(cfg2).await.unwrap();
    assert_eq!(host2.home_id(), stack.home_id);

    // Verify persisted settings survived cold restart.
    let settings2 = unix_admin_request(host2.admin_socket(), "GET", "/admin/settings", &[], None)
        .await
        .unwrap();
    assert_eq!(settings2.status, 200);
    assert_eq!(settings2.header("etag"), Some("\"1\""));

    // Reconnect real `plak-client` to the restarted host and verify directory + history!
    let client_host2 = ClientHost::new(
        "native-e2e-restarted".to_owned(),
        ClientHostConfig {
            url: web_origin2,
            bearer_file: stack.client_host.config.bearer_file.clone(),
            admin_file: stack.client_host.config.admin_file.clone(),
            ..ClientHostConfig::default()
        },
    )
    .unwrap();
    let mut conn2 = Connection::open(&client_host2, "e2e-client-2")
        .await
        .unwrap();
    let sessions = conn2.sessions(false).await.unwrap();
    assert!(
        sessions.iter().any(|row| row.session == session_id),
        "restarted host must list persisted session {session_id}"
    );
    let view2 = conn2.attach(&node).await.unwrap();
    let assistant_texts: Vec<&str> = view2
        .rows()
        .filter_map(|r| match &r.row {
            TranscriptRow::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        assistant_texts.contains(&"echo before-drain"),
        "expected turn 1 persisted across restart: {assistant_texts:?}"
    );
    assert!(
        assistant_texts.contains(&"echo during-drain"),
        "expected mid-turn drained turn 2 settled & persisted across restart: {assistant_texts:?}"
    );

    host2.drain(Duration::from_secs(3), true).await.unwrap();
    stack.gateway.shutdown();
}

// ============================================================================
// Scenario 5: Security & Auth Conformance + Secret-Free Backup
// ============================================================================

fn collect_relative_paths(root: &Path, current: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(current).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_relative_paths(root, &path, out);
        } else {
            out.push(path.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_security_auth_revocation_csrf_and_secret_free_backup() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let web_origin = format!("http://{listen}");

    let init = init_host_dir(&InitHostOptions {
        state_dir: root.join("state"),
        config_dir: root.join("config"),
        listen: listen.to_string(),
        web_origin: web_origin.clone(),
        admin_socket: None,
        generate_relay_token: true,
        overwrite_config: false,
    })
    .unwrap();
    // Also place a gateway.key in config_dir to verify backups never include it.
    let gw_key_path = root.join("config").join("gateway.key");
    write_private_file(&gw_key_path, "secret-gw-key-do-not-backup\n");

    let cfg = HostConfig::load(&init.config_path).unwrap();
    let host = NativeHost::start(cfg).await.unwrap();
    let addr = host.listen_addr();

    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();
    let owner_token = host
        .token_auth()
        .add_token("ops", "ops@example.test", AuthRole::Owner, 1_700_000_001)
        .unwrap();

    // Admit alice in settings.
    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(e2e_settings_json(&["alice@example.test"]).as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204);

    // 5a. Owner token MUST be refused by POST /auth/login (403, no cookie).
    let owner_login = raw_http_request(
        addr,
        "POST",
        "/auth/login",
        &[
            ("origin", &web_origin),
            ("content-type", "application/json"),
            ("sec-fetch-site", "same-origin"),
        ],
        Some(&json!({ "token": owner_token.as_str() }).to_string()),
    )
    .await;
    assert_eq!(owner_login.status, 403);
    assert!(owner_login.header(SET_COOKIE.as_str()).is_none());

    // 5b. User token logs in -> HttpOnly; SameSite=Strict cookie.
    let user_login = raw_http_request(
        addr,
        "POST",
        "/auth/login",
        &[
            ("origin", &web_origin),
            ("content-type", "application/json"),
            ("sec-fetch-site", "same-origin"),
        ],
        Some(&json!({ "token": user_token.as_str() }).to_string()),
    )
    .await;
    assert_eq!(user_login.status, 200);
    let set_cookie = user_login.header(SET_COOKIE.as_str()).unwrap();
    assert!(set_cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    let cookie_pair = set_cookie.split(';').next().unwrap();

    // 5c. User token AND cookie MUST be refused on `/admin/*`.
    for path in ["/admin/settings", "/admin/diagnostics"] {
        let bearer_admin = raw_http_request(
            addr,
            "GET",
            path,
            &[("authorization", &format!("Bearer {}", user_token.as_str()))],
            None,
        )
        .await;
        assert_eq!(bearer_admin.status, 403, "User bearer allowed on {path}");

        let cookie_admin =
            raw_http_request(addr, "GET", path, &[(COOKIE.as_str(), cookie_pair)], None).await;
        assert_eq!(cookie_admin.status, 403, "User cookie allowed on {path}");
    }

    // 5d. CSRF: cookie-authenticated `/api/*` refuses missing & foreign `Origin`, admits exact.
    let missing_origin = raw_http_request(
        addr,
        "GET",
        "/api/settings",
        &[(COOKIE.as_str(), cookie_pair)],
        None,
    )
    .await;
    assert_eq!(missing_origin.status, 403);

    let foreign_origin = raw_http_request(
        addr,
        "GET",
        "/api/settings",
        &[
            (COOKIE.as_str(), cookie_pair),
            ("origin", "https://evil.example"),
        ],
        None,
    )
    .await;
    assert_eq!(foreign_origin.status, 403);

    let matching_origin = raw_http_request(
        addr,
        "GET",
        "/api/settings",
        &[(COOKIE.as_str(), cookie_pair), ("origin", &web_origin)],
        None,
    )
    .await;
    assert_eq!(matching_origin.status, 200);

    // 5e. POST /_host/backup snapshot MUST contain ZERO secret files (`tokens.toml`,
    //     `cookie.key`, `*.key`, `*.token`).
    let backup_resp = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/_host/backup",
        &[("content-type", "application/json")],
        Some(br#"{"label":"security-check"}"#),
    )
    .await
    .unwrap();
    assert_eq!(backup_resp.status, 200);
    let backup: BackupReply = serde_json::from_slice(&backup_resp.body).unwrap();
    let backup_dir = PathBuf::from(&backup.path);
    assert!(backup_dir.join("home.sqlite3").exists());
    assert!(backup_dir.join("settings.json").exists());

    let relay_token = fs::read_to_string(init.runner_relay_token_path.as_ref().unwrap())
        .unwrap()
        .trim()
        .to_owned();
    let forbidden_secrets = [
        "secret-gw-key-do-not-backup",
        user_token.as_str(),
        owner_token.as_str(),
        relay_token.as_str(),
    ];

    let mut backed_up_files = Vec::new();
    collect_relative_paths(&backup_dir, &backup_dir, &mut backed_up_files);
    for rel in &backed_up_files {
        let name = rel.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        assert_ne!(name, "tokens.toml", "backup leaked tokens.toml");
        assert_ne!(name, "cookie.key", "backup leaked cookie.key");
        assert!(
            !Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("key")),
            "backup leaked key file: {}",
            rel.display()
        );
        assert!(
            !Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("token")),
            "backup leaked token file: {}",
            rel.display()
        );
        let raw = fs::read(backup_dir.join(rel)).unwrap();
        for secret in forbidden_secrets {
            assert!(
                !raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
                "backup file {} contained secret material",
                rel.display()
            );
        }
    }

    // 5f. Option 2b revocation immediately invalidates BOTH Bearer AND previously issued cookie
    //     AND refuses new `plak-client` `/wire` connections!
    let bearer_file = root.join("alice.token");
    write_private_file(&bearer_file, &format!("{}\n", user_token.as_str()));
    let client_host = ClientHost::new(
        "sec-client".to_owned(),
        ClientHostConfig {
            url: web_origin.clone(),
            bearer_file: Some(bearer_file),
            ..ClientHostConfig::default()
        },
    )
    .unwrap();

    // Before revocation: `/wire` opens cleanly.
    let conn = Connection::open(&client_host, "sec-client").await.unwrap();
    drop(conn);

    // Revoke alice!
    host.token_auth().revoke_token("alice").unwrap();

    let revoked_bearer = raw_http_request(
        addr,
        "GET",
        "/api/settings",
        &[("authorization", &format!("Bearer {}", user_token.as_str()))],
        None,
    )
    .await;
    assert_eq!(revoked_bearer.status, 403);

    let revoked_cookie = raw_http_request(
        addr,
        "GET",
        "/api/settings",
        &[(COOKIE.as_str(), cookie_pair), ("origin", &web_origin)],
        None,
    )
    .await;
    assert_eq!(revoked_cookie.status, 403);

    let revoked_wire = Connection::open(&client_host, "sec-client").await;
    assert!(
        matches!(revoked_wire, Err(plak_client::Error::Auth { status: 403 })),
        "expected Auth 403 on revoked /wire connection"
    );

    host.drain(Duration::from_secs(3), true).await.unwrap();
}

// ============================================================================
// Scenario 6: Code Mode (`code-mode-js` + `code-mode-py`) Nested Runner Tools
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_code_mode_js_and_py_nested_runner_tools() {
    let stack = E2eStack::start_with(
        WorkspaceInit::Git,
        code_mode_settings_json(&["alice@example.test"]),
    )
    .await;

    let mut conn = Connection::open(&stack.client_host, "e2e-codemode")
        .await
        .unwrap();
    let runner_label = conn.runner("devbox").await.unwrap();
    let workspace_str = stack.workspace.display().to_string();

    // 6a. JavaScript Code Mode (`code-mode-js`): `exec` yields mid-cell and `wait`
    //     completes nested runner `write`, `read`, and `bash` calls cleanly through
    //     Line -> Tree -> Home.
    let (_js_session_id, js_node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label.clone(),
            workspace: workspace_str.clone(),
            profile: None,
            template: Some("coder-js".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut js_view = conn.attach(&js_node).await.unwrap();
    let js_answer = run_prompt_and_settle(&mut conn, &mut js_view, "codemode-js").await;
    assert!(
        js_answer.contains("js-ok: written from js code mode") && js_answer.contains("js-yield-ok"),
        "expected JS Code Mode nested runner result in settled answer, got: {js_answer}"
    );
    assert_eq!(
        fs::read_to_string(stack.workspace.join("codemode-js.txt"))
            .expect("JS Code Mode cell must have written file on runner"),
        "written from js code mode\n"
    );

    // Verify gateway observed both `exec` and `wait` calls for the yielded JS cell.
    {
        let calls = stack.gateway.state.tool_calls.lock().unwrap();
        assert!(
            calls.iter().any(|c| c == "exec"),
            "expected gateway to observe exec call: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c == "wait"),
            "expected gateway to observe wait continuation call for yielded JS cell: {calls:?}"
        );
    }

    // Verify nested tool rows persisted under the `exec` cell on fresh attach!
    let fresh_js = conn.attach(&js_node).await.unwrap();
    let js_tools: Vec<&plakd_wire_types::views::transcript::ToolItem> = fresh_js
        .rows()
        .filter_map(|r| match &r.row {
            TranscriptRow::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect();
    let exec_row = js_tools
        .iter()
        .find(|t| t.name == "exec")
        .expect("expected persisted exec tool row in JS Code Mode transcript");
    let nested_js: Vec<&plakd_wire_types::views::transcript::ToolItem> = js_tools
        .iter()
        .copied()
        .filter(|t| t.parent_call_id.as_deref() == Some(exec_row.call_id.as_str()))
        .collect();
    assert!(
        nested_js.len() >= 3,
        "expected nested write/read/bash tool rows under exec cell, got: {nested_js:?}"
    );
    let nested_js_names: Vec<&str> = nested_js.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        nested_js_names,
        vec!["write", "read", "process_session_start"],
        "expected nested write, read, and process_session_start (bash) rows in call order under JS exec cell"
    );
    assert!(
        nested_js.iter().all(|t| t.cell_id.is_some()),
        "expected every nested row to carry a cell_id: {nested_js:?}"
    );

    // 6b. Python Code Mode (`code-mode-py`): nested runner `write` + `read` cell.
    let (_py_session_id, py_node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace: workspace_str,
            profile: None,
            template: Some("coder-py".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut py_view = conn.attach(&py_node).await.unwrap();
    let py_answer = run_prompt_and_settle(&mut conn, &mut py_view, "codemode-py").await;
    assert!(
        py_answer.contains("py-ok: written from py code mode"),
        "expected Python Code Mode nested runner result in settled answer, got: {py_answer}"
    );
    assert_eq!(
        fs::read_to_string(stack.workspace.join("codemode-py.txt"))
            .expect("Python Code Mode cell must have written file on runner"),
        "written from py code mode\n"
    );

    let fresh_py = conn.attach(&py_node).await.unwrap();
    let py_tools: Vec<&plakd_wire_types::views::transcript::ToolItem> = fresh_py
        .rows()
        .filter_map(|r| match &r.row {
            TranscriptRow::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect();
    let py_exec = py_tools
        .iter()
        .find(|t| t.name == "exec")
        .expect("expected persisted exec tool row in Python Code Mode transcript");
    let nested_py: Vec<_> = py_tools
        .iter()
        .filter(|t| t.parent_call_id.as_deref() == Some(py_exec.call_id.as_str()))
        .collect();
    assert!(
        nested_py.len() >= 2,
        "expected nested write/read tool rows under Python exec cell, got: {nested_py:?}"
    );
    let nested_py_names: Vec<&str> = nested_py.iter().map(|t| t.name.as_str()).collect();
    assert!(
        nested_py_names
            .iter()
            .any(|n| matches!(*n, "write" | "write_file"))
            && nested_py_names
                .iter()
                .any(|n| matches!(*n, "read" | "read_file")),
        "expected nested write and read tool names under Python exec cell, got: {nested_py_names:?}"
    );

    assert_eq!(
        stack.gateway.state.invalid.load(Ordering::Relaxed),
        0,
        "gateway received unexpected/invalid requests"
    );

    stack.shutdown().await;
}

// ============================================================================
// Scenario 7: Subagent Tree Spawn, Runner Delegation, Persistence & Usage Rollup
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_subagent_tree_spawn_delegation_persistence_and_usage_rollup() {
    let stack = E2eStack::start_with(
        WorkspaceInit::Git,
        subagents_settings_json(&["alice@example.test"], false),
    )
    .await;

    // Each line warns its tree of a skill it leaves out, ahead of its records.
    let skill = stack.workspace.join(".agents/skills/broken");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "---\nname: broken\n").unwrap();

    let mut conn = Connection::open(&stack.client_host, "e2e-subagents")
        .await
        .unwrap();
    let runner_label = conn.runner("devbox").await.unwrap();
    let (session_id, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace: stack.workspace.display().to_string(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();

    // Root spawns a real `helper` child on `TreeActor`; child writes & reads
    // `child-output.txt` on the paired runner and returns via `submit_result`.
    let root_answer = run_prompt_and_settle(&mut conn, &mut view, "delegate-file").await;
    assert!(
        root_answer.contains("child-verified:")
            && root_answer.contains("written by delegated subagent"),
        "expected root answer to carry child's submitted runner result, got: {root_answer}"
    );
    assert_eq!(
        fs::read_to_string(stack.workspace.join("child-output.txt"))
            .expect("delegated child must have written child-output.txt on paired runner"),
        "written by delegated subagent\n"
    );

    // Verify Tree projection (`RefreshTopologyTree` -> `TreeView`).
    let tree = conn.topology(&mut view).await.unwrap();
    assert_eq!(tree.tree_id, node.tree_id);
    assert_eq!(
        tree.nodes.len(),
        2,
        "expected root + 1 spawned child in TreeView: {tree:?}"
    );
    let root_row = tree
        .nodes
        .iter()
        .find(|n| n.agent_id == node.agent_id)
        .expect("root node present in TreeView");
    assert_eq!(root_row.depth, 0);
    let child_row = tree
        .nodes
        .iter()
        .find(|n| n.agent_id != node.agent_id)
        .expect("child node present in TreeView");
    assert_eq!(child_row.depth, 1);
    assert_eq!(
        child_row.parent_agent_id.as_deref(),
        Some(node.agent_id.as_str())
    );
    assert_eq!(child_row.template.as_deref(), Some("helper"));
    assert!(
        child_row.has_session,
        "child must have a bound line session"
    );
    assert!(
        child_row.finished(),
        "child must have settled: {child_row:?}"
    );

    // Verify both root AND child Line stores are persisted on disk under `<state_dir>/lines/`.
    let line_dirs: Vec<PathBuf> = fs::read_dir(stack.host_cfg.state_dir.join("lines"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(
        line_dirs.len(),
        2,
        "expected 2 persisted line stores (root + child): {line_dirs:?}"
    );
    for dir in &line_dirs {
        assert!(
            dir.join("session.sqlite3").exists(),
            "expected session.sqlite3 in {}",
            dir.display()
        );
    }

    // Verify usage rollup in BOTH session usage projection AND Home `/api/gateway/status`.
    // Reattach on a fresh connection to confirm projection & usage survive reattach.
    let mut fresh_conn = Connection::open(&stack.client_host, "e2e-subagents-fresh")
        .await
        .unwrap();
    let mut fresh_view = fresh_conn.attach(&node).await.unwrap();
    let fresh_tree = fresh_conn.topology(&mut fresh_view).await.unwrap();
    assert_eq!(fresh_tree.nodes.len(), 2);

    // The root and the sub-agent each show their own warning once, first.
    let mut child_conn = Connection::open(&stack.client_host, "e2e-subagents-child")
        .await
        .unwrap();
    let child_view = child_conn
        .attach(&wire::NodeAddress {
            tree_id: node.tree_id.clone(),
            agent_id: child_row.agent_id.clone(),
        })
        .await
        .unwrap();
    for shown in [&fresh_view, &child_view] {
        let rows: Vec<String> = shown
            .rows()
            .map(|row| serde_json::to_string(&row.row).unwrap())
            .collect();
        let warned: Vec<_> = rows
            .iter()
            .map(|row| row.contains("skill not listed"))
            .collect();
        assert!(warned[0], "{rows:#?}");
        assert_eq!(
            warned.iter().filter(|warned| **warned).count(),
            1,
            "{rows:#?}"
        );
    }
    drop(child_conn);

    let usage = fresh_view
        .session_usage
        .as_ref()
        .or(view.session_usage.as_ref())
        .expect("expected SessionUsage observation on root attachment");
    assert_eq!(
        usage.agents.len(),
        2,
        "expected session usage rollup for root + child: {usage:?}"
    );
    assert!(
        usage.total.turns >= 2 && usage.total.model_calls >= 5,
        "expected rolled-up turns/model_calls across root + child: {usage:?}"
    );

    let expected_dispatches = stack.gateway.state.dispatches.load(Ordering::SeqCst);
    assert!(
        expected_dispatches >= 5,
        "expected at least 5 model dispatches across root + child, got {expected_dispatches}"
    );
    let usage_deadline = Instant::now() + Duration::from_secs(5);
    let mut rolled_up_input_tokens = 0_u64;
    while Instant::now() < usage_deadline {
        let status = routes::get(&stack.client_host, "/api/gateway/status")
            .await
            .unwrap();
        if let Some(tokens) = status["usage"]["30d"][GATEWAY_ACCOUNT]["input_tokens"].as_u64() {
            rolled_up_input_tokens = tokens;
            // Root (3 dispatches) + child (4 dispatches) * 24 input_tokens = 168 > 72 (root alone).
            if rolled_up_input_tokens >= expected_dispatches * 24 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        rolled_up_input_tokens >= expected_dispatches * 24,
        "expected Home usage rollup to include root + child tokens (>= {}), got {rolled_up_input_tokens}",
        expected_dispatches * 24
    );

    // Deleting the session must reclaim the Tree store AND BOTH root + child Line stores.
    drop(fresh_conn);
    let delete_ans = conn
        .call(wire::Op::DeleteSession {
            session: session_id.clone(),
            abandon_children: false,
            abandon_jobs: false,
        })
        .await
        .unwrap();
    assert!(matches!(
        delete_ans,
        plak_client::Answer::Wire(wire::Answer::Deleted { .. })
    ));
    let tree_db = stack
        .host_cfg
        .state_dir
        .join("trees")
        .join(format!("{}.sqlite3", node.tree_id));
    wait_until(
        Duration::from_secs(15),
        "tree and both root+child line stores reclaimed",
        || !tree_db.exists() && line_dirs.iter().all(|dir| !dir.exists()),
    )
    .await;

    assert_eq!(stack.gateway.state.invalid.load(Ordering::Relaxed), 0);
    stack.shutdown().await;
}

// ============================================================================
// Scenario 8: Real `jj` VCS Workspace Detection, Reads, Diffs, and Fork+Adopt
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_jj_vcs_workspace_detection_reads_diffs_and_fork_adopt() {
    let stack = E2eStack::start_with(
        WorkspaceInit::ColocatedJj,
        subagents_settings_json(&["alice@example.test"], true),
    )
    .await;
    let colocated_str = stack.workspace.display().to_string();
    let jj_only_str = stack
        .jj_only_workspace
        .as_ref()
        .unwrap()
        .display()
        .to_string();

    // 8a. Verify `POST /api/runners/devbox/dirs` reports `is_jj: true` for both
    //     colocated (`is_git: true, is_jj: true`) and pure jj (`is_git: false, is_jj: true`).
    let dirs = routes::post(&stack.client_host, "/api/runners/devbox/dirs", &json!({}))
        .await
        .unwrap();
    let dir_entries = dirs["entries"].as_array().expect("dirs entries array");
    let colocated_entry = dir_entries
        .iter()
        .find(|e| e["path"].as_str() == Some(colocated_str.as_str()))
        .unwrap_or_else(|| panic!("expected jj-repo in dirs response: {dirs}"));
    assert_eq!(colocated_entry["is_jj"], true, "{colocated_entry}");
    assert_eq!(colocated_entry["is_git"], true, "{colocated_entry}");

    let jj_only_entry = dir_entries
        .iter()
        .find(|e| e["path"].as_str() == Some(jj_only_str.as_str()))
        .unwrap_or_else(|| panic!("expected jj-only in dirs response: {dirs}"));
    assert_eq!(jj_only_entry["is_jj"], true, "{jj_only_entry}");
    assert_eq!(jj_only_entry["is_git"], false, "{jj_only_entry}");

    // 8b. Create session inside the colocated `jj` repo and mutate tracked `README.md`.
    let mut conn = Connection::open(&stack.client_host, "e2e-jj-vcs")
        .await
        .unwrap();
    let runner_label = conn.runner("devbox").await.unwrap();
    let (session_id, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner: runner_label,
            workspace: colocated_str.clone(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();

    let mutate_answer = run_prompt_and_settle(&mut conn, &mut view, "mutate-readme").await;
    assert!(
        mutate_answer.contains("readme mutated:"),
        "unexpected mutate-readme answer: {mutate_answer}"
    );

    // 8c. Verify workspace file & VCS APIs (`files/list`, `files/read`,
    //     `changes/status`, `changes/diff`).
    let list_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/files/list"),
        &json!({ "path": "" }),
    )
    .await
    .unwrap();
    let file_entries = list_resp["entries"].as_array().unwrap();
    assert!(
        file_entries.iter().any(|e| e["path"] == "README.md"),
        "expected README.md in files/list: {list_resp}"
    );
    assert!(
        !file_entries
            .iter()
            .any(|e| matches!(e["path"].as_str(), Some(".jj" | ".git"))),
        "files/list must not expose protected .jj/.git directories: {list_resp}"
    );

    let read_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/files/read"),
        &json!({ "path": "README.md", "offset": 0, "max_bytes": 4096 }),
    )
    .await
    .unwrap();
    let decoded_readme = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(read_resp["bytes_b64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        decoded_readme,
        "# jj e2e workspace\nline two\nmutated-in-jj-turn\n"
    );

    let status_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/changes/status"),
        &json!({}),
    )
    .await
    .unwrap();
    assert_eq!(
        status_resp["git_view"], true,
        "colocated jj repo must report git_view: true in changes/status: {status_resp}"
    );
    let readme_change = status_resp["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "README.md")
        .unwrap_or_else(|| panic!("expected README.md in changes/status: {status_resp}"))
        .clone();

    let diff_resp = routes::post(
        &stack.client_host,
        &format!("/api/sessions/{session_id}/changes/diff"),
        &json!({
            "repository": status_resp["repository"],
            "observation": status_resp["observation"],
            "entry": readme_change,
        }),
    )
    .await
    .unwrap();
    assert_eq!(diff_resp["binary"], false, "{diff_resp}");
    let patch_text = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(diff_resp["bytes_b64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(
        patch_text.contains("+mutated-in-jj-turn"),
        "expected unified diff for README.md to contain added line, got:\n{patch_text}"
    );

    // 8d. Real `jj` occupancy VCS lifecycle (`host:vcs` parity): mint a forked `jj`
    //     workspace (`jj workspace add`), have child edit inside the copy, seal,
    //     verify root isolation and minted workspace existence BEFORE adopt,
    //     adopt candidate into the root `jj` repo with exact JSON outcome verification,
    //     and verify unmint on delete.
    let child_file = stack.workspace.join("jj-child.txt");
    assert!(
        !child_file.exists(),
        "jj-child.txt must not exist before forked child runs"
    );
    let sealed_answer = run_prompt_and_settle(&mut conn, &mut view, "jj-fork-spawn").await;
    let forked_child_id = sealed_answer
        .strip_prefix("jj-fork-sealed:")
        .unwrap_or_else(|| panic!("expected jj-fork-sealed:<id>, got: {sealed_answer}"))
        .trim()
        .to_owned();

    // Before adopt: root workspace MUST NOT have `jj-child.txt`, and `.plak/workspaces`
    // MUST contain the minted `jj` workspace copy (so the post-delete unmint check is non-vacuous).
    assert!(
        !child_file.exists(),
        "forked child edit must stay isolated from root workspace prior to adopt"
    );
    let workspaces_dir = stack.workspace.join(".plak").join("workspaces");
    let minted_entries: Vec<PathBuf> = fs::read_dir(&workspaces_dir)
        .unwrap_or_else(|err| {
            panic!(
                "expected minted jj workspace under {} before adopt: {err}",
                workspaces_dir.display()
            )
        })
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        !minted_entries.is_empty(),
        "expected at least one minted jj copy under {} before adopt",
        workspaces_dir.display()
    );

    let adopt_raw = run_prompt_and_settle(
        &mut conn,
        &mut view,
        &format!("jj-fork-adopt {forked_child_id}"),
    )
    .await;
    let adopt_outer: Value = serde_json::from_str(&adopt_raw).unwrap_or_else(|err| {
        panic!("apply_agent_changes output must be JSON ({err}): {adopt_raw}")
    });
    let adopt_payload: Value = if let Some(inner) = adopt_outer["result"].as_str() {
        serde_json::from_str(inner).unwrap_or_else(|err| {
            panic!("apply_agent_changes inner result must be JSON ({err}): {inner}")
        })
    } else {
        adopt_outer
    };
    assert_eq!(
        adopt_payload["outcome"].as_str(),
        Some("adopted"),
        "expected exact outcome == \"adopted\" from apply_agent_changes, got: {adopt_payload}"
    );
    let adopted_files: Vec<&str> = adopt_payload["files"]
        .as_array()
        .expect("adopt payload must include files array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        adopted_files
            .iter()
            .any(|entry| entry.contains("jj-child.txt")),
        "expected jj-child.txt in adopted files list: {adopted_files:?}"
    );
    assert_eq!(
        fs::read_to_string(&child_file)
            .expect("adopted jj-child.txt must land in root jj workspace"),
        "landed from jj forked subagent\n"
    );
    let tree = conn.topology(&mut view).await.unwrap();
    let forked_child = tree
        .nodes
        .iter()
        .find(|n| n.agent_id == forked_child_id)
        .expect("forked child present in TreeView");
    assert_eq!(forked_child.workspace_mode, WorkspaceMode::Fork);

    // Deleting the session removes the minted `jj` workspace (`unmint`/`unpin`)
    // and reclaims Tree/Line stores while keeping adopted files in the root repo.
    let delete_ans = conn
        .call(wire::Op::DeleteSession {
            session: session_id.clone(),
            abandon_children: false,
            abandon_jobs: false,
        })
        .await
        .unwrap();
    assert!(matches!(
        delete_ans,
        plak_client::Answer::Wire(wire::Answer::Deleted { .. })
    ));
    let tree_db = stack
        .host_cfg
        .state_dir
        .join("trees")
        .join(format!("{}.sqlite3", node.tree_id));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let no_copies = !workspaces_dir.exists()
            || fs::read_dir(&workspaces_dir).map_or(true, |mut entries| entries.next().is_none());
        if !tree_db.exists() && no_copies {
            break;
        }
        if Instant::now() >= deadline {
            let remaining_ws: Vec<PathBuf> = fs::read_dir(&workspaces_dir)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect();
            let remaining_lines: Vec<PathBuf> =
                fs::read_dir(stack.host_cfg.state_dir.join("lines"))
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .collect();
            panic!(
                "timed out waiting for jj forked workspace unminted and tree reclaimed: \
                 tree_db_exists={} remaining_ws={remaining_ws:?} remaining_lines={remaining_lines:?}",
                tree_db.exists()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        fs::read_to_string(&child_file).unwrap(),
        "landed from jj forked subagent\n",
        "adopted file must survive session deletion"
    );

    assert_eq!(stack.gateway.state.invalid.load(Ordering::Relaxed), 0);
    stack.shutdown().await;
}

// ============================================================================
// Scenario 9: Usage Limit in the Watched List, and a Resync During a Reply
// ============================================================================

/// The next v14 frame `pick` takes from `conn`.
async fn next_frame<T>(
    conn: &mut Connection,
    what: &str,
    mut pick: impl FnMut(HostFrameV14) -> Option<T>,
) -> T {
    let read = async {
        loop {
            if let HostFrame::Draft(frame) = conn.next().await.unwrap()
                && let Some(value) = pick(*frame)
            {
                return value;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), read)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// The next row the watched list sends that satisfies `wanted`.
async fn watched(
    conn: &mut Connection,
    what: &str,
    wanted: impl Fn(&SessionRow) -> bool,
) -> SessionRow {
    next_frame(conn, what, |frame| match frame {
        HostFrameV14::Directory { rows, .. } => rows.into_iter().find(&wanted),
        _ => None,
    })
    .await
}

/// The live reply in the next baseline, if it carries one.
async fn live_reply(conn: &mut Connection) -> Option<String> {
    let page = next_frame(conn, "a baseline", |frame| match frame {
        HostFrameV14::Snapshot(page) => Some(page),
        _ => None,
    })
    .await;
    let live = page.live_rows.first()?.row;
    page.items.into_iter().find_map(|item| match item.row.0 {
        TranscriptRow::Assistant { text } if item.key == live => Some(text),
        _ => None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_usage_limit_is_listed_until_the_next_prompt_and_a_resync_carries_the_reply() {
    let stack = E2eStack::start().await;
    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let runner = conn.runner("devbox").await.unwrap();
    let (_, node) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner,
            workspace: stack.workspace.display().to_string(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();
    let mut list = Connection::open(&stack.client_host, "e2e-list")
        .await
        .unwrap();
    list.watch(false).await.unwrap();

    let asked = gw_now_ms() / 1000;
    conn.submit(&mut view, Mode::Prompt, "quota".to_owned(), Vec::new())
        .await
        .unwrap();
    let limited = watched(&mut list, "the usage limit", |row| {
        !row.attention.is_empty()
    })
    .await;
    assert_eq!(
        limited.attention,
        [AttentionReason::UsageLimit {
            account: GATEWAY_ACCOUNT.to_owned(),
            since: limited.updated_at,
            continue_at: None,
        }]
    );
    assert!((asked..=gw_now_ms() / 1000).contains(&limited.updated_at));

    // The next reply stops after its first text; the prompt alone ended the limit.
    stack.gateway.state.hold.arm();
    conn.submit(&mut view, Mode::Prompt, "again".to_owned(), Vec::new())
        .await
        .unwrap();
    let row = watched(&mut list, "the running turn", |row| {
        row.activity == wire::SessionActivity::Busy
    })
    .await;
    assert_eq!(row.attention, []);

    // No text follows while the reply is held, so once the connection is
    // quiet the resync's own baseline has to carry what it streamed.
    while live_reply(&mut conn).await.as_deref() != Some("echo ") {}
    while tokio::time::timeout(Duration::from_millis(500), conn.next())
        .await
        .is_ok()
    {}
    let resync = plakd_wire_types::SessionIntent::ResyncTranscript {
        scope: TranscriptScope::Root,
    };
    conn.control(&view, resync).await.unwrap();
    assert_eq!(live_reply(&mut conn).await.as_deref(), Some("echo "));
    // So does the first page of a client that attaches now.
    let mut late = Connection::open(&stack.client_host, "e2e-late")
        .await
        .unwrap();
    let page = late.attach(&node).await.unwrap();
    let shown = &page.rows().last().unwrap().row;
    assert!(
        matches!(shown, TranscriptRow::Assistant { text } if text == "echo "),
        "{shown:?}"
    );
    stack.gateway.state.hold.release_now();
    let row = watched(&mut list, "the ended turn", |row| {
        row.activity == wire::SessionActivity::Idle
    })
    .await;
    assert_eq!(row.attention, []);

    assert_eq!(stack.gateway.state.invalid.load(Ordering::Relaxed), 0);
    stack.shutdown().await;
}

/// The settings that `plak-host settings init` writes for a new host are enough
/// for a session that answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_session_starts_on_the_first_settings() {
    let settings = plakd_native::ops::build_minimal_settings(
        &["alice@example.test".to_owned()],
        &["openai=lead".to_owned()],
    )
    .unwrap();
    let settings = serde_json::to_string(&settings).unwrap();
    let stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let mut conn = Connection::open(&stack.client_host, "first").await.unwrap();
    let runner = conn.runner("devbox").await.unwrap();
    let session = NewSession {
        request_id: uuid::Uuid::new_v4().to_string(),
        runner,
        workspace: stack.workspace.display().to_string(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
    };
    let (_, node) = conn.create(session).await.unwrap();
    let mut view = conn.attach(&node).await.unwrap();
    let reply = run_prompt_and_settle(&mut conn, &mut view, "hello").await;
    assert_eq!(reply, "echo hello");
    stack.shutdown().await;
}
