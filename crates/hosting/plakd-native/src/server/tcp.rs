//! TCP HTTP/1.1 ingress listener, auth login/logout, runner-link upgrade, and
//! browser API dispatch.

use std::cell::Cell;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    CONNECTION, CONTENT_TYPE, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SET_COOKIE, UPGRADE,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use plakd_core::home::{IngressIdentity, body_limit};
use plakd_core::ingress::{
    self, AuthOutcome, AuthRole as IngressAuthRole, BrowserApiRoute, IngressConfig,
    IngressDecision, IngressRoute,
};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

use crate::alarms::now_unix_ms;
use crate::auth::{AuthError, AuthRole, TokenAuth};
use crate::runner_link::RunnerLink;
use crate::supervisor::NATIVE_OWNER_PRINCIPAL;

use super::admin::serve_admin;
use super::assets::serve_static_asset;
use super::http_util::{
    build_tcp_ingress_request, empty_response, home_response_to_http, read_body_utf8,
    single_header_optional, with_security_headers,
};
use super::wire::serve_wire_upgrade;
use super::{DEFAULT_COOKIE_TTL_SECS, ServerState};

const MAX_LOGIN_BODY_BYTES: usize = 4_096;
const RUNNER_LOAD_HEADER: &str = "plak-runner-load";

/// Runs the TCP HTTP/WS accept loop until `stop` transitions to `true`.
pub(crate) async fn serve_tcp_listener(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut stop: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(state.max_tcp_connections.max(1)));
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
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _permit = permit;
                            let io = TokioIo::new(stream);
                            let header_timeout = state.header_read_timeout;
                            let service = service_fn(move |req| {
                                let state = Arc::clone(&state);
                                async move { Ok::<_, Infallible>(handle_tcp_request(state, req).await) }
                            });
                            let mut builder = http1::Builder::new();
                            builder
                                .timer(TokioTimer::new())
                                .header_read_timeout(header_timeout);
                            let conn = builder
                                .serve_connection(io, service)
                                .with_upgrades();
                            let _ = conn.await;
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "plakd_native::server", "TCP accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn handle_tcp_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    if state.draining.load(Ordering::Acquire) {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    }

    let path = req.uri().path();
    if path.starts_with("/v1/") {
        return handle_runner_link_upgrade(&state, req);
    }

    let is_head = req.method() == Method::HEAD;
    let Ok(ingress_req) = build_tcp_ingress_request(&state.config, &req) else {
        return empty_response(StatusCode::FORBIDDEN);
    };
    let ingress_cfg = IngressConfig {
        web_origin: state.config.web_origin.as_str().to_owned(),
        loopback: !state.config.web_origin.is_https(),
        user_configured: true,
        owner_configured: true,
        cookie_auth: true,
        preview: state.test_hooks,
        assets: state.assets_dir_canonical.is_some(),
    };

    let auth_header =
        match single_header_optional(req.headers(), http::header::AUTHORIZATION.as_str()) {
            Ok(val) => val.map(str::to_owned),
            Err(()) => return empty_response(StatusCode::FORBIDDEN),
        };
    let cookie_header = match single_header_optional(req.headers(), http::header::COOKIE.as_str()) {
        Ok(val) => val.map(str::to_owned),
        Err(()) => return empty_response(StatusCode::FORBIDDEN),
    };

    let used_cookie = Cell::new(false);
    let now = now_unix_ms();
    let decision = ingress::decide(&ingress_req, &ingress_cfg, |role| {
        Some(authenticate_tcp(
            &state.token_auth,
            role,
            auth_header.as_deref(),
            cookie_header.as_deref(),
            now,
            &used_cookie,
        ))
    });

    match decision {
        IngressDecision::Reject {
            status,
            headers,
            body,
            ..
        } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut builder = Response::builder().status(status);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let bytes = if is_head {
                Bytes::new()
            } else {
                Bytes::from_static(body.as_bytes())
            };
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        IngressDecision::Authenticate { .. } => empty_response(StatusCode::FORBIDDEN),
        IngressDecision::AuthLogin => handle_auth_login(&state, req).await,
        IngressDecision::AuthLogout => handle_auth_logout(&state),
        IngressDecision::SignIn { script } => sign_in(script, is_head),
        IngressDecision::Admitted { identity, route } => {
            // Strict CSRF defense for cookie-authenticated /api/* requests:
            // writes and upgrades already require an exact Origin in
            // ingress::decide. On GET/HEAD, browsers omit Origin on
            // same-origin fetches and send `Sec-Fetch-Site: same-origin`, so
            // require either an exact Origin or `Sec-Fetch-Site: same-origin`,
            // and reject any non-`same-origin` `Sec-Fetch-Site` value.
            if matches!(route, IngressRoute::BrowserApi(_)) && used_cookie.get() {
                let exact_origin =
                    ingress_req.origin.as_deref() == Some(state.config.web_origin.as_str());
                let fetch_site = ingress_req.sec_fetch_site.as_deref();
                let bad_fetch_site = fetch_site.is_some_and(|site| site != "same-origin");
                let same_origin_fetch = fetch_site == Some("same-origin");
                if bad_fetch_site || (!exact_origin && !same_origin_fetch) {
                    return empty_response(StatusCode::FORBIDDEN);
                }
            }
            match route {
                IngressRoute::Admin(op) => serve_admin(&state, identity, op, req, false).await,
                IngressRoute::BrowserApi(op) => {
                    serve_browser_api(&state, identity, op, req, is_head).await
                }
                IngressRoute::BrowserWireUpgrade => serve_wire_upgrade(&state, identity, req).await,
                IngressRoute::StaticAsset(plan) => serve_static_asset(&state, &plan, is_head).await,
            }
        }
    }
}

