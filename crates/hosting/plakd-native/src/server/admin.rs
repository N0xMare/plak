//! Private `0600` Unix domain admin socket listener, local host control
//! endpoints (`/_host/{status,drain,backup}`), and owner `/admin/*` dispatch.

use std::convert::Infallible;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use plakd_core::home::{HomeResponse, IngressIdentity, body_limit};
use plakd_core::ingress::{
    self, AdminRoute, AuthOutcome, AuthRole as IngressAuthRole, IngressConfig, IngressDecision,
    IngressRequest, IngressRoute,
};
use serde::Deserialize;
use serde_json::json;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

use crate::alarms::now_unix_ms;
use crate::auth::{AuthRole, TokenAuth};
use crate::backup::{DEFAULT_BACKUP_RETENTION, create_backup_in};
use crate::config::{RunnerEntry, validate_runner_alias};
use crate::io_file::{ensure_private_dir, reject_unsafe_path};
use crate::ops::{BackupReply, DrainReply, HostStatus, ReportedNofile, current_nofile_limits};
use crate::runners::{
    RunnerListEntry, RunnerListReply, RunnerRemoveReply, RunnerStoreError, parse_runner_relay_route,
};
use crate::supervisor::NATIVE_OWNER_PRINCIPAL;

use super::http_util::{
    empty_response, home_response_to_http, json_response, method_not_allowed, read_body_utf8,
    single_header_optional, uri_has_query,
};
use super::{DEFAULT_DRAIN_TIMEOUT_MS, DrainRequest, MAX_DRAIN_TIMEOUT_MS, ServerState};

const MAX_CONTROL_BODY_BYTES: usize = 16_384;

/// Binds the private `0600` Unix admin socket (removing a stale socket file
/// only after verifying it is a socket). Caller MUST hold [`crate::holder::HostLock`].
pub(crate) fn bind_unix_admin_socket(path: &Path) -> io::Result<UnixListener> {
    reject_unsafe_path(path)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "admin_socket path exists and is not a Unix domain socket",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Removes the Unix admin socket file on shutdown if it is still a Unix socket.
pub(crate) fn remove_unix_admin_socket(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_socket()
    {
        let _ = fs::remove_file(path);
    }
}

/// Runs the private `0600` Unix admin socket accept loop until `stop` becomes `true`.
pub(crate) async fn serve_unix_admin_listener(
    listener: UnixListener,
    state: Arc<ServerState>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            serve_unix_connection(state, stream).await;
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "plakd_native::server", "Unix admin accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn serve_unix_connection(state: Arc<ServerState>, stream: UnixStream) {
    let now = now_unix_ms();
    let Ok((AuthRole::Owner, _initial_identity)) =
        TokenAuth::verify_unix_stream_admin_peer(&stream, NATIVE_OWNER_PRINCIPAL, now)
    else {
        tracing::warn!(
            target: "plakd_native::server",
            "refused Unix admin connection with mismatched peer UID"
        );
        return;
    };
    let io = TokioIo::new(stream);
    let header_timeout = state.header_read_timeout;
    let service = service_fn(move |req| {
        let state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(handle_unix_admin_request(state, req).await) }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout);
    let _ = builder.serve_connection(io, service).await;
}

async fn handle_unix_admin_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let path = req.uri().path();
    let method = req.method().clone();

    if path == "/_host/status" {
        if method != Method::GET {
            return method_not_allowed("GET");
        }
        return handle_host_status(&state);
    }
    if path == "/_host/drain" {
        if method != Method::POST {
            return method_not_allowed("POST");
        }
        return handle_host_drain(&state, req).await;
    }
    if path == "/_host/backup" {
        if method != Method::POST {
            return method_not_allowed("POST");
        }
        return handle_host_backup(&state, req).await;
    }
    if path == "/_host/runners" {
        if method != Method::GET {
            return method_not_allowed("GET");
        }
        return handle_host_runners_list(&state).await;
    }
    if let Some(name) = path.strip_prefix("/_host/runners/") {
        if method != Method::DELETE {
            return method_not_allowed("DELETE");
        }
        return handle_host_runner_remove(&state, name).await;
    }
    if path == "/admin" || path.starts_with("/admin/") {
        return handle_unix_admin_route(&state, req).await;
    }

    empty_response(StatusCode::NOT_FOUND)
}

