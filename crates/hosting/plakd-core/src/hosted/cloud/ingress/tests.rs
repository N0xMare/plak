use super::*;
use AdminRoute as Admin;
use BrowserApiRoute as Api;
use IngressDecision as Decision;

const WEB: &str = "https://web.example.test";

fn config() -> IngressConfig {
    IngressConfig {
        web_origin: WEB.into(),
        loopback: false,
        user_configured: true,
        owner_configured: true,
        cookie_auth: false,
        preview: false,
        assets: true,
    }
}

fn request(method: &str, path: &str) -> IngressRequest {
    IngressRequest {
        target_origin: WEB.into(),
        path: path.into(),
        method: method.into(),
        host: Some("WEB.example.test".into()),
        ..IngressRequest::default()
    }
}

fn identity() -> IngressIdentity {
    IngressIdentity {
        principal: "principal".into(),
        exp: 123,
    }
}

const USER: fn(AuthRole) -> Option<AuthOutcome> = |_| Some(AuthOutcome::User(identity()));
const OWNER: fn(AuthRole) -> Option<AuthOutcome> = |_| Some(AuthOutcome::Owner(identity()));

fn denied(result: Decision, code: u16) -> Headers {
    let Decision::Reject {
        status,
        headers,
        body,
        ..
    } = result
    else {
        panic!("expected rejection {code}")
    };
    assert_eq!(status, code);
    assert_eq!(body, "");
    for (name, value) in security_headers() {
        assert_eq!(headers[name], value);
    }
    headers
}

fn browser(method: &str, path: &str, expected: Api) {
    let mut req = request(method, path);
    if matches!(method, "POST" | "PUT" | "DELETE") {
        denied(decide(&req, &config(), USER), 403);
        req.origin = Some(WEB.into());
    }
    req.if_match = Some("\"7\"".into());
    denied(decide(&req, &config(), OWNER), 403);
    let result = decide(&req, &config(), USER);
    let Decision::Admitted {
        route: IngressRoute::BrowserApi(op),
        ..
    } = result
    else {
        panic!("{method} {path}")
    };
    assert_eq!(op, expected);
    req.query = true;
    denied(decide(&req, &config(), USER), 403);
}

#[test]
fn browser_operations_require_user_and_writes_require_origin() {
    for method in ["GET", "HEAD"] {
        browser(method, "/api/settings", Api::GetSettings);
        browser(method, "/api/gateway/status", Api::GatewayStatus);
        browser(method, "/api/gateway/accounts", Api::GatewayAccounts);
        browser(method, "/api/runners/status", Api::RunnersStatus);
        browser(method, "/api/machines", Api::Machines);
        browser(
            method,
            "/api/machines/mac",
            Api::Machine {
                runner: "mac".into(),
            },
        );
    }
    browser(
        "PUT",
        "/api/settings",
        Api::PutSettings {
            expected_revision: "7".into(),
        },
    );
    browser("POST", "/api/gateway/status", Api::RefreshGatewayStatus);
    for method in ["GET", "HEAD", "POST"] {
        for account in ["a", "provider/work-2"] {
            browser(
                method,
                &format!("/api/gateway/account/{account}"),
                Api::GatewayAccount {
                    account: account.into(),
                    refresh: method == "POST",
                },
            );
        }
    }
    for step in ["offer", "start", "complete", "poll", "cancel"] {
        browser(
            "POST",
            &format!("/api/gateway/sign-in/{step}"),
            Api::SignIn { step: step.into() },
        );
    }
    browser(
        "POST",
        "/api/runners/mac/dirs",
        Api::RunnerDirectories {
            runner: "mac".into(),
        },
    );
    let runner = || "mac".to_owned();
    for method in ["GET", "HEAD"] {
        browser(method, "/api/projects", Api::ListProjects);
        for (route, expected) in [
            ("clones", Api::RunnerClones { runner: runner() }),
            ("repositories", Api::RunnerRepositories { runner: runner() }),
        ] {
            browser(method, &format!("/api/runners/mac/{route}"), expected);
        }
    }
    browser(
        "POST",
        "/api/runners/mac/folder",
        Api::RunnerFolder { runner: runner() },
    );
    let project = || "00000000-0000-4000-8000-0000000000a1".to_owned();
    let path = format!("/api/projects/{}", project());
    let expected_revision = || "7".to_owned();
    browser(
        "PUT",
        &path,
        Api::PutProject {
            project: project(),
            expected_revision: expected_revision(),
        },
    );
    browser(
        "DELETE",
        &path,
        Api::DeleteProject {
            project: project(),
            expected_revision: expected_revision(),
        },
    );
    for route in [
        "files/list",
        "files/read",
        "files/search",
        "changes/status",
        "changes/diff",
        "processes",
    ] {
        browser(
            "POST",
            &format!("/api/sessions/9._-a/{route}"),
            Api::SessionRead {
                session: "9._-a".into(),
                route: route.into(),
            },
        );
    }
}

