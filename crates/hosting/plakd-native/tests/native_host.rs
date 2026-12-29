//! End-to-end integration tests for the complete native Plak host runtime:
//! 1. Unix admin socket (`/_host/status`, `/admin/settings` without bearer token)
//!    vs remote `/admin/settings` (`Owner` token required; refuses `User` & cookie).
//! 2. `POST /auth/login` (`User` token -> `HttpOnly; SameSite=Strict` cookie;
//!    refuses `Owner` token!) + `GET /api/settings` cookie CSRF enforcement.
//! 3. Wire Protocol 14 `/wire` WebSocket: `hello`, `session_options`,
//!    `watch_sessions`, `new_session`, and `directory` update flowing through
//!    real `HomeActor <-> TreeActor <-> LineActor` across sharded `LocalSet`s.
//! 4. Token revocation immediately invalidates both bearer auth and cookies.
//! 5. Graceful `drain` closes active `/wire` sockets with `1012`, checkpoints
//!    WAL (`TRUNCATE`), releases `host.lock`, and restarts cleanly with
//!    recovered settings & sessions.
//! 6. `RunnerLink` WebSocket served on main TCP listener `/v1/...` pairs via
//!    real RFC 7250 Ed25519 TLS 1.3 carrier (`POST /admin/runners/<name>/pair`)
//!    and reports online presence to `HomeActor` (`GET /api/runners/status`).
//! 7. Static assets (`O_NOFOLLOW`, symlink refusal, CSP headers) & `/_host/backup`.
//! 8. The sign-in page of a host with a web build, its script run against the
//!    real `/auth/login`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::unwrap_in_result,
    reason = "integration tests"
)]

use std::collections::BTreeMap;
use std::fs;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use http::header::{COOKIE, HeaderValue, ORIGIN, SET_COOKIE};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use plakd_core::line::cell_heap::CellHeap;
use plakd_core::runner::carrier::{generate_key, printed_public_key, private_key, public_key};
use plakd_native::auth::{AuthRole, SESSION_COOKIE_NAME, TokenSummary};
use plakd_native::config::{EndpointOrigin, HostConfig, RunnerEntry, WebOrigin};
use plakd_native::holder::HostLock;
use plakd_native::lifecycle::{HostStartOptions, NativeHost};
use plakd_native::ops::{
    BackupReply, DrainReply, HostStatus, InitHostOptions, ReportedNofile, current_nofile_limits,
    init_host_dir, unix_admin_request,
};
use plakd_native::runner_link::{CHUNK_BYTES, RECEIPT_BYTES, RELAY_WINDOW, RunnerLink};
use plakd_native::server::tokens::request_edit;
use plakd_wire_types::hosted_settings::HostedLineTools;
use plakd_wire_types::v14::WIRE_VERSION;
use plakd_wire_types::wire::{self, ClientFrame, Hello, HostFrame, Op, RunnerLabel};
use plakous::codemode::{
    JavaScriptCell, JavaScriptSetup, JavaScriptTool, JavaScriptToolKind, Limits, OutputItem,
    Request as CellRequest, Settings, Status,
};
use plakous::runner::protocol::{
    Hello as RunnerHello, HostFrame as RunnerHostFrame, RunnerFrame, VersionTriple, frame,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(dir.path()).unwrap();
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
    (dir, canonical)
}

