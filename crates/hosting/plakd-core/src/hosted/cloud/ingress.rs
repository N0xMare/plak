//! Shared HTTP boundary. No credential, query value or body crosses this API.

use serde::{Deserialize, Serialize};
use url::Url;

pub use super::home::IngressIdentity;
mod response;
mod routes;
pub use response::*;
pub use routes::{AdminRoute, BrowserApiRoute, revision};
#[cfg(test)]
mod tests;

/// `target_origin` is the absolute request URL's origin, not a forwarded
/// header. `path` is still escaped; even an empty query sets `query`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressRequest {
    /// HTTP verb, case sensitive.
    pub method: String,
    /// Canonical scheme and authority from the request URL.
    pub target_origin: String,
    /// Escaped absolute path without a query.
    pub path: String,
    /// Whether a query delimiter was present.
    pub query: bool,
    /// `Host` header, if present.
    pub host: Option<String>,
    /// `Origin` header, if present.
    pub origin: Option<String>,
    /// `Upgrade` header, if present.
    pub upgrade: Option<String>,
    /// `Content-Type` header, if present.
    pub content_type: Option<String>,
    /// `If-Match` header, if present.
    pub if_match: Option<String>,
    /// `Sec-Fetch-Site` header, if present.
    pub sec_fetch_site: Option<String>,
    /// `Service-Worker` header, if present.
    pub service_worker: Option<String>,
}

/// Deployment policy, never derived from client headers.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressConfig {
    /// Configured browser origin, including any non-default port.
    pub web_origin: String,
    /// Allow only the configured HTTP loopback listener instead of HTTPS.
    pub loopback: bool,
    /// The browser verifier has a complete configuration.
    pub user_configured: bool,
    /// The independent owner verifier has a complete configuration.
    pub owner_configured: bool,
    /// Enable the native cookie sign-in and sign-out endpoints.
    pub cookie_auth: bool,
    /// Enable the preview-only runner pin operation.
    pub preview: bool,
    /// A static asset backend is bound.
    pub assets: bool,
}

/// Required authentication scope.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthRole {
    /// Browser principal.
    User,
    /// Deployment owner.
    Owner,
}

/// Result of checking credentials and expiry for this request.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthOutcome {
    /// Browser principal.
    User(IngressIdentity),
    /// Deployment owner.
    Owner(IngressIdentity),
    /// No valid credential.
    Unauthenticated,
    /// Credential lacks the required scope.
    Forbidden,
}

/// A request-scoped verifier. Async adapters can defer verification by
/// returning `None`, then resubmit the same descriptor with the result.
pub trait IngressAuth {
    /// Check only the requested scope; never fall back to another.
    fn identify(self, role: AuthRole) -> Option<AuthOutcome>;
}

impl<F: FnOnce(AuthRole) -> Option<AuthOutcome>> IngressAuth for F {
    fn identify(self, role: AuthRole) -> Option<AuthOutcome> {
        self(role)
    }
}

/// Result of evaluating the request before any backend dispatch.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum IngressDecision {
    /// Final refusal. Do not contact the backend.
    Reject {
        /// Fixed diagnostic label, never request data.
        category: &'static str,
        /// HTTP response status.
        status: u16,
        /// Headers to send verbatim.
        headers: Headers,
        /// Response body; omit on HEAD.
        body: &'static str,
    },
    /// Check the indicated credential scope and resume.
    Authenticate {
        /// Credential scope required by this request.
        role: AuthRole,
    },
    /// Exchange credentials with the cookie provider.
    AuthLogin,
    /// Clear the cookie through its provider.
    AuthLogout,
    /// Show a signed-out browser the cookie provider's sign-in page.
    SignIn {
        /// Send the page's script instead of the page.
        script: bool,
    },
    /// Authenticated and authorized for dispatch.
    Admitted {
        /// Verified identity for the private RPC only.
        identity: IngressIdentity,
        /// Validated operation.
        route: IngressRoute,
    },
}

/// Dispatch target after authentication.
#[derive(Serialize)]
#[serde(tag = "kind", content = "operation", rename_all = "camelCase")]
pub enum IngressRoute {
    /// Authenticated asset fetch policy.
    StaticAsset(StaticAsset),
    /// Open a ticket with Home, then redeem it privately.
    BrowserWireUpgrade,
    /// Call a browser-scoped Home operation.
    BrowserApi(BrowserApiRoute),
    /// Call an owner-scoped Home operation.
    Admin(AdminRoute),
}

/// Where the sign-in page loads its script from while signed out. A signed-in
/// browser gets the web build's own file there, if it has one.
const SIGN_IN_SCRIPT: &str = "/auth/sign-in.js";

type Verdict<T> = Result<T, IngressDecision>;

fn reject(status: u16, category: &'static str) -> IngressDecision {
    IngressDecision::Reject {
        category,
        status,
        headers: security_headers(),
        body: "",
    }
}