fn authenticate_tcp(
    token_auth: &TokenAuth,
    role: IngressAuthRole,
    auth_header: Option<&str>,
    cookie_header: Option<&str>,
    now_ms: i64,
    used_cookie: &Cell<bool>,
) -> AuthOutcome {
    match role {
        IngressAuthRole::Owner => {
            let Some(header) = auth_header else {
                return AuthOutcome::Unauthenticated;
            };
            match token_auth.verify_bearer(header, now_ms) {
                Some((AuthRole::Owner, identity)) => AuthOutcome::Owner(IngressIdentity {
                    principal: NATIVE_OWNER_PRINCIPAL.to_owned(),
                    exp: identity.exp,
                }),
                Some((AuthRole::User, _)) => AuthOutcome::Forbidden,
                None => AuthOutcome::Unauthenticated,
            }
        }
        IngressAuthRole::User => {
            if let Some(header) = auth_header {
                return match token_auth.verify_bearer(header, now_ms) {
                    Some((AuthRole::User, identity)) => AuthOutcome::User(identity),
                    // A bearer's sender is a client, not a browser to sign in.
                    Some((AuthRole::Owner, _)) | None => AuthOutcome::Forbidden,
                };
            }
            if let Some(cookie) = cookie_header {
                used_cookie.set(true);
                return match token_auth.verify_cookie(cookie, now_ms) {
                    Some((AuthRole::User, identity)) => AuthOutcome::User(identity),
                    Some((AuthRole::Owner, _)) => AuthOutcome::Forbidden,
                    None => AuthOutcome::Unauthenticated,
                };
            }
            AuthOutcome::Unauthenticated
        }
    }
}

fn handle_runner_link_upgrade(
    state: &ServerState,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let Some(runner_link) = state.runner_link.clone() else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    if req.method() != Method::GET {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let upgrade_ok = single_header_optional(req.headers(), UPGRADE.as_str())
        .ok()
        .flatten()
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let ws_key = single_header_optional(req.headers(), SEC_WEBSOCKET_KEY.as_str())
        .ok()
        .flatten()
        .map(str::to_owned);
    if !upgrade_ok {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let Some(ws_key) = ws_key else {
        return empty_response(StatusCode::BAD_REQUEST);
    };

    let admitted =
        match runner_link.validate_upgrade(req.uri().path(), req.uri().query(), req.headers()) {
            Ok(admitted) => admitted,
            Err(status) => return empty_response(status),
        };
    let is_primary = admitted.is_primary();
    let accept = derive_accept_key(ws_key.as_bytes());

    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else {
            return;
        };
        let ws = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(RunnerLink::websocket_config()),
        )
        .await;
        runner_link.serve_upgraded(admitted, ws).await;
    });

    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept);
    if is_primary {
        builder = builder.header(RUNNER_LOAD_HEADER, "1");
    }
    builder
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LoginPayload {
    Object { token: String },
    Bare(String),
}

/// The built-in sign-in page or its script, never a file of the web build.
fn sign_in(script: bool, is_head: bool) -> Response<Full<Bytes>> {
    let (content_type, body) = if script {
        ("text/javascript; charset=utf-8", include_str!("sign-in.js"))
    } else {
        ("text/html; charset=utf-8", include_str!("sign-in.html"))
    };
    let body = if is_head { "" } else { body };
    with_security_headers(Response::builder().header(CONTENT_TYPE, content_type))
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn handle_auth_login(state: &ServerState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let Some(body) = read_body_utf8(req, MAX_LOGIN_BODY_BYTES, state.body_read_timeout).await
    else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let token = match serde_json::from_str::<LoginPayload>(&body) {
        Ok(LoginPayload::Object { token } | LoginPayload::Bare(token)) if !token.is_empty() => {
            token
        }
        _ => return empty_response(StatusCode::BAD_REQUEST),
    };
    match state
        .token_auth
        .issue_web_cookie(&token, now_unix_ms(), DEFAULT_COOKIE_TTL_SECS)
    {
        Ok(issued) => {
            let payload = json!({ "ok": true, "exp": issued.exp }).to_string();
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .header(SET_COOKIE, issued.set_cookie_header);
            builder = with_security_headers(builder);
            builder
                .body(Full::new(Bytes::from(payload)))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        Err(AuthError::OwnerCookieForbidden) => empty_response(StatusCode::FORBIDDEN),
        Err(AuthError::Unauthorized) => empty_response(StatusCode::UNAUTHORIZED),
        Err(_) => empty_response(StatusCode::BAD_REQUEST),
    }
}

fn handle_auth_logout(state: &ServerState) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(SET_COOKIE, state.token_auth.clear_web_cookie_header());
    builder = with_security_headers(builder);
    builder
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn serve_browser_api(
    state: &ServerState,
    identity: IngressIdentity,
    op: BrowserApiRoute,
    req: Request<Incoming>,
    is_head: bool,
) -> Response<Full<Bytes>> {
    let Ok(operation) = serde_json::to_value(&op) else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let kind = operation["kind"].as_str().unwrap_or_default();
    match state
        .bus
        .home_authorizes(
            IngressIdentity {
                principal: identity.principal.clone(),
                exp: identity.exp,
            },
            false,
        )
        .await
    {
        Ok(true) => {}
        Ok(false) => return empty_response(StatusCode::FORBIDDEN),
        Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }

    let limit = body_limit(kind);
    let body = if limit > 0 {
        read_body_utf8(req, limit, state.body_read_timeout).await
    } else {
        None
    };

    match state.bus.home_browser(identity, operation, body).await {
        Ok(reply) => home_response_to_http(reply, is_head),
        Err(_) => empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }
}