#[test]
fn owner_operations_never_accept_users_or_browser_metadata() {
    let runner = || "mac".to_owned();
    for (method, path, expected) in [
        ("GET", "/admin/settings", Admin::GetSettings),
        (
            "PUT",
            "/admin/settings",
            Admin::PutSettings {
                expected_revision: "0".into(),
            },
        ),
        ("GET", "/admin/gateway/status", Admin::GatewayStatus),
        ("POST", "/admin/gateway/status", Admin::RefreshGatewayStatus),
        ("GET", "/admin/diagnostics", Admin::Diagnostics),
        (
            "GET",
            "/admin/sessions/9._-a/export",
            Admin::ExportSession {
                session: "9._-a".into(),
            },
        ),
        (
            "POST",
            "/admin/import",
            Admin::ImportSession { adopt: false },
        ),
        (
            "POST",
            "/admin/import/adopt",
            Admin::ImportSession { adopt: true },
        ),
        (
            "POST",
            "/admin/runners/mac/pair",
            Admin::Pair { runner: runner() },
        ),
        (
            "DELETE",
            "/admin/runners/mac/unpair",
            Admin::Unpair { runner: runner() },
        ),
        (
            "POST",
            "/admin/runners/mac/unpair",
            Admin::Unpair { runner: runner() },
        ),
        (
            "PUT",
            "/admin/test/runner-pins/mac",
            Admin::TestRunnerPin { runner: runner() },
        ),
    ] {
        let mut req = request(method, path);
        req.if_match = Some("\"0\"".into());
        let mut cfg = config();
        cfg.cookie_auth = true;
        if path.starts_with("/admin/test/") {
            denied(decide(&req, &cfg, OWNER), 403);
            cfg.preview = true;
        }
        denied(decide(&req, &cfg, USER), 403);
        let Decision::Admitted {
            route: IngressRoute::Admin(op),
            ..
        } = decide(&req, &cfg, OWNER)
        else {
            panic!("{method} {path}")
        };
        assert_eq!(op, expected);
        req.query = true;
        denied(decide(&req, &cfg, OWNER), 403);
        req.query = false;
        req.origin = Some(WEB.into());
        denied(decide(&req, &cfg, OWNER), 403);
        req.origin = None;
        req.upgrade = Some("websocket".into());
        denied(decide(&req, &cfg, OWNER), 403);
    }
}

#[test]
fn undeployed_paths_are_not_operations_even_in_preview() {
    let mut cfg = config();
    cfg.preview = true;
    denied(decide(&request("GET", "/api/runners"), &cfg, USER), 404);
    let mut req = request("POST", "/api/runners/mac/directories");
    req.origin = Some(WEB.into());
    denied(decide(&req, &cfg, USER), 405);
    for (verb, path) in [
        ("POST", "/admin/sessions/import"),
        ("POST", "/admin/import/adopt/"),
        ("POST", "/admin/import/other"),
        ("DELETE", "/admin/runners/mac"),
        ("PUT", "/admin/test/runners/mac/pin"),
    ] {
        denied(decide(&request(verb, path), &cfg, OWNER), 403);
    }
    assert_eq!(
        serde_json::to_value(Admin::ImportSession { adopt: false }).unwrap(),
        serde_json::json!({"kind": "importSession"})
    );
    assert_eq!(
        serde_json::to_value(Admin::ImportSession { adopt: true }).unwrap(),
        serde_json::json!({"kind": "importSession", "adopt": true})
    );
}