fn method(allow: &'static str) -> IngressDecision {
    let mut headers = security_headers();
    headers.insert("allow", allow);
    IngressDecision::Reject {
        category: "method",
        status: 405,
        headers,
        body: "",
    }
}

fn transport(req: &IngressRequest, config: &IngressConfig, admin: bool) -> bool {
    let Ok(url) = Url::parse(&req.target_origin) else {
        return false;
    };
    if url.origin().ascii_serialization() != req.target_origin
        || !url.has_host()
        || req.host.as_ref().is_some_and(|host| {
            !host.eq_ignore_ascii_case(&url[url::Position::BeforeHost..url::Position::AfterPort])
        })
    {
        return false;
    }
    if config.loopback {
        url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            && url.port().is_some_and(|port| port != 0)
            && req.target_origin == config.web_origin
    } else {
        url.scheme() == "https" && (admin || req.target_origin == config.web_origin)
    }
}

fn browser_origin(req: &IngressRequest, web: &str, api: bool) -> bool {
    let origin = req.origin.as_deref();
    if origin.is_some_and(|value| value != web) || (api && req.query) {
        return false;
    }
    if let Some(upgrade) = &req.upgrade {
        return req.path == "/wire"
            && req.method == "GET"
            && !req.query
            && upgrade.eq_ignore_ascii_case("websocket")
            && origin == Some(web);
    }
    req.path != "/wire" && (matches!(req.method.as_str(), "GET" | "HEAD") || origin == Some(web))
}

fn cookie_endpoint(req: &IngressRequest) -> IngressDecision {
    if req.query
        || req
            .sec_fetch_site
            .as_deref()
            .is_some_and(|site| site != "same-origin")
    {
        return reject(403, "origin");
    }
    if req.path == "/auth/logout" {
        return IngressDecision::AuthLogout;
    }
    if !req.content_type.as_deref().is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return reject(415, "content-type");
    }
    IngressDecision::AuthLogin
}

/// Browser method refusals precede authentication. Owner operations and
/// revision preconditions are deliberately not revealed until after it.
pub fn decide(
    req: &IngressRequest,
    config: &IngressConfig,
    auth: impl IngressAuth,
) -> IngressDecision {
    evaluate(req, config, auth).unwrap_or_else(|decision| decision)
}

fn evaluate(
    req: &IngressRequest,
    config: &IngressConfig,
    auth: impl IngressAuth,
) -> Verdict<IngressDecision> {
    let admin = req.path == "/admin" || req.path.starts_with("/admin/");
    let api = req.path == "/api" || req.path.starts_with("/api/");
    let cookie = config.cookie_auth && matches!(req.path.as_str(), "/auth/login" | "/auth/logout");
    let configured = if admin {
        config.owner_configured
    } else {
        config.user_configured && !config.web_origin.is_empty()
    };
    if !configured {
        return Err(reject(503, "config"));
    }
    let endpoint = routes::browser(&req.path);
    if cookie && req.method != "POST" {
        return Err(method("POST"));
    }
    if !admin && !cookie {
        endpoint.check_method(&req.method)?;
    }
    if !transport(req, config, admin) {
        return Err(reject(403, "origin"));
    }
    let role = if admin {
        if req.origin.is_some() || req.query || req.upgrade.is_some() {
            return Err(reject(403, "origin"));
        }
        AuthRole::Owner
    } else {
        if !browser_origin(req, &config.web_origin, api) {
            return Err(reject(403, "origin"));
        }
        if cookie {
            return Ok(cookie_endpoint(req));
        }
        AuthRole::User
    };
    let identity = match (role, auth.identify(role)) {
        (_, None) => return Ok(IngressDecision::Authenticate { role }),
        (AuthRole::Owner, Some(AuthOutcome::Owner(identity)))
        | (AuthRole::User, Some(AuthOutcome::User(identity))) => identity,
        (AuthRole::User, Some(AuthOutcome::Unauthenticated))
            if config.cookie_auth
                && config.assets
                && req.service_worker.is_none()
                && matches!(req.path.as_str(), "/" | SIGN_IN_SCRIPT) =>
        {
            return Ok(IngressDecision::SignIn {
                script: req.path == SIGN_IN_SCRIPT,
            });
        }
        _ => return Err(reject(403, "assertion")),
    };
    let route = if admin {
        IngressRoute::Admin(routes::admin(req, config.preview)?)
    } else if req.upgrade.is_some() {
        IngressRoute::BrowserWireUpgrade
    } else if api {
        IngressRoute::BrowserApi(endpoint.operation(req)?)
    } else {
        IngressRoute::StaticAsset(StaticAsset::new(req, config.assets)?)
    };
    Ok(IngressDecision::Admitted { identity, route })
}

/// Only a canonical, lower-case Home ticket may enter the private URL.
pub fn wire_upgrade(ticket: &str) -> Option<String> {
    let id = uuid::Uuid::parse_str(ticket).ok()?;
    (id.to_string() == ticket).then(|| format!("https://home.invalid/wire/{ticket}"))
}