fn handle_host_status(state: &ServerState) -> Response<Full<Bytes>> {
    let uptime_ms =
        u64::try_from(now_unix_ms().saturating_sub(state.started_at_ms).max(0)).unwrap_or(0);
    let nofile = current_nofile_limits();
    let status = HostStatus {
        pid: std::process::id(),
        version: state.version.clone(),
        home_id: state.home_id.clone(),
        uptime_ms,
        open_trees: state.bus.counters().open_trees(),
        open_lines: state.bus.counters().open_lines(),
        active_ws_sockets: state.bus.counters().active_ws_sockets(),
        state_dir: state.config.state_dir.display().to_string(),
        listen_addr: state.listen_addr.to_string(),
        nofile_soft: ReportedNofile::from_rlimit(nofile.soft),
        nofile_hard: ReportedNofile::from_rlimit(nofile.hard),
    };
    json_response(StatusCode::OK, &status)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DrainBody {
    timeout_ms: Option<u64>,
    cut: Option<bool>,
}

async fn handle_host_drain(state: &ServerState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let mut timeout_ms = DEFAULT_DRAIN_TIMEOUT_MS;
    let mut cut = false;

    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "timeout_ms"
                    && let Ok(parsed) = v.parse::<u64>()
                {
                    timeout_ms = parsed;
                } else if k == "cut" {
                    cut = matches!(v, "1" | "true");
                }
            }
        }
    }

    let Some(body) = read_body_utf8(req, MAX_CONTROL_BODY_BYTES, state.body_read_timeout).await
    else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    if !body.trim().is_empty() {
        let Ok(parsed) = serde_json::from_str::<DrainBody>(&body) else {
            return empty_response(StatusCode::BAD_REQUEST);
        };
        if let Some(ms) = parsed.timeout_ms {
            timeout_ms = ms;
        }
        if let Some(flag) = parsed.cut {
            cut = flag;
        }
    }

    timeout_ms = timeout_ms.min(MAX_DRAIN_TIMEOUT_MS);
    let request = DrainRequest {
        timeout: Duration::from_millis(timeout_ms),
        cut,
    };
    if state.drain_tx.try_send(request).is_err() {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    }
    let reply = DrainReply {
        status: "draining".to_owned(),
        timeout_ms,
        cut,
    };
    json_response(StatusCode::OK, &reply)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupBody {
    dest_dir: Option<String>,
    label: Option<String>,
    retain: Option<usize>,
}