#[test]
fn method_and_precondition_ordering() {
    for (verb, path, allow) in [
        ("OPTIONS", "/", "GET, HEAD"),
        ("POST", "/api/settings", "GET, HEAD, PUT"),
        ("PUT", "/api/gateway/status", "GET, HEAD, POST"),
        ("HEAD", "/api/runners/mac/dirs", "POST"),
        ("GET", "/api/sessions/s/processes", "POST"),
        ("POST", "/api/gateway/accounts", "GET, HEAD"),
        ("GET", "/api/runners/mac/folder", "POST"),
        ("POST", "/api/projects", "GET, HEAD"),
        ("GET", "/api/gateway/sign-in/poll", "POST"),
        (
            "GET",
            "/api/projects/00000000-0000-4000-8000-0000000000a1",
            "PUT, DELETE",
        ),
    ] {
        let req = request(verb, path);
        assert_eq!(
            denied(decide(&req, &config(), |_| None), 405)["allow"],
            allow
        );
    }
    let req = request("GET", "/admin/runners/mac/unpair");
    denied(decide(&req, &config(), USER), 403);
    assert_eq!(
        denied(decide(&req, &config(), OWNER), 405)["allow"],
        "POST, DELETE"
    );
    for path in ["/admin/import", "/admin/import/adopt"] {
        let req = request("GET", path);
        denied(decide(&req, &config(), USER), 403);
        assert_eq!(denied(decide(&req, &config(), OWNER), 405)["allow"], "POST");
    }
    let mut req = request("PUT", "/api/settings");
    req.origin = Some(WEB.into());
    assert!(matches!(
        decide(&req, &config(), |_| None),
        Decision::Authenticate {
            role: AuthRole::User
        }
    ));
    for outcome in [AuthOutcome::Forbidden, AuthOutcome::Unauthenticated] {
        denied(decide(&req, &config(), |_| Some(outcome)), 403);
    }
    denied(decide(&req, &config(), USER), 428);
    for tag in [
        "*",
        "W/\"7\"",
        "7",
        "\"03\"",
        "\"\"",
        "\"123456789012345678901\"",
    ] {
        req.if_match = Some(tag.into());
        denied(decide(&req, &config(), USER), 428);
    }
    assert_eq!(
        revision("\"18446744073709551615\""),
        Some("18446744073709551615")
    );
    denied(
        decide(&request("PUT", "/admin/settings"), &config(), OWNER),
        428,
    );
}

#[test]
fn transport_and_configuration_fail_closed_before_authentication() {
    let mut req = request("GET", "/");
    let mut cfg = config();
    cfg.user_configured = false;
    denied(decide(&req, &cfg, |_| None), 503);
    cfg.owner_configured = false;
    denied(
        decide(&request("GET", "/admin/settings"), &cfg, |_| None),
        503,
    );
    cfg = config();
    req.origin = Some(format!("{WEB}/"));
    denied(decide(&req, &cfg, |_| None), 403);
    req.origin = None;
    req.host = Some("web.example.test:443".into());
    denied(decide(&req, &cfg, |_| None), 403);
    req.host = None;
    for origin in [
        "https://other.test",
        "http://web.example.test",
        "https://web.example.test/",
        "https://x@web.example.test",
    ] {
        req.target_origin = origin.into();
        denied(decide(&req, &cfg, |_| None), 403);
    }
    cfg.loopback = true;
    cfg.web_origin = "http://127.0.0.1:8788".into();
    req.target_origin.clone_from(&cfg.web_origin);
    assert!(matches!(
        decide(&req, &cfg, USER),
        Decision::Admitted { .. }
    ));
    req.path = "/admin/settings".into();
    req.target_origin = "http://localhost:8788".into();
    denied(decide(&req, &cfg, OWNER), 403);
    cfg.web_origin = "http://other.test:8788".into();
    req.target_origin.clone_from(&cfg.web_origin);
    denied(decide(&req, &cfg, OWNER), 403);
}