fn free_loopback_addr() -> SocketAddr {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn sample_settings_json(principals: &[&str]) -> String {
    json!({
        "revision": 1,
        "default_profile": { "root": "coder", "working_set": [] },
        "profiles": {},
        "templates": {
            "coder": {
                "account": "openai-api",
                "model": "gpt-5.4",
                "composition": "direct",
                "protocol": "auto",
                "description": "Root",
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
        "principals": principals,
        "subagents": false,
        "max_model_rounds": 1,
        "compaction_enabled": false
    })
    .to_string()
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpReply {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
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
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    task.abort();
    HttpReply {
        status,
        headers: resp_headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn dial_wire_ws(
    addr: SocketAddr,
    web_origin: &str,
    auth_header: (&str, &str),
) -> WebSocketStream<TcpStream> {
    let stream = TcpStream::connect(addr).await.unwrap();
    let url = format!("ws://{addr}/wire");
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert(ORIGIN, HeaderValue::from_str(web_origin).unwrap());
    req.headers_mut().insert(
        http::header::HeaderName::from_bytes(auth_header.0.as_bytes()).unwrap(),
        HeaderValue::from_str(auth_header.1).unwrap(),
    );
    let (ws, resp) = tokio_tungstenite::client_async(req, stream).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    ws
}

fn build_config(
    root: &std::path::Path,
    listen: SocketAddr,
    assets_dir: Option<PathBuf>,
    runners: BTreeMap<String, RunnerEntry>,
) -> HostConfig {
    let state_dir = root.join("state");
    let config_dir = root.join("config");
    let web_origin = WebOrigin::parse(&format!("http://{listen}")).unwrap();
    HostConfig {
        admin_socket: state_dir.join("admin.sock"),
        runner_edge_key_file: config_dir.join("runner-edge.key"),
        runner_relay_token_file: config_dir.join("runner-relay.token"),
        tokens_file: config_dir.join("tokens.toml"),
        cookie_key_file: config_dir.join("cookie.key"),
        runners_file: state_dir.join("runners.toml"),
        state_dir,
        config_dir,
        listen,
        web_origin,
        gateway_url: None,
        gateway_key_file: None,
        assets_dir,
        line_warm_ms: 60_000,
        max_open_actors: 32,
        worker_shards: 2,
        code_mode_heap_mib: CellHeap::default(),
        line_tools: HostedLineTools::default(),
        runners,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[tokio::test]
async fn unix_admin_remote_auth_cookies_csrf_revocation_and_backup() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let web_origin = format!("http://{listen}");

    let assets_dir = root.join("assets");
    fs::create_dir(&assets_dir).unwrap();
    fs::write(assets_dir.join("index.html"), "<html>plak</html>").unwrap();
    fs::write(assets_dir.join("app.ttf"), "font").unwrap();
    let outside_secret = root.join("outside.txt");
    fs::write(&outside_secret, "secret-outside").unwrap();
    symlink(&outside_secret, assets_dir.join("escape.txt")).unwrap();

    let cfg = build_config(&root, listen, Some(assets_dir), BTreeMap::new());
    let host = NativeHost::start(cfg.clone()).await.unwrap();
    let addr = host.listen_addr();

    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();
    let owner_token = host
        .token_auth()
        .add_token("ops", "ops@example.test", AuthRole::Owner, 1_700_000_001)
        .unwrap();

    // 1a. GET /_host/status on Unix admin socket succeeds without bearer token.
    let status_resp = unix_admin_request(host.admin_socket(), "GET", "/_host/status", &[], None)
        .await
        .unwrap();
    assert_eq!(status_resp.status, 200);
    // A host that answers here takes token edits too.
    let live = request_edit(
        &cfg.token_socket(),
        "live",
        Some(("live@example.test", AuthRole::User)),
    )
    .await
    .unwrap();
    assert!(!live.is_empty());
    let named_live = |t: &TokenSummary| t.name == "live";
    assert!(host.token_auth().list_tokens().iter().any(named_live));
    request_edit(&cfg.token_socket(), "live", None)
        .await
        .unwrap();
    assert!(!host.token_auth().list_tokens().iter().any(named_live));
    let status: HostStatus = serde_json::from_slice(&status_resp.body).unwrap();
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.home_id, host.home_id());
    assert_eq!(status.listen_addr, addr.to_string());
    let expected_nofile = current_nofile_limits();
    assert_eq!(
        status.nofile_soft,
        ReportedNofile::from_rlimit(expected_nofile.soft)
    );
    assert_eq!(
        status.nofile_hard,
        ReportedNofile::from_rlimit(expected_nofile.hard)
    );
    assert_eq!(status.active_ws_sockets, 0);

    // 1b. PUT /admin/settings over Unix admin socket (no bearer token needed!).
    let settings_body = sample_settings_json(&["alice@example.test"]);
    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(settings_body.as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204, "{}", put_resp.body_text().unwrap());
    assert_eq!(put_resp.header("etag"), Some("\"1\""));

    // 2a. POST /auth/login refuses Owner token with 403 and sets NO cookie!
    let owner_login = http_request(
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

    // 2b. POST /auth/login with User token sets HttpOnly; SameSite=Strict cookie.
    let user_login = http_request(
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
    assert_eq!(user_login.status, 200, "{}", user_login.body);
    let set_cookie = user_login.header(SET_COOKIE.as_str()).unwrap();
    assert!(set_cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    let cookie_pair = set_cookie.split(';').next().unwrap();

    // 1c. Remote /admin/settings requires Owner bearer token (refuses User token & cookie).
    let admin_unauth = http_request(addr, "GET", "/admin/settings", &[], None).await;
    assert_eq!(admin_unauth.status, 403);

    let admin_user = http_request(
        addr,
        "GET",
        "/admin/settings",
        &[("authorization", &format!("Bearer {}", user_token.as_str()))],
        None,
    )
    .await;
    assert_eq!(admin_user.status, 403);

    let admin_cookie = http_request(
        addr,
        "GET",
        "/admin/settings",
        &[(COOKIE.as_str(), cookie_pair)],
        None,
    )
    .await;
    assert_eq!(admin_cookie.status, 403);

    let admin_owner = http_request(
        addr,
        "GET",
        "/admin/settings",
        &[("authorization", &format!("Bearer {}", owner_token.as_str()))],
        None,
    )
    .await;
    assert_eq!(admin_owner.status, 200);
    assert_eq!(admin_owner.header("etag"), Some("\"1\""));
    assert!(admin_owner.body.contains("alice@example.test"));

    // 2c. Cookie-authenticated GET /api/settings requires matching Origin or
    // `Sec-Fetch-Site: same-origin` (browser same-origin fetch), and rejects
    // missing headers, foreign Origin, or cross-site Sec-Fetch-Site.
    let api_missing_origin = http_request(
        addr,
        "GET",
        "/api/settings",
        &[(COOKIE.as_str(), cookie_pair)],
        None,
    )
    .await;
    assert_eq!(api_missing_origin.status, 403);

    let api_foreign_origin = http_request(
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
    assert_eq!(api_foreign_origin.status, 403);

    let api_cross_site_fetch = http_request(
        addr,
        "GET",
        "/api/settings",
        &[
            (COOKIE.as_str(), cookie_pair),
            ("sec-fetch-site", "cross-site"),
        ],
        None,
    )
    .await;
    assert_eq!(api_cross_site_fetch.status, 403);

    let api_cross_site_with_origin = http_request(
        addr,
        "GET",
        "/api/settings",
        &[
            (COOKIE.as_str(), cookie_pair),
            ("origin", &web_origin),
            ("sec-fetch-site", "cross-site"),
        ],
        None,
    )
    .await;
    assert_eq!(api_cross_site_with_origin.status, 403);

    let api_same_site_fetch = http_request(
        addr,
        "GET",
        "/api/settings",
        &[
            (COOKIE.as_str(), cookie_pair),
            ("sec-fetch-site", "same-site"),
        ],
        None,
    )
    .await;
    assert_eq!(api_same_site_fetch.status, 403);

    let api_same_origin_fetch = http_request(
        addr,
        "GET",
        "/api/settings",
        &[
            (COOKIE.as_str(), cookie_pair),
            ("sec-fetch-site", "same-origin"),
        ],
        None,
    )
    .await;
    assert_eq!(
        api_same_origin_fetch.status, 200,
        "{}",
        api_same_origin_fetch.body
    );
    assert_eq!(api_same_origin_fetch.header("etag"), Some("\"1\""));

    let api_cookie_ok = http_request(
        addr,
        "GET",
        "/api/settings",
        &[(COOKIE.as_str(), cookie_pair), ("origin", &web_origin)],
        None,
    )
    .await;
    assert_eq!(api_cookie_ok.status, 200, "{}", api_cookie_ok.body);
    assert_eq!(api_cookie_ok.header("etag"), Some("\"1\""));

    // Bearer User token also works on /api/settings (and is not gated by Sec-Fetch-Site).
    let api_bearer_ok = http_request(
        addr,
        "GET",
        "/api/settings",
        &[
            ("authorization", &format!("Bearer {}", user_token.as_str())),
            ("sec-fetch-site", "cross-site"),
        ],
        None,
    )
    .await;
    assert_eq!(api_bearer_ok.status, 200);

    // 7a. Static asset serving enforces O_NOFOLLOW (symlink refused) & CSP headers.
    let asset_ok = http_request(addr, "GET", "/", &[(COOKIE.as_str(), cookie_pair)], None).await;
    assert_eq!(asset_ok.status, 200);
    assert_eq!(asset_ok.body, "<html>plak</html>");
    assert!(asset_ok.header("content-security-policy").is_some());
    let font = http_request(
        addr,
        "GET",
        "/app.ttf",
        &[(COOKIE.as_str(), cookie_pair)],
        None,
    )
    .await;
    assert_eq!(font.header("content-type"), Some("font/ttf"));

    let asset_symlink = http_request(
        addr,
        "GET",
        "/escape.txt",
        &[(COOKIE.as_str(), cookie_pair)],
        None,
    )
    .await;
    assert_eq!(asset_symlink.status, 404);

    // 7b. POST /_host/backup over Unix admin socket creates atomic snapshot.
    let backup_resp = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/_host/backup",
        &[("content-type", "application/json")],
        Some(br#"{"label":"smoke"}"#),
    )
    .await
    .unwrap();
    assert_eq!(
        backup_resp.status,
        200,
        "{}",
        backup_resp.body_text().unwrap()
    );
    let backup: BackupReply = serde_json::from_slice(&backup_resp.body).unwrap();
    assert!(backup.databases_copied >= 1);
    assert!(backup.included_settings);
    assert!(PathBuf::from(&backup.path).join("home.sqlite3").exists());
    assert!(PathBuf::from(&backup.path).join("settings.json").exists());

    // 4. Token revocation IMMEDIATELY invalidates both bearer auth AND cookies!
    host.token_auth().revoke_token("alice").unwrap();

    let revoked_bearer = http_request(
        addr,
        "GET",
        "/api/settings",
        &[("authorization", &format!("Bearer {}", user_token.as_str()))],
        None,
    )
    .await;
    assert_eq!(revoked_bearer.status, 403);

    let revoked_cookie = http_request(
        addr,
        "GET",
        "/api/settings",
        &[(COOKIE.as_str(), cookie_pair), ("origin", &web_origin)],
        None,
    )
    .await;
    assert_eq!(revoked_cookie.status, 403);

    // Logout clears cookie.
    let logout = http_request(
        addr,
        "POST",
        "/auth/logout",
        &[("origin", &web_origin), ("sec-fetch-site", "same-origin")],
        None,
    )
    .await;
    assert_eq!(logout.status, 204);
    assert!(
        logout
            .header(SET_COOKIE.as_str())
            .unwrap()
            .contains("Max-Age=0")
    );

    host.drain(Duration::from_secs(5), false).await.unwrap();
}

/// Submits each of `tokens` on the sign-in page with `script` and answers
/// its requests from the host at `addr`, as a browser sends them. Returns
/// what the page showed after each and the last session cookie.
async fn submit_sign_in(addr: SocketAddr, script: &str, tokens: &[&str]) -> (Vec<String>, String) {
    const PAGE: &str = r#"
        const parts = { input: { value: "", focus() {} }, button: {}, p: { textContent: "" } };
        let submit;
        const form = { querySelector: name => parts[name], addEventListener: (_, run) => { submit = run; } };
        const document = { querySelector: () => form, adoptedStyleSheets: [] };
        class CSSStyleSheet { replaceSync() {} }
        let reloads = 0;
        const location = { reload() { reloads++; } };
        const fetch = (url, init) => tools.fetch({ url, ...init });
    "#;
    const SUBMIT: &str = r#"
        for (const token of input) {
            parts.input.value = token;
            await submit({ preventDefault() {} });
            text(reloads ? "reloaded" : parts.p.textContent);
            if (parts.input.value !== "") text("the page kept the token");
        }
    "#;
    let setup = JavaScriptSetup {
        tools: vec![JavaScriptTool {
            name: "fetch".to_owned(),
            tool: "fetch".to_owned(),
            kind: JavaScriptToolKind::Function,
            description: String::new(),
            input_schema: json!({}),
        }],
        input: json!(tokens),
        ..JavaScriptSetup::default()
    };
    let source = format!("{PAGE} {{ {script} }} {SUBMIT}");
    let mut cell =
        JavaScriptCell::start(&source, &setup, Settings::new(Limits::JAVASCRIPT)).unwrap();
    let origin = format!("http://{addr}");
    let mut cookie = String::new();
    loop {
        let status = cell.run();
        for request in cell.take_requests() {
            let CellRequest::Tool { call, input, .. } = request else {
                panic!("the page set a timer");
            };
            assert_eq!(input["url"], "/auth/login");
            let headers = [
                ("origin", origin.as_str()),
                ("sec-fetch-site", "same-origin"),
                (
                    "content-type",
                    input["headers"]["content-type"].as_str().unwrap(),
                ),
            ];
            let reply = http_request(
                addr,
                input["method"].as_str().unwrap(),
                input["url"].as_str().unwrap(),
                &headers,
                input["body"].as_str(),
            )
            .await;
            if let Some(set) = reply.header(SET_COOKIE.as_str()) {
                set.split(';').next().unwrap().clone_into(&mut cookie);
            }
            let answer = json!({"ok": reply.status == 200, "status": reply.status});
            cell.resolve(call, Ok(answer.into())).unwrap();
        }
        if let Status::Done(end) = status {
            assert_eq!(end.error, None);
            break;
        }
    }
    let shown = cell.take_output().into_iter().map(|item| match item {
        OutputItem::Text { text } => text,
        other => panic!("{other:?}"),
    });
    (shown.collect(), cookie)
}

#[tokio::test]
async fn a_signed_out_browser_gets_only_the_sign_in_page_until_a_device_token_opens_the_app() {
    const SCRIPT: &str = "/auth/sign-in.js";
    let (_dir, root) = private_tempdir();
    let assets_dir = root.join("assets");
    fs::create_dir_all(assets_dir.join("auth")).unwrap();
    fs::write(assets_dir.join("index.html"), "the app").unwrap();
    fs::write(assets_dir.join("app.js"), "app code").unwrap();
    fs::write(assets_dir.join("auth/sign-in.js"), "the app's own file").unwrap();
    let cfg = build_config(
        &root,
        free_loopback_addr(),
        Some(assets_dir),
        BTreeMap::new(),
    );
    let host = NativeHost::start(cfg).await.unwrap();
    let addr = host.listen_addr();
    let tokens = host.token_auth();
    let device = tokens
        .add_token("laptop", "alice@example.test", AuthRole::User, 1)
        .unwrap();
    let owner = tokens
        .add_token("ops", "ops@example.test", AuthRole::Owner, 1)
        .unwrap();
    let get = async |path: &str, headers: &[(&str, &str)]| {
        http_request(addr, "GET", path, headers, None).await
    };

    let page = get("/", &[]).await;
    assert_eq!(page.status, 200);
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(page.body.contains(&format!("<script src=\"{SCRIPT}\">")));
    let script = get(SCRIPT, &[]).await;
    assert_eq!(script.status, 200);
    assert_eq!(
        script.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_ne!(script.body, "the app's own file");
    for reply in [&page, &script] {
        for (name, value) in plakd_core::ingress::security_headers() {
            assert_eq!(reply.header(name), Some(value));
        }
        for fact in [
            host.home_id(),
            env!("CARGO_PKG_VERSION"),
            "alice",
            "the app",
        ] {
            assert!(!reply.body.contains(fact), "{fact}");
        }
    }
    let head = http_request(addr, "HEAD", "/", &[], None).await;
    assert_eq!((head.status, head.body.as_str()), (200, ""));

    let bearer = |token: &str| format!("Bearer {token}");
    let (wrong_bearer, owner_bearer) = (bearer("wrong"), bearer(owner.as_str()));
    for (path, headers) in [
        ("/index.html", &[][..]),
        ("/app.js", &[]),
        ("/auth/", &[]),
        ("/api/settings", &[]),
        ("/admin/settings", &[]),
        (SCRIPT, &[("service-worker", "script")]),
        ("/", &[("origin", "https://evil.example")]),
        ("/", &[("authorization", &wrong_bearer)]),
        ("/", &[("authorization", &owner_bearer)]),
    ] {
        let refused = get(path, headers).await;
        assert_eq!((refused.status, refused.body.as_str()), (403, ""), "{path}");
    }

    let typed = ["wrong", owner.as_str(), &format!(" {}\n", device.as_str())];
    let (shown, cookie) = submit_sign_in(addr, &script.body, &typed).await;
    assert_eq!(
        shown,
        [
            "That token is not valid.",
            "That token cannot sign in. Use a device token.",
            "reloaded"
        ]
    );
    let signed_in = [(COOKIE.as_str(), cookie.as_str())];
    assert_eq!(get("/", &signed_in).await.body, "the app");
    assert_eq!(get(SCRIPT, &signed_in).await.body, "the app's own file");

    tokens.revoke_token("laptop").unwrap();
    assert_eq!(get("/", &signed_in).await.body, page.body);
    assert_eq!(get("/app.js", &signed_in).await.status, 403);
    host.drain(Duration::from_secs(5), false).await.unwrap();
}

#[tokio::test]
async fn wire_v14_end_to_end_session_creation_1012_drain_and_recovery() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let web_origin = format!("http://{listen}");

    let _init = init_host_dir(&InitHostOptions {
        config_dir: root.join("config"),
        state_dir: root.join("state"),
        admin_socket: None,
        listen: listen.to_string(),
        web_origin: web_origin.clone(),
        generate_relay_token: true,
        overwrite_config: false,
    })
    .unwrap();
    let runner_priv = generate_key().unwrap();
    let runner_key = private_key(&runner_priv).unwrap();
    let runner_pub = printed_public_key(&runner_key);
    let mut runners = BTreeMap::new();
    runners.insert(
        "devbox".to_owned(),
        RunnerEntry {
            machine_id: "machine-devbox-1".to_owned(),
            relay: format!("wss://{listen}/v1/default/devbox/placeholder"),
            runner_key: runner_pub,
            runner_id: "runner-devbox-1".to_owned(),
            os: Some("linux".to_owned()),
        },
    );
    let cfg = build_config(&root, listen, None, runners);
    let host = NativeHost::start_with_options(
        cfg.clone(),
        HostStartOptions {
            test_hooks: true,
            ..HostStartOptions::default()
        },
    )
    .await
    .unwrap();
    let addr = host.listen_addr();
    let original_home_id = host.home_id().to_owned();

    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();

    // Install settings admitting alice@example.test.
    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(sample_settings_json(&["alice@example.test"]).as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204);

    // Stage a preview runner pin so NewSession has a pinned runner without needing a live runner.
    let pin_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/test/runner-pins/devbox",
        &[("content-type", "application/json")],
        Some(
            json!({
                "machine": "machine-devbox-1",
                "runner_key": "runner-pub-test",
                "host_key": "host-pub-test"
            })
            .to_string()
            .as_bytes(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(pin_resp.status, 204, "{}", pin_resp.body_text().unwrap());

    // 3. Connect Wire Protocol 14 WebSocket on /wire.
    let mut ws = dial_wire_ws(
        addr,
        &web_origin,
        ("authorization", &format!("Bearer {}", user_token.as_str())),
    )
    .await;

    // 3a. Handshake: send Hello -> receive Welcome.
    let hello = serde_json::to_string(&ClientFrame::Hello(Hello {
        proto: WIRE_VERSION,
        binary_id: "test-client".to_owned(),
        caps: Vec::new(),
    }))
    .unwrap();
    ws.send(Message::Text(hello.clone().into())).await.unwrap();
    let welcome_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Text(welcome_text) = welcome_msg else {
        panic!("expected Welcome text frame, got {welcome_msg:?}");
    };
    let HostFrame::Welcome(welcome) = serde_json::from_str(&welcome_text).unwrap() else {
        panic!("expected Welcome frame, got {welcome_text}");
    };
    assert_eq!(welcome.proto, WIRE_VERSION);

    // Confirm active_ws_sockets == 1 in /_host/status.
    let status_resp = unix_admin_request(host.admin_socket(), "GET", "/_host/status", &[], None)
        .await
        .unwrap();
    let status: HostStatus = serde_json::from_slice(&status_resp.body).unwrap();
    assert_eq!(status.active_ws_sockets, 1);

    // 3b. SessionOptions request.
    let options_req = serde_json::to_string(&ClientFrame::Request {
        id: 1,
        op: Op::SessionOptions { workspace: None },
    })
    .unwrap();
    ws.send(Message::Text(options_req.into())).await.unwrap();
    let opts_text = match tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Text(t) => t,
        other => panic!("expected text frame, got {other:?}"),
    };
    let opts_val: Value = serde_json::from_str(&opts_text).unwrap();
    assert_eq!(opts_val["frame"], "response");
    assert_eq!(opts_val["id"], 1);
    assert_eq!(opts_val["outcome"]["ok"]["answer"], "options");
    assert!(opts_val["outcome"]["ok"]["options"]["runners"].is_array());

    // 3c. Subscribe to directory updates (WatchSessions).
    let watch_req = serde_json::to_string(&ClientFrame::Request {
        id: 2,
        op: Op::WatchSessions {
            include_archived: false,
        },
    })
    .unwrap();
    ws.send(Message::Text(watch_req.into())).await.unwrap();
    // Consume WatchSessions response and initial empty directory snapshot.
    let mut got_watch_response = false;
    for _ in 0..4 {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Text(text) = msg else { continue };
        let frame: HostFrame = serde_json::from_str(&text).unwrap();
        if matches!(
            frame,
            HostFrame::Response {
                id: 2,
                outcome: wire::Outcome::Ok(wire::Answer::Watching { .. })
            }
        ) {
            got_watch_response = true;
            break;
        }
    }
    assert!(got_watch_response);

    // 3d. Create a new session via Wire v14 NewSession (flows Home -> Tree -> Line -> Tree -> Home -> WS directory!).
    let req_uuid = uuid::Uuid::new_v4().to_string();
    let new_req = serde_json::to_string(&ClientFrame::Request {
        id: 3,
        op: Op::NewSession {
            runner: RunnerLabel {
                name: "devbox".to_owned(),
                runner_id: "machine-devbox-1".to_owned(),
            },
            workspace: "/tmp/workspace-demo".to_owned(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            request_id: req_uuid,
            accounts: Vec::new(),
        },
    })
    .unwrap();
    ws.send(Message::Text(new_req.into())).await.unwrap();

    let mut created_session_id: Option<String> = None;
    let mut saw_directory_update = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline
        && (created_session_id.is_none() || !saw_directory_update)
    {
        let next = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
        let Ok(Some(Ok(Message::Text(text)))) = next else {
            break;
        };
        let val: Value = serde_json::from_str(&text).unwrap();
        match val["frame"].as_str() {
            Some("response") if val["id"] == 3 => {
                if let Some(session) = val["outcome"]["ok"]["session"].as_str() {
                    assert_eq!(val["outcome"]["ok"]["answer"], "created");
                    created_session_id = Some(session.to_owned());
                } else {
                    panic!("unexpected NewSession response: {text}");
                }
            }
            Some("directory") if text.contains("/tmp/workspace-demo") => {
                saw_directory_update = true;
            }
            _ => {}
        }
    }
    let session_id = created_session_id.expect("expected SessionCreated response");
    assert!(
        saw_directory_update,
        "expected live directory update over /wire"
    );

    // Wait up to 3s for Tree -> Line creation alarm to settle so Line store is persisted too.
    let persisted_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let has_line =
            fs::read_dir(cfg.state_dir.join("lines")).is_ok_and(|mut it| it.next().is_some());
        if has_line || tokio::time::Instant::now() >= persisted_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        fs::read_dir(cfg.state_dir.join("trees"))
            .unwrap()
            .next()
            .is_some(),
        "expected persisted Tree SQLite store"
    );
    assert!(
        fs::read_dir(cfg.state_dir.join("lines"))
            .unwrap()
            .next()
            .is_some(),
        "expected persisted Line SQLite store created via Tree -> Line alarm"
    );

    // 5a. Graceful drain via POST /_host/drain ack + NativeHost::drain -> 1012 CloseFrame!
    let drain_ack_resp = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/_host/drain",
        &[("content-type", "application/json")],
        Some(br#"{"timeout_ms":3000,"cut":false}"#),
    )
    .await
    .unwrap();
    assert_eq!(drain_ack_resp.status, 200);
    let drain_ack: DrainReply = serde_json::from_slice(&drain_ack_resp.body).unwrap();
    assert_eq!(drain_ack.status, "draining");

    // Drive drain directly (in production `run_until_shutdown` listens to drain_rx).
    let drain_task = tokio::spawn(async move { host.drain(Duration::from_secs(3), false).await });

    let mut close_code: Option<CloseCode> = None;
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < close_deadline {
        match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(frame))))) => {
                close_code = Some(frame.code);
                break;
            }
            Ok(Some(Ok(_))) => {}
            _ => break,
        }
    }
    assert_eq!(
        close_code,
        Some(CloseCode::Restart),
        "expected 1012 Service Restart"
    );
    drain_task.await.unwrap().unwrap();

    // 5b. WAL checkpointed (0 bytes or absent), both sockets removed, host.lock released!
    let home_wal = cfg.state_dir.join("home.sqlite3-wal");
    if home_wal.exists() {
        assert_eq!(fs::metadata(&home_wal).unwrap().len(), 0);
    }
    assert!(!cfg.admin_socket.exists());
    assert!(!cfg.token_socket().exists());
    let lock = HostLock::acquire(&cfg.state_dir).unwrap();
    drop(lock);

    // 5c. Fresh NativeHost::start on the same state_dir recovers settings & sessions!
    let listen2 = free_loopback_addr();
    let web_origin2 = format!("http://{listen2}");
    let mut cfg2 = cfg.clone();
    cfg2.listen = listen2;
    cfg2.web_origin = WebOrigin::parse(&web_origin2).unwrap();

    let host2 = NativeHost::start(cfg2).await.unwrap();
    assert_eq!(host2.home_id(), original_home_id);

    let settings2 = unix_admin_request(host2.admin_socket(), "GET", "/admin/settings", &[], None)
        .await
        .unwrap();
    assert_eq!(settings2.status, 200);
    assert_eq!(settings2.header("etag"), Some("\"1\""));

    let mut ws2 = dial_wire_ws(
        host2.listen_addr(),
        &web_origin2,
        ("authorization", &format!("Bearer {}", user_token.as_str())),
    )
    .await;
    ws2.send(Message::Text(hello.into())).await.unwrap();
    let _welcome2 = ws2.next().await.unwrap().unwrap();

    let list_req = serde_json::to_string(&ClientFrame::Request {
        id: 1,
        op: Op::ListSessions {
            workspace: None,
            runner: None,
            include_archived: false,
        },
    })
    .unwrap();
    ws2.send(Message::Text(list_req.into())).await.unwrap();
    let list_msg = tokio::time::timeout(Duration::from_secs(5), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Text(list_text) = list_msg else {
        panic!("expected ListSessions response");
    };
    assert!(
        list_text.contains(&session_id),
        "recovered host should list persisted session {session_id}: {list_text}"
    );

    host2.drain(Duration::from_secs(3), true).await.unwrap();
}

async fn try_read_runner_frame(stream: &mut (impl AsyncRead + Unpin)) -> Option<Vec<u8>> {
    let mut len_buf = [0_u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = usize::try_from(u32::from_be_bytes(len_buf)).ok()?;
    let mut body = vec![0_u8; len];
    stream.read_exact(&mut body).await.ok()?;
    Some(body)
}

async fn dial_runner_ws(
    addr: SocketAddr,
    ws_url: &str,
    relay_token: &str,
    extra_headers: &[(&'static str, String)],
) -> (WebSocketStream<TcpStream>, http::Response<Option<Vec<u8>>>) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let _ = tcp.set_nodelay(true);
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut().insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {relay_token}")).unwrap(),
    );
    req.headers_mut()
        .insert("plak-runner-role", HeaderValue::from_static("runner"));
    for (k, v) in extra_headers {
        req.headers_mut().insert(
            http::header::HeaderName::from_static(k),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    tokio_tungstenite::client_async_with_config(req, tcp, Some(RunnerLink::websocket_config()))
        .await
        .unwrap()
}

async fn bridge_runner_channel_ws(
    mut ws: WebSocketStream<TcpStream>,
) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
    let ready = ws.next().await.unwrap().unwrap();
    assert_eq!(ready, Message::Text("edge-ready-v1".into()));
    let (local, wire) = tokio::io::duplex(2 * CHUNK_BYTES);
    let task = tokio::spawn(async move {
        let (mut sink, mut source) = ws.split();
        let (mut from_app, mut to_app) = tokio::io::split(wire);
        let (ev_tx, mut ev_rx) = mpsc::channel::<Result<String, ()>>(RELAY_WINDOW * 2);
        let recv_task = async {
            while let Some(Ok(msg)) = source.next().await {
                match msg {
                    Message::Binary(bytes) if bytes.len() > RECEIPT_BYTES => {
                        let (receipt, payload) = bytes.split_at(RECEIPT_BYTES);
                        let receipt = std::str::from_utf8(receipt).unwrap().to_owned();
                        if to_app.write_all(payload).await.is_err() {
                            break;
                        }
                        if ev_tx.send(Ok(receipt)).await.is_err() {
                            break;
                        }
                    }
                    Message::Text(text) if text == "edge-credit-v1" => {
                        if ev_tx.send(Err(())).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };
        let send_task = async {
            let mut outstanding = 0_usize;
            let mut buf = vec![0_u8; CHUNK_BYTES];
            loop {
                let msg = tokio::select! {
                    ev = ev_rx.recv() => match ev {
                        Some(Ok(receipt)) => Message::Text(format!("edge-read-v1:{receipt}").into()),
                        Some(Err(())) if outstanding > 0 => {
                            outstanding -= 1;
                            continue;
                        }
                        _ => break,
                    },
                    read = from_app.read(&mut buf), if outstanding < RELAY_WINDOW => {
                        let Ok(n) = read else { break };
                        if n == 0 { break; }
                        outstanding += 1;
                        Message::Binary(buf[..n].to_vec().into())
                    }
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            () = recv_task => {}
            () = send_task => {}
        }
    });
    (local, task)
}

#[tokio::test]
async fn runner_link_on_main_tcp_pairs_and_reports_online_presence_to_home() {
    let (_dir, root) = private_tempdir();
    let listen1 = free_loopback_addr();

    // Initialize host directory with 0600 edge key & relay token via ops::init_host_dir.
    let init = init_host_dir(&InitHostOptions {
        state_dir: root.join("state"),
        config_dir: root.join("config"),
        listen: listen1.to_string(),
        web_origin: format!("http://{listen1}"),
        admin_socket: None,
        generate_relay_token: true,
        overwrite_config: false,
    })
    .unwrap();
    let host_pub_bytes = public_key(&init.runner_edge_public_key).unwrap();
    let relay_token = fs::read_to_string(init.runner_relay_token_path.as_ref().unwrap())
        .unwrap()
        .trim()
        .to_owned();

    // First boot creates Home and reveals its stable home_id.
    let initial_cfg = HostConfig::load(&init.config_path).unwrap();
    let first_host = NativeHost::start(initial_cfg).await.unwrap();
    let home_id = first_host.home_id().to_owned();
    first_host
        .drain(Duration::from_secs(2), true)
        .await
        .unwrap();

    // Prepare runner Ed25519 keypair & runner config entry pointing to main TCP listener.
    let runner_priv = generate_key().unwrap();
    let runner_key = private_key(&runner_priv).unwrap();
    let runner_pub = printed_public_key(&runner_key);
    let machine_id = "native-runner-machine-42";
    let runner_id = "native-runner-42";
    let machine_hex = sha256_hex(machine_id.as_bytes());

    let listen2 = free_loopback_addr();
    let path = format!("/v1/local/{machine_hex}/{home_id}");
    let relay_wss = format!("wss://{listen2}{path}");
    let relay_ws = format!("ws://{listen2}{path}");

    let mut runners = BTreeMap::new();
    runners.insert(
        "devbox".to_owned(),
        RunnerEntry {
            relay: relay_wss.clone(),
            runner_key: runner_pub.clone(),
            runner_id: runner_id.to_owned(),
            machine_id: machine_id.to_owned(),
            os: Some("linux".to_owned()),
        },
    );
    let cfg = build_config(&root, listen2, None, runners);
    let host = NativeHost::start(cfg).await.unwrap();
    let addr = host.listen_addr();

    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();
    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(sample_settings_json(&["alice@example.test"]).as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204);

    // Connect runner primary leg on the MAIN TCP listener `/v1/...`!
    let (mut primary_ws, resp) = dial_runner_ws(
        addr,
        &relay_ws,
        &relay_token,
        &[("plak-runner-channels", "4".to_owned())],
    )
    .await;
    assert_eq!(
        resp.headers()
            .get("plak-runner-load")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    // Background runner task handles `edge-open-v2:<channel>` -> real RFC 7250 Ed25519 TLS 1.3 carrier
    // + Hello/Bind/Lines exchange for `prove_pairing`.
    let version = VersionTriple::current(env!("CARGO_PKG_VERSION"), "native");
    let runner_ws_url = relay_ws.clone();
    let runner_alpn_url = relay_wss.clone();
    let runner_token = relay_token.clone();
    let runner_task = tokio::spawn(async move {
        while let Some(Ok(Message::Text(text))) = primary_ws.next().await {
            if let Some(channel_id) = text.strip_prefix("edge-open-v2:") {
                let ch_id = channel_id.to_owned();
                let ws_url = runner_ws_url.clone();
                let alpn_url = runner_alpn_url.clone();
                let tok = runner_token.clone();
                let rk = std::sync::Arc::clone(&runner_key);
                let hp = host_pub_bytes.clone();
                let ver = version.clone();
                tokio::spawn(async move {
                    let (ch_ws, _) =
                        dial_runner_ws(addr, &ws_url, &tok, &[("plak-runner-channel", ch_id)])
                            .await;
                    let (wire, bridge_task) = bridge_runner_channel_ws(ch_ws).await;
                    let mut tls = plakd_runner::edge::runner_carrier(wire, &alpn_url, rk, hp)
                        .await
                        .unwrap();
                    let intent = tls.read_u8().await.unwrap();
                    assert_eq!(intent, 1);
                    let hello = RunnerFrame::Hello(RunnerHello {
                        version: ver,
                        binary_id: None,
                        runner_id: runner_id.to_owned(),
                        instance: "runner-inst-1".to_owned(),
                        boot_id: "boot-1".to_owned(),
                        machine_id: Some(machine_id.to_owned()),
                        descriptor: json!({}),
                        capabilities: Vec::new(),
                        path: None,
                        home: None,
                        job_bound: 4,
                    });
                    tls.write_all(&frame::encode(&hello).unwrap())
                        .await
                        .unwrap();
                    tls.flush().await.unwrap();
                    let bind_bytes = try_read_runner_frame(&mut tls).await.unwrap();
                    let RunnerHostFrame::Bind(_) = frame::decode(&bind_bytes).unwrap() else {
                        panic!("expected HostFrame::Bind");
                    };
                    let lines_req_bytes = try_read_runner_frame(&mut tls).await.unwrap();
                    let RunnerHostFrame::Lines { request_id } =
                        frame::decode(&lines_req_bytes).unwrap()
                    else {
                        panic!("expected HostFrame::Lines");
                    };
                    let reply = RunnerFrame::Lines {
                        request_id,
                        lines: Vec::new(),
                    };
                    tls.write_all(&frame::encode(&reply).unwrap())
                        .await
                        .unwrap();
                    tls.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    bridge_task.abort();
                });
            }
        }
    });

    // Pair the runner via Unix admin socket POST /admin/runners/devbox/pair!
    let pair_resp = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/admin/runners/devbox/pair",
        &[("content-type", "application/json")],
        Some(
            json!({
                "relay": relay_wss,
                "runner_key": runner_pub,
            })
            .to_string()
            .as_bytes(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(pair_resp.status, 200, "{}", pair_resp.body_text().unwrap());
    let paired: Value = serde_json::from_slice(&pair_resp.body).unwrap();
    assert_eq!(paired["runner_id"], runner_id);
    assert_eq!(paired["pin"]["machine"], machine_id);

    // Query GET /api/runners/status as alice -> HomeActor reports devbox online with cap = 4!
    let runners_resp = http_request(
        addr,
        "GET",
        "/api/runners/status",
        &[("authorization", &format!("Bearer {}", user_token.as_str()))],
        None,
    )
    .await;
    assert_eq!(runners_resp.status, 200, "{}", runners_resp.body);
    let runners_json: Value = serde_json::from_str(&runners_resp.body).unwrap();
    let list = runners_json["runners"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "devbox");
    assert_eq!(list[0]["runner_id"], machine_id);
    assert_eq!(list[0]["online"], true);
    assert_eq!(list[0]["channel_cap"], 4);

    runner_task.abort();
    host.drain(Duration::from_secs(3), true).await.unwrap();
}

#[tokio::test]
async fn pre_migration_backup_runs_before_home_admission_on_older_revision() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let cfg = build_config(&root, listen, None, BTreeMap::new());
    fs::create_dir_all(&cfg.state_dir).unwrap();
    fs::set_permissions(&cfg.state_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // Plant an older-revision (rev 5) home.sqlite3 so NativeHost::start triggers
    // automatic pre-migration backup into <state_dir>/backups/ BEFORE HomeActor::admit!
    let home_db = cfg.state_dir.join("home.sqlite3");
    {
        let conn = rusqlite::Connection::open(&home_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE cloud_admission(
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                app TEXT NOT NULL,
                schema_revision BLOB NOT NULL,
                generation BLOB NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cloud_admission VALUES(1, 'home', ?1, ?2)",
            rusqlite::params![
                5_u64.to_be_bytes().as_slice(),
                1_u64.to_be_bytes().as_slice()
            ],
        )
        .unwrap();
    }
    fs::set_permissions(&home_db, fs::Permissions::from_mode(0o600)).unwrap();

    // Rev 5 is below the rev-6 cut, so HomeActor::admit refuses it — AFTER
    // the pre-migration backup snapshot was atomically captured!
    let start_err = NativeHost::start(cfg.clone()).await;
    assert!(start_err.is_err());

    let backups_dir = cfg.state_dir.join("backups");
    let entries: Vec<String> = fs::read_dir(&backups_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_str().unwrap().to_owned())
        .collect();
    assert!(
        entries
            .iter()
            .any(|name| name.ends_with("-pre-migrate-r5-to-r7")),
        "expected pre-migrate-r5-to-r7 backup in {entries:?}"
    );
}

#[tokio::test]
async fn slowloris_header_body_timeouts_and_drain_validation() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let cfg = build_config(&root, listen, None, BTreeMap::new());
    let host = NativeHost::start_with_options(
        cfg,
        HostStartOptions {
            max_tcp_connections: 4,
            header_read_timeout: Duration::from_millis(200),
            body_read_timeout: Duration::from_millis(200),
            ..HostStartOptions::default()
        },
    )
    .await
    .unwrap();
    let addr = host.listen_addr();

    // 1. Slowloris partial HTTP header must be closed promptly by Hyper's TokioTimer.
    let mut slow_hdr = TcpStream::connect(addr).await.unwrap();
    slow_hdr
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    let mut buf = [0_u8; 256];
    let hdr_read = tokio::time::timeout(Duration::from_secs(2), slow_hdr.read(&mut buf))
        .await
        .expect("server must close slowloris header connection before 2s");
    // Either clean EOF (0) or 408/close error; must not hang.
    if let Ok(n) = hdr_read
        && n > 0
    {
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(
            text.contains("408") || text.contains("400"),
            "unexpected reply: {text}"
        );
    }

    // 2. Stalled HTTP POST body must time out cleanly and return 400.
    let mut slow_body = TcpStream::connect(addr).await.unwrap();
    let web_origin = format!("http://{listen}");
    let partial_post = format!(
        "POST /auth/login HTTP/1.1\r\n\
         Host: {listen}\r\n\
         Origin: {web_origin}\r\n\
         Sec-Fetch-Site: same-origin\r\n\
         Content-Type: application/json\r\n\
         Content-Length: 100\r\n\
         Connection: close\r\n\r\n\
         {{\"to"
    );
    slow_body.write_all(partial_post.as_bytes()).await.unwrap();
    let mut resp_bytes = Vec::new();
    let body_read = tokio::time::timeout(
        Duration::from_secs(2),
        slow_body.read_to_end(&mut resp_bytes),
    )
    .await
    .expect("server must abort stalled POST body before 2s");
    assert!(body_read.is_ok());
    let resp_text = String::from_utf8_lossy(&resp_bytes);
    assert!(
        resp_text.starts_with("HTTP/1.1 400"),
        "expected 400 on timed-out login body, got: {resp_text}"
    );

    // 3. POST /_host/drain rejects invalid UTF-8 body with 400 and clamps huge timeout_ms cleanly.
    let bad_utf8 = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/_host/drain",
        &[("content-type", "application/json")],
        Some(&[0xff, 0xfe, 0xfd]),
    )
    .await
    .unwrap();
    assert_eq!(bad_utf8.status, 400);

    // Fill the 4-slot drain_tx queue with clamped requests, then verify 5th returns 503.
    for _ in 0..4 {
        let ok = unix_admin_request(
            host.admin_socket(),
            "POST",
            "/_host/drain",
            &[("content-type", "application/json")],
            Some(br#"{"timeout_ms":18446744073709551615,"cut":true}"#),
        )
        .await
        .unwrap();
        assert_eq!(ok.status, 200);
        let reply: DrainReply = serde_json::from_slice(&ok.body).unwrap();
        assert!(reply.timeout_ms <= 3_600_000);
    }
    let full = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/_host/drain",
        &[("content-type", "application/json")],
        Some(br#"{"timeout_ms":1000,"cut":true}"#),
    )
    .await
    .unwrap();
    assert_eq!(full.status, 503);

    // Also confirm NativeHost::drain does not panic on Duration::MAX timeout!
    host.drain(Duration::MAX, true).await.unwrap();
}

#[tokio::test]
async fn live_zero_restart_dynamic_runner_hot_reload_and_static_precedence() {
    use plakd_native::runners::{
        RunnerListReply, RunnerRemoveReply, RunnerSource, RunnerStoreError,
    };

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
    let host_pub_bytes = public_key(&init.runner_edge_public_key).unwrap();
    let relay_token = fs::read_to_string(init.runner_relay_token_path.as_ref().unwrap())
        .unwrap()
        .trim()
        .to_owned();

    // Seed a static runner in host.toml, then mark host.toml read-only (0444)
    // to exercise NixOS /nix/store read-only config compatibility.
    let static_priv = generate_key().unwrap();
    let static_pub = printed_public_key(&private_key(&static_priv).unwrap());
    let static_machine = "static-machine-1";
    let static_fp = sha256_hex(static_machine.as_bytes());
    let seed_home_id = "12345678-1234-4000-8000-123456789abc";
    let host_toml = format!(
        "{}\n[runners.staticbox]\nrelay = \"ws://{listen}/v1/local/{static_fp}/{seed_home_id}\"\nrunner_key = \"{static_pub}\"\nrunner_id = \"runner-static-1\"\nmachine_id = \"{static_machine}\"\nos = \"linux\"\n",
        fs::read_to_string(&init.config_path).unwrap()
    );
    fs::write(&init.config_path, &host_toml).unwrap();
    fs::set_permissions(&init.config_path, fs::Permissions::from_mode(0o444)).unwrap();

    // Load read-only host.toml and start NativeHost once without restarts.
    let cfg = HostConfig::load(&init.config_path).unwrap();
    let host = NativeHost::start(cfg.clone()).await.unwrap();
    let addr = host.listen_addr();
    let home_id = host.home_id().to_owned();

    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();
    let owner_token = host
        .token_auth()
        .add_token("ops", "ops@example.test", AuthRole::Owner, 1_700_000_001)
        .unwrap();
    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(sample_settings_json(&["alice@example.test"]).as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204);

    // Initially, /_host/runners lists only the static runner.
    let initial_list: RunnerListReply = serde_json::from_slice(
        &unix_admin_request(host.admin_socket(), "GET", "/_host/runners", &[], None)
            .await
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(initial_list.runners.len(), 1);
    assert_eq!(initial_list.runners[0].name, "staticbox");
    assert_eq!(initial_list.runners[0].source, RunnerSource::Static);

    // Connect a new dynamic runner primary leg (`dynbox`) while the host is running.
    let dyn_priv = generate_key().unwrap();
    let dyn_key = private_key(&dyn_priv).unwrap();
    let dyn_pub = printed_public_key(&dyn_key);
    let dyn_machine = "dynamic-machine-99";
    let dyn_runner_id = "dynamic-runner-99";
    let dyn_fp = sha256_hex(dyn_machine.as_bytes());
    let dyn_path = format!("/v1/local/{dyn_fp}/{home_id}");
    let dyn_relay_ws = format!("ws://{addr}{dyn_path}");

    let (mut primary_ws, _) = dial_runner_ws(
        addr,
        &dyn_relay_ws,
        &relay_token,
        &[("plak-runner-channels", "4".to_owned())],
    )
    .await;

    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
    let version = VersionTriple::current(env!("CARGO_PKG_VERSION"), "native");
    let ws_url = dyn_relay_ws.clone();
    let tok = relay_token.clone();
    let runner_task = tokio::spawn(async move {
        while let Some(msg) = primary_ws.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    if let Some(channel_id) = text.strip_prefix("edge-open-v2:") {
                        let ch_id = channel_id.to_owned();
                        let ws_url = ws_url.clone();
                        let tok = tok.clone();
                        let rk = std::sync::Arc::clone(&dyn_key);
                        let hp = host_pub_bytes.clone();
                        let ver = version.clone();
                        tokio::spawn(async move {
                            let (ch_ws, _) = dial_runner_ws(
                                addr,
                                &ws_url,
                                &tok,
                                &[("plak-runner-channel", ch_id)],
                            )
                            .await;
                            let (wire, bridge_task) = bridge_runner_channel_ws(ch_ws).await;
                            let mut tls = plakd_runner::edge::runner_carrier(wire, &ws_url, rk, hp)
                                .await
                                .unwrap();
                            let intent = tls.read_u8().await.unwrap();
                            assert_eq!(intent, 1);
                            let hello = RunnerFrame::Hello(RunnerHello {
                                version: ver,
                                binary_id: None,
                                runner_id: dyn_runner_id.to_owned(),
                                instance: "dyn-inst-1".to_owned(),
                                boot_id: "dyn-boot-1".to_owned(),
                                machine_id: Some(dyn_machine.to_owned()),
                                descriptor: json!({}),
                                capabilities: Vec::new(),
                                path: None,
                                home: None,
                                job_bound: 4,
                            });
                            tls.write_all(&frame::encode(&hello).unwrap())
                                .await
                                .unwrap();
                            tls.flush().await.unwrap();
                            let bind_bytes = try_read_runner_frame(&mut tls).await.unwrap();
                            let RunnerHostFrame::Bind(_) = frame::decode(&bind_bytes).unwrap()
                            else {
                                panic!("expected HostFrame::Bind");
                            };
                            let req_bytes = try_read_runner_frame(&mut tls).await.unwrap();
                            let RunnerHostFrame::Lines { request_id } =
                                frame::decode(&req_bytes).unwrap()
                            else {
                                panic!("expected HostFrame::Lines");
                            };
                            let reply = RunnerFrame::Lines {
                                request_id,
                                lines: Vec::new(),
                            };
                            tls.write_all(&frame::encode(&reply).unwrap())
                                .await
                                .unwrap();
                            tls.flush().await.unwrap();
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            bridge_task.abort();
                        });
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
        let _ = closed_tx.send(());
    });

    // Remote TCP /admin/runners/tcpbox/pair does not create or mutate runners.toml.
    let tcp_pair = http_request(
        addr,
        "POST",
        "/admin/runners/tcpbox/pair",
        &[
            ("authorization", &format!("Bearer {}", owner_token.as_str())),
            ("content-type", "application/json"),
        ],
        Some(
            &json!({
                "relay": dyn_relay_ws,
                "runner_key": dyn_pub,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(tcp_pair.status, 200, "{}", tcp_pair.body);
    assert!(
        !cfg.runners_file.exists(),
        "remote TCP pair must NEVER mutate runners.toml"
    );
    // Unpair tcpbox pin so dynbox can cleanly bind the same machine_id.
    let unpair_tcp = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/admin/runners/tcpbox/unpair",
        &[],
        None,
    )
    .await
    .unwrap();
    assert_eq!(unpair_tcp.status, 204);

    // Pair `dynbox` via peer-UID-verified local Unix admin.sock.
    let pair_resp = unix_admin_request(
        host.admin_socket(),
        "POST",
        "/admin/runners/dynbox/pair",
        &[("content-type", "application/json")],
        Some(
            json!({
                "relay": dyn_relay_ws,
                "runner_key": dyn_pub,
                "os": "linux",
            })
            .to_string()
            .as_bytes(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(pair_resp.status, 200, "{}", pair_resp.body_text().unwrap());

    // runners.toml exists at 0600 while host.toml remains read-only 0444.
    assert_eq!(
        fs::symlink_metadata(&cfg.runners_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(&init.config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );

    // Without restarting, GET /api/runners/status reports dynbox online: true.
    let status_resp = http_request(
        addr,
        "GET",
        "/api/runners/status",
        &[("authorization", &format!("Bearer {}", user_token.as_str()))],
        None,
    )
    .await;
    assert_eq!(status_resp.status, 200, "{}", status_resp.body);
    let status_json: Value = serde_json::from_str(&status_resp.body).unwrap();
    let list = status_json["runners"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "dynbox");
    assert_eq!(list[0]["online"], true);
    assert_eq!(list[0]["channel_cap"], 4);

    // Without restarting, Home, Tree, and Line actors accept a session on `dynbox`.
    let mut ws = dial_wire_ws(
        addr,
        &web_origin,
        ("authorization", &format!("Bearer {}", user_token.as_str())),
    )
    .await;
    let hello = serde_json::to_string(&ClientFrame::Hello(Hello {
        proto: WIRE_VERSION,
        binary_id: "hot-reload-test".to_owned(),
        caps: Vec::new(),
    }))
    .unwrap();
    ws.send(Message::Text(hello.into())).await.unwrap();
    let _welcome = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let new_req = serde_json::to_string(&ClientFrame::Request {
        id: 1,
        op: Op::NewSession {
            runner: RunnerLabel {
                name: "dynbox".to_owned(),
                runner_id: dyn_machine.to_owned(),
            },
            workspace: "/tmp/hot-reload-ws".to_owned(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            request_id: uuid::Uuid::new_v4().to_string(),
            accounts: Vec::new(),
        },
    })
    .unwrap();
    ws.send(Message::Text(new_req.into())).await.unwrap();
    let created_text = match tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Text(t) => t,
        other => panic!("expected NewSession response, got {other:?}"),
    };
    let created_val: Value = serde_json::from_str(&created_text).unwrap();
    assert_eq!(
        created_val["outcome"]["ok"]["answer"], "created",
        "{created_text}"
    );
    let session_id = created_val["outcome"]["ok"]["session"]
        .as_str()
        .unwrap()
        .to_owned();

    // Confirm Tree/Line shared LiveRunners exposes `dynbox`'s OS and route.
    assert_eq!(
        host.live_runners().runner_config().os("dynbox").as_deref(),
        Some("linux")
    );

    // Delete the session cleanly before removing the runner.
    let del_req = serde_json::to_string(&ClientFrame::Request {
        id: 2,
        op: Op::DeleteSession {
            session: session_id,
            abandon_children: false,
            abandon_jobs: false,
        },
    })
    .unwrap();
    ws.send(Message::Text(del_req.into())).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
    drop(ws);

    // Static precedence: attempting to modify or remove `staticbox` is refused.
    assert!(matches!(
        host.live_runners().remove_dynamic("staticbox"),
        Err(RunnerStoreError::StaticRunner(name)) if name == "staticbox"
    ));
    let rm_static = unix_admin_request(
        host.admin_socket(),
        "DELETE",
        "/_host/runners/staticbox",
        &[],
        None,
    )
    .await
    .unwrap();
    assert_eq!(rm_static.status, 409);
    assert!(rm_static.body_text().unwrap().contains("host.toml"));

    // Remove `dynbox` live via DELETE /_host/runners/dynbox without restarting.
    let rm_dyn = unix_admin_request(
        host.admin_socket(),
        "DELETE",
        "/_host/runners/dynbox",
        &[],
        None,
    )
    .await
    .unwrap();
    assert_eq!(rm_dyn.status, 200, "{}", rm_dyn.body_text().unwrap());
    let rm_reply: RunnerRemoveReply = serde_json::from_slice(&rm_dyn.body).unwrap();
    assert!(rm_reply.removed);
    assert!(rm_reply.disconnected);

    // Active runner primary leg closes immediately after runner removal.
    tokio::time::timeout(Duration::from_secs(3), closed_rx)
        .await
        .expect("runner primary leg must close immediately after runner rm")
        .unwrap();

    // Without restarting, dynbox is removed from /_host/runners, /api/runners/status, and runners.toml.
    let after_list: RunnerListReply = serde_json::from_slice(
        &unix_admin_request(host.admin_socket(), "GET", "/_host/runners", &[], None)
            .await
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(after_list.runners.len(), 1);
    assert_eq!(after_list.runners[0].name, "staticbox");
    assert!(
        !fs::read_to_string(&cfg.runners_file)
            .unwrap()
            .contains("dynbox")
    );

    let status_after = http_request(
        addr,
        "GET",
        "/api/runners/status",
        &[("authorization", &format!("Bearer {}", user_token.as_str()))],
        None,
    )
    .await;
    let status_after_json: Value = serde_json::from_str(&status_after.body).unwrap();
    assert_eq!(status_after_json["runners"].as_array().unwrap().len(), 0);

    runner_task.abort();
    // Restore writable mode on host.toml before TempDir cleanup.
    fs::set_permissions(&init.config_path, fs::Permissions::from_mode(0o600)).unwrap();
    host.drain(Duration::from_secs(3), true).await.unwrap();
}

#[tokio::test]
async fn idle_tree_eviction_waits_for_open_line_truncates_wal_and_cold_reopens() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let web_origin = format!("http://{listen}");

    let _init = init_host_dir(&InitHostOptions {
        config_dir: root.join("config"),
        state_dir: root.join("state"),
        admin_socket: None,
        listen: listen.to_string(),
        web_origin: web_origin.clone(),
        generate_relay_token: true,
        overwrite_config: false,
    })
    .unwrap();
    let runner_priv = generate_key().unwrap();
    let runner_key = private_key(&runner_priv).unwrap();
    let runner_pub = printed_public_key(&runner_key);
    let mut runners = BTreeMap::new();
    runners.insert(
        "devbox".to_owned(),
        RunnerEntry {
            machine_id: "machine-devbox-1".to_owned(),
            relay: format!("wss://{listen}/v1/default/devbox/placeholder"),
            runner_key: runner_pub,
            runner_id: "runner-devbox-1".to_owned(),
            os: Some("linux".to_owned()),
        },
    );
    let mut cfg = build_config(&root, listen, None, runners);
    // Configure a loopback gateway endpoint + caller key so `NewSession`'s
    // root Line settles cleanly (`created == true`, `!unsettled()`, warm).
    let gw_key_path = cfg.config_dir.join("gateway.key");
    fs::write(&gw_key_path, "test-gateway-key\n").unwrap();
    fs::set_permissions(&gw_key_path, fs::Permissions::from_mode(0o600)).unwrap();
    cfg.gateway_url = Some(EndpointOrigin::parse("http://127.0.0.1:1", false).unwrap());
    cfg.gateway_key_file = Some(gw_key_path);
    cfg.line_warm_ms = 400;
    cfg.worker_shards = 4;

    let host = NativeHost::start_with_options(
        cfg.clone(),
        HostStartOptions {
            test_hooks: true,
            ..HostStartOptions::default()
        },
    )
    .await
    .unwrap();
    let addr = host.listen_addr();
    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();

    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(sample_settings_json(&["alice@example.test"]).as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204);

    let pin_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/test/runner-pins/devbox",
        &[("content-type", "application/json")],
        Some(
            json!({
                "machine": "machine-devbox-1",
                "runner_key": "runner-pub-test",
                "host_key": "host-pub-test"
            })
            .to_string()
            .as_bytes(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(pin_resp.status, 204);

    let mut ws = dial_wire_ws(
        addr,
        &web_origin,
        ("authorization", &format!("Bearer {}", user_token.as_str())),
    )
    .await;
    let hello = serde_json::to_string(&ClientFrame::Hello(Hello {
        proto: WIRE_VERSION,
        binary_id: "test-client".to_owned(),
        caps: Vec::new(),
    }))
    .unwrap();
    ws.send(Message::Text(hello.into())).await.unwrap();
    let _welcome = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let new_req = serde_json::to_string(&ClientFrame::Request {
        id: 1,
        op: Op::NewSession {
            runner: RunnerLabel {
                name: "devbox".to_owned(),
                runner_id: "machine-devbox-1".to_owned(),
            },
            workspace: "/tmp/evict-test-ws".to_owned(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            request_id: uuid::Uuid::new_v4().to_string(),
            accounts: Vec::new(),
        },
    })
    .unwrap();
    ws.send(Message::Text(new_req.into())).await.unwrap();
    let created_text = match tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Text(t) => t,
        other => panic!("expected NewSession response, got {other:?}"),
    };
    let created_val: Value = serde_json::from_str(&created_text).unwrap();
    assert_eq!(
        created_val["outcome"]["ok"]["answer"], "created",
        "{created_text}"
    );
    let session_id = created_val["outcome"]["ok"]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let root_node: wire::NodeAddress =
        serde_json::from_value(created_val["outcome"]["ok"]["node"].clone()).unwrap();

    // Wait for the root line to be created and opened alongside its tree.
    let line_id = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let found = fs::read_dir(cfg.state_dir.join("lines"))
                .ok()
                .and_then(|mut it| it.next())
                .and_then(Result::ok)
                .and_then(|e| e.file_name().into_string().ok());
            if let Some(id) = found
                && host.bus().counters().open_lines() == 1
                && host.bus().counters().open_trees() == 1
            {
                break id;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for root line and tree to open (open_trees={}, open_lines={})",
                host.bus().counters().open_trees(),
                host.bus().counters().open_lines()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };

    // Keep ONLY the Line open for > (SWEEP_INTERVAL + line_warm_ms) without
    // touching its Tree; the open Line must prevent Tree eviction across shards.
    let keep_until = tokio::time::Instant::now() + Duration::from_millis(1_500);
    while tokio::time::Instant::now() < keep_until {
        let queue = host.bus().line_queue(&line_id).await.unwrap();
        assert!(queue.is_some(), "root line should remain open while pinged");
        assert_eq!(
            host.bus().counters().open_trees(),
            1,
            "open line must prevent its TreeActor from being evicted"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Stop touching the line; both the line and then its tree must evict once
    // `line_warm_ms` elapses.
    let evict_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        if host.bus().counters().open_lines() == 0 && host.bus().counters().open_trees() == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < evict_deadline,
            "expected idle line and tree to evict (open_trees={}, open_lines={})",
            host.bus().counters().open_trees(),
            host.bus().counters().open_lines()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let status_evicted: HostStatus = serde_json::from_slice(
        &unix_admin_request(host.admin_socket(), "GET", "/_host/status", &[], None)
            .await
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(status_evicted.open_lines, 0);
    assert_eq!(status_evicted.open_trees, 0);

    // Confirm the evicted tree SQLite WAL was checkpointed/truncated to 0 bytes.
    let tree_wal = cfg
        .state_dir
        .join("trees")
        .join(format!("{session_id}.sqlite3-wal"));
    if let Ok(meta) = fs::metadata(&tree_wal) {
        assert_eq!(
            meta.len(),
            0,
            "evicted tree WAL should be truncated to 0 bytes"
        );
    }

    // A subsequent query on the session cleanly cold-reopens the TreeActor.
    let attach_req = serde_json::to_string(&ClientFrame::Request {
        id: 2,
        op: Op::Attach { node: root_node },
    })
    .unwrap();
    ws.send(Message::Text(attach_req.into())).await.unwrap();
    let attach_text = match tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Text(t) => t,
        other => panic!("expected Attach response after cold reopen, got {other:?}"),
    };
    let attach_val: Value = serde_json::from_str(&attach_text).unwrap();
    assert_eq!(
        attach_val["outcome"]["ok"]["answer"], "attached",
        "cold reopen Attach should succeed: {attach_text}"
    );
    assert_eq!(
        host.bus().counters().open_trees(),
        1,
        "TreeActor should be reopened after cold query"
    );

    drop(ws);
    host.drain(Duration::from_secs(3), true).await.unwrap();
}

#[tokio::test]
async fn unsettled_parked_line_is_not_evicted_by_idle_sweep() {
    let (_dir, root) = private_tempdir();
    let listen = free_loopback_addr();
    let web_origin = format!("http://{listen}");

    let _init = init_host_dir(&InitHostOptions {
        config_dir: root.join("config"),
        state_dir: root.join("state"),
        admin_socket: None,
        listen: listen.to_string(),
        web_origin: web_origin.clone(),
        generate_relay_token: true,
        overwrite_config: false,
    })
    .unwrap();
    let runner_priv = generate_key().unwrap();
    let runner_key = private_key(&runner_priv).unwrap();
    let runner_pub = printed_public_key(&runner_key);
    let mut runners = BTreeMap::new();
    runners.insert(
        "devbox".to_owned(),
        RunnerEntry {
            machine_id: "machine-devbox-1".to_owned(),
            relay: format!("wss://{listen}/v1/default/devbox/placeholder"),
            runner_key: runner_pub,
            runner_id: "runner-devbox-1".to_owned(),
            os: Some("linux".to_owned()),
        },
    );
    // Leave `gateway_url = None` so the created root line stays unsettled
    // (`created == false`) and parked on durable create-retry backoff.
    let mut cfg = build_config(&root, listen, None, runners);
    cfg.line_warm_ms = 100;
    cfg.worker_shards = 4;

    let host = NativeHost::start_with_options(
        cfg.clone(),
        HostStartOptions {
            test_hooks: true,
            ..HostStartOptions::default()
        },
    )
    .await
    .unwrap();
    let addr = host.listen_addr();
    let user_token = host
        .token_auth()
        .add_token("alice", "alice@example.test", AuthRole::User, 1_700_000_000)
        .unwrap();

    let put_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(sample_settings_json(&["alice@example.test"]).as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(put_resp.status, 204);

    let pin_resp = unix_admin_request(
        host.admin_socket(),
        "PUT",
        "/admin/test/runner-pins/devbox",
        &[("content-type", "application/json")],
        Some(
            json!({
                "machine": "machine-devbox-1",
                "runner_key": "runner-pub-test",
                "host_key": "host-pub-test"
            })
            .to_string()
            .as_bytes(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(pin_resp.status, 204);

    let mut ws = dial_wire_ws(
        addr,
        &web_origin,
        ("authorization", &format!("Bearer {}", user_token.as_str())),
    )
    .await;
    let hello = serde_json::to_string(&ClientFrame::Hello(Hello {
        proto: WIRE_VERSION,
        binary_id: "test-client".to_owned(),
        caps: Vec::new(),
    }))
    .unwrap();
    ws.send(Message::Text(hello.into())).await.unwrap();
    let _welcome = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let new_req = serde_json::to_string(&ClientFrame::Request {
        id: 1,
        op: Op::NewSession {
            runner: RunnerLabel {
                name: "devbox".to_owned(),
                runner_id: "machine-devbox-1".to_owned(),
            },
            workspace: "/tmp/unsettled-backoff-ws".to_owned(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            request_id: uuid::Uuid::new_v4().to_string(),
            accounts: Vec::new(),
        },
    })
    .unwrap();
    ws.send(Message::Text(new_req.into())).await.unwrap();
    let _created = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let open_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if host.bus().counters().open_lines() == 1 && host.bus().counters().open_trees() == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < open_deadline,
            "expected unsettled line and tree to open"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Wait across multiple 1s sweep ticks (> 15x `line_warm_ms`): the unsettled
    // parked line must NOT be evicted by idle sweep (which would reset backoff),
    // and its open lease keeps its TreeActor open too.
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    assert_eq!(
        host.bus().counters().open_lines(),
        1,
        "unsettled parked line must not be evicted by idle sweep"
    );
    assert_eq!(
        host.bus().counters().open_trees(),
        1,
        "tree with unsettled open line must remain open"
    );

    drop(ws);
    host.drain(Duration::from_secs(3), true).await.unwrap();
}