async fn handle_host_backup(state: &ServerState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let parsed = match read_body_utf8(req, MAX_CONTROL_BODY_BYTES, state.body_read_timeout).await {
        Some(body) if !body.trim().is_empty() => match serde_json::from_str::<BackupBody>(&body) {
            Ok(parsed) => parsed,
            Err(_) => return empty_response(StatusCode::BAD_REQUEST),
        },
        Some(_) => BackupBody::default(),
        None => return empty_response(StatusCode::BAD_REQUEST),
    };

    let backups_dir = match parsed.dest_dir {
        Some(dest) => {
            let path = PathBuf::from(dest);
            if reject_unsafe_path(&path).is_err() {
                return empty_response(StatusCode::BAD_REQUEST);
            }
            path
        }
        None => state.config.state_dir.join("backups"),
    };
    let label = parsed.label.unwrap_or_else(|| "manual".to_owned());
    let retain = parsed.retain.unwrap_or(DEFAULT_BACKUP_RETENTION);

    // Best-effort WAL checkpoint before snapshotting (`VACUUM INTO` handles WAL consistently either way).
    let _ = state.stores.checkpoint_all();
    let settings_json = state.bus.home_stored_settings_json().await;
    let state_dir = state.config.state_dir.clone();

    let result = tokio::task::spawn_blocking(move || {
        create_backup_in(
            &state_dir,
            &backups_dir,
            &label,
            settings_json.as_deref(),
            retain,
        )
    })
    .await;

    match result {
        Ok(Ok(receipt)) => {
            let reply = BackupReply {
                path: receipt.path.display().to_string(),
                databases_copied: receipt.databases_copied,
                included_settings: receipt.included_settings,
                pruned: receipt.pruned,
            };
            json_response(StatusCode::OK, &reply)
        }
        Ok(Err(error)) => json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": error.to_string() }),
        ),
        Err(_) => empty_response(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_host_runners_list(state: &ServerState) -> Response<Full<Bytes>> {
    let pins = state.bus.home_runner_pins().await;
    let runners = state
        .live_runners
        .list()
        .into_iter()
        .map(|(name, source, entry)| {
            let pinned = pins
                .get(&name)
                .is_some_and(|machine| machine == &entry.machine_id);
            let presence = state.runner_link.as_ref().and_then(|link| {
                let (deployment, machine_hash, routed_home) =
                    parse_runner_relay_route(&entry.relay, &state.home_id, &entry.machine_id)?;
                Some(link.runner_presence(&deployment, &machine_hash, &routed_home))
            });
            RunnerListEntry {
                name,
                source,
                relay: entry.relay,
                runner_id: entry.runner_id,
                machine_id: entry.machine_id,
                os: entry.os,
                pinned,
                online: Some(presence.as_ref().is_some_and(|info| info.online)),
                channels: presence
                    .as_ref()
                    .filter(|info| info.online)
                    .map(|info| info.channels),
                channel_cap: presence.and_then(|info| info.online.then_some(info.cap).flatten()),
            }
        })
        .collect();
    let reply = RunnerListReply {
        home_id: state.home_id.clone(),
        runners,
    };
    json_response(StatusCode::OK, &reply)
}

async fn handle_host_runner_remove(state: &ServerState, name: &str) -> Response<Full<Bytes>> {
    if name.contains('/') || validate_runner_alias(name).is_err() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "invalid runner alias" }),
        );
    }
    if state.live_runners.is_static(name) {
        let error = RunnerStoreError::StaticRunner(name.to_owned());
        return json_response(StatusCode::CONFLICT, &json!({ "error": error.to_string() }));
    }
    if state.live_runners.get(name).is_none() {
        let error = RunnerStoreError::UnknownRunner(name.to_owned());
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": error.to_string() }),
        );
    }

    let (_, owner_identity) =
        TokenAuth::verify_unix_admin_peer_as(NATIVE_OWNER_PRINCIPAL, now_unix_ms());
    match state
        .bus
        .home_admin(
            owner_identity,
            json!({ "kind": "unpair", "runner": name }),
            None,
        )
        .await
    {
        Ok(HomeResponse::Http {
            status: 204 | 404, ..
        }) => {}
        Ok(HomeResponse::Http { status: 409, .. }) => {
            return json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": format!("runner '{name}' has active sessions and cannot be removed")
                }),
            );
        }
        Ok(_) | Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }

    let (removed, shares_route) = match state.live_runners.remove_dynamic(name) {
        Ok(res) => res,
        Err(RunnerStoreError::StaticRunner(alias)) => {
            return json_response(
                StatusCode::CONFLICT,
                &json!({ "error": RunnerStoreError::StaticRunner(alias).to_string() }),
            );
        }
        Err(RunnerStoreError::UnknownRunner(alias)) => {
            return json_response(
                StatusCode::NOT_FOUND,
                &json!({ "error": RunnerStoreError::UnknownRunner(alias).to_string() }),
            );
        }
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": error.to_string() }),
            );
        }
    };

    let _ = state.bus.home_reload_runners().await;

    let disconnected = if !shares_route
        && let Some(link) = &state.runner_link
        && let Some((deployment, machine_hash, routed_home)) =
            parse_runner_relay_route(&removed.relay, &state.home_id, &removed.machine_id)
    {
        link.disconnect_machine(&deployment, &machine_hash, &routed_home)
    } else {
        false
    };

    let reply = RunnerRemoveReply {
        name: name.to_owned(),
        removed: true,
        disconnected,
    };
    json_response(StatusCode::OK, &reply)
}

async fn handle_unix_admin_route(
    state: &ServerState,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let now = now_unix_ms();
    let (_, owner_identity) = TokenAuth::verify_unix_admin_peer_as(NATIVE_OWNER_PRINCIPAL, now);
    let if_match = match single_header_optional(req.headers(), http::header::IF_MATCH.as_str()) {
        Ok(val) => val.map(str::to_owned),
        Err(()) => return empty_response(StatusCode::BAD_REQUEST),
    };
    let content_type = match single_header_optional(req.headers(), CONTENT_TYPE.as_str()) {
        Ok(val) => val.map(str::to_owned),
        Err(()) => return empty_response(StatusCode::BAD_REQUEST),
    };
    let ingress_req = IngressRequest {
        method: req.method().as_str().to_owned(),
        target_origin: state.config.web_origin.as_str().to_owned(),
        path: req.uri().path().to_owned(),
        query: uri_has_query(req.uri()),
        host: None,
        origin: None,
        upgrade: None,
        content_type,
        if_match,
        sec_fetch_site: None,
        service_worker: None,
    };
    let ingress_cfg = IngressConfig {
        web_origin: state.config.web_origin.as_str().to_owned(),
        loopback: !state.config.web_origin.is_https(),
        user_configured: true,
        owner_configured: true,
        cookie_auth: true,
        preview: state.test_hooks,
        assets: false,
    };
    match ingress::decide(&ingress_req, &ingress_cfg, |role| match role {
        IngressAuthRole::Owner => Some(AuthOutcome::Owner(owner_identity)),
        IngressAuthRole::User => Some(AuthOutcome::Forbidden),
    }) {
        IngressDecision::Admitted {
            identity,
            route: IngressRoute::Admin(op),
        } => serve_admin(state, identity, op, req, true).await,
        IngressDecision::Reject {
            status,
            headers,
            body,
            ..
        } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
            let mut builder = Response::builder().status(status);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            builder
                .body(Full::new(Bytes::from_static(body.as_bytes())))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        _ => empty_response(StatusCode::FORBIDDEN),
    }
}