#[test]
fn wire_requires_exact_upgrade_and_private_ticket() {
    let mut req = request("GET", "/wire");
    denied(decide(&req, &config(), USER), 403);
    req.upgrade = Some("WebSocket".into());
    denied(decide(&req, &config(), USER), 403);
    req.origin = Some(WEB.into());
    denied(decide(&req, &config(), OWNER), 403);
    assert!(matches!(
        decide(&req, &config(), USER),
        Decision::Admitted {
            route: IngressRoute::BrowserWireUpgrade,
            ..
        }
    ));
    req.query = true;
    denied(decide(&req, &config(), USER), 403);
    req.query = false;
    req.method = "HEAD".into();
    denied(decide(&req, &config(), USER), 403);
    req.method = "GET".into();
    req.upgrade = Some("h2c".into());
    denied(decide(&req, &config(), USER), 403);
    req.upgrade = Some("websocket".into());
    let id = uuid::Uuid::from_u128(0xabc).to_string();
    req.path = format!("/wire/{id}");
    denied(decide(&req, &config(), USER), 403);
    assert_eq!(
        wire_upgrade(&id),
        Some(format!("https://home.invalid/wire/{id}"))
    );
    for invalid in [
        id.to_uppercase(),
        id.replace('-', ""),
        format!("{id}?"),
        format!("{id}/.."),
        String::new(),
    ] {
        assert!(wire_upgrade(&invalid).is_none());
    }
}

#[test]
fn malformed_segments_never_fall_back_to_assets() {
    for path in ["//evil.com/x", "/assets//index.html"] {
        denied(decide(&request("GET", path), &config(), USER), 400);
    }
    for part in [
        "..", ".", "%2e%2E", "a%2fb", "a%5Cb", "a%252fb", "a%00", "a\n", "a%ff", "a%",
    ] {
        for path in [
            format!("/api/gateway/account/{part}"),
            format!("/api/sessions/{part}/files/list"),
            format!("/api/runners/{part}/dirs"),
        ] {
            denied(decide(&request("GET", &path), &config(), USER), 404);
        }
        denied(
            decide(
                &request("GET", &format!("/admin/sessions/{part}/export")),
                &config(),
                OWNER,
            ),
            403,
        );
        denied(
            decide(&request("GET", &format!("/assets/{part}")), &config(), USER),
            400,
        );
    }
    for path in [
        "/api/unknown",
        "/api/gateway/account/a/b/c",
        "/api/sessions/a/files/write",
    ] {
        let mut req = request("GET", path);
        denied(decide(&req, &config(), USER), 404);
        req.query = true;
        denied(decide(&req, &config(), USER), 403);
    }
}

#[test]
fn cookie_endpoints_are_opt_in_and_same_origin_only() {
    let mut req = request("POST", "/auth/login");
    denied(decide(&req, &config(), USER), 405);
    let mut cfg = config();
    cfg.cookie_auth = true;
    for path in ["/auth/login", "/auth/logout"] {
        for verb in ["GET", "HEAD", "PUT", "DELETE"] {
            let headers = denied(decide(&request(verb, path), &cfg, |_| None), 405);
            assert_eq!(headers["allow"], "POST");
        }
    }
    denied(decide(&req, &cfg, USER), 403);
    req.origin = Some(WEB.into());
    denied(decide(&req, &cfg, USER), 415);
    req.content_type = Some("application/json; charset=utf-8".into());
    assert!(matches!(decide(&req, &cfg, |_| None), Decision::AuthLogin));
    req.path = "/auth/logout".into();
    assert!(matches!(decide(&req, &cfg, |_| None), Decision::AuthLogout));
    req.sec_fetch_site = Some("cross-site".into());
    denied(decide(&req, &cfg, USER), 403);
}

#[test]
fn only_a_signed_out_browser_of_a_cookie_host_with_assets_gets_the_sign_in_page() {
    let signed_out = |_| Some(AuthOutcome::Unauthenticated);
    let mut cfg = config();
    cfg.cookie_auth = true;
    for (path, page) in [("/", false), ("/auth/sign-in.js", true)] {
        for verb in ["GET", "HEAD"] {
            assert!(matches!(
                decide(&request(verb, path), &cfg, signed_out),
                Decision::SignIn { script } if script == page
            ));
        }
        let forbidden = |_| Some(AuthOutcome::Forbidden);
        denied(decide(&request("GET", path), &cfg, forbidden), 403);
        let mut worker = request("GET", path);
        worker.service_worker = Some("script".into());
        denied(decide(&worker, &cfg, signed_out), 403);
        let mut foreign = request("GET", path);
        foreign.origin = Some("https://other.test".into());
        denied(decide(&foreign, &cfg, signed_out), 403);
        // Signed in, both paths are the web build's.
        assert!(matches!(
            decide(&request("GET", path), &cfg, USER),
            Decision::Admitted { route: IngressRoute::StaticAsset(plan), .. } if plan.path == path
        ));
        // A host without a web build, and Cloudflare, which has no cookies.
        for (cookie_auth, assets) in [(true, false), (false, true)] {
            let cfg = IngressConfig {
                cookie_auth,
                assets,
                ..config()
            };
            denied(decide(&request("GET", path), &cfg, signed_out), 403);
        }
    }
    for path in [
        "/index.html",
        "/auth",
        "/auth/",
        "/auth/sign-in",
        "/api/settings",
        "/admin/settings",
    ] {
        denied(decide(&request("GET", path), &cfg, signed_out), 403);
    }
}

#[test]
fn asset_and_worker_headers_and_redirects() {
    let mut req = request("GET", "/app/file%20name");
    req.query = true;
    let mut cfg = config();
    cfg.assets = false;
    denied(decide(&req, &cfg, USER), 404);
    let Decision::Admitted {
        route: IngressRoute::StaticAsset(plan),
        ..
    } = decide(&req, &config(), USER)
    else {
        panic!()
    };
    assert_eq!(plan.security_headers, security_headers());
    assert_eq!(
        plan.security_headers["content-security-policy"],
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; require-trusted-types-for 'script'; trusted-types svelte-trusted-html plak-service-worker; frame-ancestors 'none'; form-action 'none'; object-src 'none'; base-uri 'none'"
    );
    assert_eq!(plan.security_headers["cache-control"], "private, no-store");
    assert_eq!(plan.security_headers["x-content-type-options"], "nosniff");
    assert!(!plan.forward.contains(&"cookie"));
    for target in [
        None,
        Some("https://other.test/"),
        Some("https://x@web.example.test/"),
        Some("blob:https://web.example.test/x"),
    ] {
        assert!(matches!(
            asset_response(WEB, false, 302, target, ""),
            AssetResponse::Missing
        ));
    }
    let AssetResponse::Serve { location, retain } = asset_response(WEB, false, 308, Some(WEB), "")
    else {
        panic!()
    };
    assert_eq!(location, Some(format!("{WEB}/")));
    assert!(!retain.contains(&"set-cookie"));
    assert!(!retain_home_header("Set-Cookie"));
    assert!(!retain_home_header("Access-Control-Allow-Origin"));
    assert!(retain_home_header("ETag"));
    req.service_worker = Some("script".into());
    let Decision::Admitted {
        route: IngressRoute::StaticAsset(worker),
        ..
    } = decide(&req, &config(), USER)
    else {
        panic!()
    };
    assert!(worker.kill);
    assert_eq!(worker.forward, ["accept-encoding"]);
    let AssetResponse::Kill { headers, body } = asset_response(WEB, true, 200, None, "text/html")
    else {
        panic!()
    };
    assert_eq!(headers["clear-site-data"], "\"cache\", \"storage\"");
    assert!(body.contains("unregister()"));
    assert!(matches!(
        asset_response(WEB, true, 200, None, "text/javascript; charset=utf-8"),
        AssetResponse::Serve { .. }
    ));
}