#[derive(Deserialize)]
struct ProvenPairingReply {
    pin: ProvenPinReply,
    runner_id: String,
    relay: String,
}

#[derive(Deserialize)]
struct ProvenPinReply {
    machine: String,
    runner_key: String,
}

pub(super) async fn serve_admin(
    state: &ServerState,
    identity: IngressIdentity,
    op: AdminRoute,
    req: Request<Incoming>,
    local_unix_admin: bool,
) -> Response<Full<Bytes>> {
    let Ok(operation) = serde_json::to_value(&op) else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let kind = operation["kind"].as_str().unwrap_or_default().to_owned();
    let runner_name = operation["runner"].as_str().unwrap_or_default().to_owned();
    match state
        .bus
        .home_authorizes(
            IngressIdentity {
                principal: identity.principal.clone(),
                exp: identity.exp,
            },
            true,
        )
        .await
    {
        Ok(true) => {}
        Ok(false) => return empty_response(StatusCode::FORBIDDEN),
        Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }

    let limit = body_limit(&kind);
    let body = if limit > 0 {
        read_body_utf8(req, limit, state.body_read_timeout).await
    } else {
        None
    };

    // Extract and validate optional `os` tag on local Unix `pair` requests
    // before forwarding to HomeActor so dynamic `runners.toml` entries preserve it cleanly.
    let pair_os = if local_unix_admin && kind == "pair" {
        let os = body
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|val| val.get("os").and_then(|v| v.as_str()).map(str::to_owned));
        if let Some(ref tag) = os
            && (tag.is_empty()
                || tag.len() > 32
                || !tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "os must be 1..=32 ASCII alphanumeric, '-', or '_'" }),
            );
        }
        os
    } else {
        None
    };

    let rollback_identity = IngressIdentity {
        principal: identity.principal.clone(),
        exp: identity.exp,
    };

    match state.bus.home_admin(identity, operation, body).await {
        Ok(reply) => {
            if local_unix_admin
                && kind == "pair"
                && !runner_name.is_empty()
                && !state.live_runners.is_static(&runner_name)
                && let HomeResponse::Http {
                    status: 200,
                    body: Some(ref resp_body),
                    ..
                } = reply
            {
                let Ok(proved) = serde_json::from_str::<ProvenPairingReply>(resp_body) else {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &json!({ "error": "failed to decode pairing proof" }),
                    );
                };
                let entry = RunnerEntry {
                    relay: proved.relay,
                    runner_key: proved.pin.runner_key,
                    runner_id: proved.runner_id,
                    machine_id: proved.pin.machine,
                    os: pair_os,
                };
                match state.live_runners.upsert_dynamic(&runner_name, entry) {
                    Ok(replaced) => {
                        let _ = state.bus.home_reload_runners().await;
                        if let Some((prev, false)) = replaced
                            && let Some(link) = &state.runner_link
                            && let Some((deployment, machine_hash, routed_home)) =
                                parse_runner_relay_route(
                                    &prev.relay,
                                    &state.home_id,
                                    &prev.machine_id,
                                )
                        {
                            let _ =
                                link.disconnect_machine(&deployment, &machine_hash, &routed_home);
                        }
                    }
                    Err(error) => {
                        // Keep SQLite pins and dynamic `runners.toml` consistent on write failure.
                        let rollback = state
                            .bus
                            .home_admin(
                                rollback_identity,
                                json!({ "kind": "unpair", "runner": runner_name }),
                                None,
                            )
                            .await;
                        let rollback_ok = matches!(
                            rollback,
                            Ok(HomeResponse::Http {
                                status: 204 | 404,
                                ..
                            })
                        );
                        if !rollback_ok {
                            tracing::warn!(
                                target: "plakd_native::server",
                                runner = %runner_name,
                                "failed to roll back Home runner pin after runners.toml write error: {error}"
                            );
                        }
                        let message = if rollback_ok {
                            error.to_string()
                        } else {
                            format!("{error} (failed to roll back Home runner pin)")
                        };
                        return json_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            &json!({ "error": message }),
                        );
                    }
                }
            }
            home_response_to_http(reply, false)
        }
        Err(_) => empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }
}
