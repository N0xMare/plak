use std::collections::BTreeMap;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};

use plakous::gateway::protocol::UuidText;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse, DisableTarget, LoginPhase};
use plakous::gateway::protocol::call;
use plakous::gateway::protocol::facts::{FactsReply, FactsRequest};
use plakous::gateway::protocol::refusal::{GatewayRefusal, RefusalBody};
use plakous::gateway::protocol::scope::{CallerId, CallerKey, ScopeSet, SourceNet};
use plakous::gateway::protocol::{
    Endpoint, GatewayAccount, KEY_HEADER, PROTOCOL_VERSION, VERSIONS_PATH,
};
use plakous::gateway::server::Peer as ServerPeer;

use super::accounts::GatewayAccounts;
use super::auth::Peer;
use super::callers::Callers;
use super::dispatch::{self, GatewayState};
use super::flags::Flags;
use super::server_config::ServerConfig;
use super::worker::AccountWorker;
use plakd_accounts::home::{AccountHome, SecretHome as _};

mod account_limit;
mod adoption;
pub(crate) mod fixture;
pub(crate) mod gateway_seed;
mod key_check;
mod login;
mod mcp_custody;
mod openai_compat;
mod resume;

pub(crate) fn home() -> (tempfile::TempDir, AccountHome) {
    let dir = tempfile::tempdir().unwrap();
    let paths = AccountHome::new(dir.path().join("plak"));
    std::fs::create_dir_all(paths.home()).unwrap();
    std::fs::set_permissions(paths.home(), std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, paths)
}

pub(crate) fn state_for(paths: &AccountHome) -> Arc<GatewayState> {
    state_with(paths, "")
}

/// A gateway state whose `gateway.toml` adds `settings`.
pub(crate) fn state_with(paths: &AccountHome, settings: &str) -> Arc<GatewayState> {
    let socket = paths.home().join("gateway.sock");
    let state_root = paths.home().join("state");
    std::fs::create_dir_all(&state_root).unwrap();
    let text = format!(
        "socket = \"{}\"\nstate_root = \"{}\"\n{settings}",
        socket.display(),
        state_root.display(),
    );
    let config = ServerConfig::parse(paths, &text).unwrap();
    let instance = UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap();
    let account_limit = super::account_limit::AccountLimit::for_config(&config);
    let audit = open_audit(paths);
    let accounts = open_accounts_with(&config, paths, &instance, Arc::clone(&audit));
    // The worker thread detaches; it ends when the state drops its queue.
    let (accounts, _thread) =
        AccountWorker::start(accounts, Arc::new(super::holder::HolderLock::vacant())).unwrap();
    Arc::new(GatewayState {
        instance: instance.clone(),
        config,
        callers: Mutex::new(Callers::load(&super::server_config::callers_path(paths)).unwrap()),
        flags: Mutex::new(Flags::load(&super::server_config::flags_path(paths)).unwrap()),
        audit,
        accounts,
        inflight: std::sync::atomic::AtomicU32::new(0),
        caller_inflight: Mutex::new(std::collections::HashMap::new()),
        draining: std::sync::atomic::AtomicBool::new(false),
        listeners: Mutex::new(Vec::new()),
        shutdown: tokio::sync::Notify::new(),
        next_relay_id: std::sync::atomic::AtomicU64::new(1),
        relays: Mutex::new(std::collections::HashMap::new()),
        account_limit,
    })
}

/// The accounts of a gateway serving `paths` with no `gateway.toml` tables.
pub(crate) fn open_accounts(paths: &AccountHome) -> GatewayAccounts {
    let state_root = paths.home().join("state");
    std::fs::create_dir_all(&state_root).unwrap();
    let text = format!(
        "socket = \"{}\"\nstate_root = \"{}\"\n",
        paths.home().join("gateway.sock").display(),
        state_root.display(),
    );
    let config = ServerConfig::parse(paths, &text).unwrap();
    let instance = UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap();
    open_accounts_with(&config, paths, &instance, open_audit(paths))
}

fn open_audit(paths: &AccountHome) -> Arc<super::audit::Audit> {
    let dir = super::server_config::audit_dir(paths);
    Arc::new(super::audit::Audit::open(dir, 30, None).unwrap())
}

/// The accounts are built off any test runtime: their executor is one.
fn open_accounts_with(
    config: &ServerConfig,
    paths: &AccountHome,
    instance: &UuidText,
    audit: Arc<super::audit::Audit>,
) -> GatewayAccounts {
    let (config, paths, instance) = (config.clone(), paths.clone(), instance.clone());
    std::thread::spawn(move || GatewayAccounts::open(&config, paths, instance, audit).unwrap())
        .join()
        .unwrap()
}

/// One buffered call as a test writes it.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// What the listener would answer: the reply with 200, or the refusal's
/// status and body.
pub(crate) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Serves one call through the product gateway the listener runs, in the
/// relay server's order: authenticate, answer `/versions`, check the
/// endpoint and method, then [`GatewayService::call`].
pub(crate) fn handle(state: &Arc<GatewayState>, peer: &Peer, request: &Request) -> Response {
    use plakous::gateway::server::GatewayService as _;
    // Test states keep the listener's socket in the account home.
    let home = AccountHome::new(state.config.socket.parent().unwrap().to_path_buf());
    let gateway = super::product::ProductGateway::new(&home, Arc::clone(state));
    let peer = match peer.address {
        Some(address) => ServerPeer::Tcp(std::net::SocketAddr::new(address, 0)),
        None => ServerPeer::Unix {
            same_user: peer.uid_matches,
        },
    };
    let key = request.headers.get(KEY_HEADER).map(String::as_bytes);
    let answer = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let principal = gateway.authenticate(&peer, key)?;
                        if request.path == VERSIONS_PATH && request.method == "GET" {
                            return Ok(Vec::new());
                        }
                        let (version, endpoint) = Endpoint::parse(&request.path)
                            .filter(|_| request.method == "POST")
                            .ok_or(GatewayRefusal::EnvelopeInvalid {})?;
                        gateway
                            .call(&principal, version, endpoint, &request.body)
                            .await
                    })
            })
            .join()
            .unwrap()
    });
    match answer {
        Ok(body) => Response { status: 200, body },
        Err(gateway_error) => Response {
            status: gateway_error.http_status(),
            body: serde_json::to_vec(&RefusalBody { gateway_error }).unwrap(),
        },
    }
}

fn request(method: &str, path: &str, key: Option<&str>, body: Vec<u8>) -> Request {
    let mut headers = BTreeMap::new();
    if let Some(key) = key {
        headers.insert(KEY_HEADER.to_owned(), key.to_owned());
    }
    Request {
        method: method.to_owned(),
        path: path.to_owned(),
        headers,
        body,
    }
}

fn local() -> Peer {
    Peer {
        uid_matches: true,
        address: None,
    }
}

fn tcp(ip: &str) -> Peer {
    Peer {
        uid_matches: false,
        address: Some(ip.parse::<IpAddr>().unwrap()),
    }
}

fn refusal(response: &Response) -> GatewayRefusal {
    serde_json::from_slice::<RefusalBody>(&response.body)
        .unwrap()
        .gateway_error
}

fn admin(
    state: &Arc<GatewayState>,
    peer: &Peer,
    key: Option<&str>,
    request_body: &AdminRequest,
) -> AdminResponse {
    let body = call::encode(request_body).unwrap();
    let response = handle(
        state,
        peer,
        &request("POST", &Endpoint::Admin.path(PROTOCOL_VERSION), key, body),
    );
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    call::decode(&response.body).unwrap()
}

#[test]
fn tcp_without_a_key_is_a_uniform_401() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let response = handle(
        &state,
        &tcp("127.0.0.1"),
        &request("GET", "/versions", None, Vec::new()),
    );
    assert_eq!(response.status, 401);
    assert!(matches!(
        refusal(&response),
        GatewayRefusal::Unauthenticated {}
    ));
    let text = String::from_utf8(response.body).unwrap();
    assert!(!text.contains("secret"));
}

#[test]
fn a_key_from_outside_its_source_is_unauthenticated() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let issued = admin(
        &state,
        &local(),
        None,
        &AdminRequest::CallerAdd {
            caller: CallerId::new("host").unwrap(),
            scopes: ScopeSet::parse("relay:*").unwrap(),
            sources: vec![SourceNet::parse("10.0.0.0/8").unwrap()],
        },
    );
    let AdminResponse::CallerKeyIssued { key, .. } = issued else {
        panic!("expected a key");
    };
    let response = handle(
        &state,
        &tcp("127.0.0.1"),
        &request("GET", "/versions", Some(key.expose()), Vec::new()),
    );
    assert_eq!(response.status, 401);
    assert!(matches!(
        refusal(&response),
        GatewayRefusal::Unauthenticated {}
    ));
}

#[test]
fn relay_scope_cannot_disable_and_admin_scope_can() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let relay = mint(&state, "relay-only", "relay:*", "127.0.0.1");
    let admin_key = mint(&state, "admin-one", "relay:*,admin:*", "127.0.0.1");
    let denied = handle(
        &state,
        &tcp("127.0.0.1"),
        &request(
            "POST",
            &Endpoint::Admin.path(3),
            Some(&relay),
            call::encode(&AdminRequest::Disable {
                target: DisableTarget::All {},
                cut: false,
            })
            .unwrap(),
        ),
    );
    assert_eq!(denied.status, 403);
    assert!(matches!(refusal(&denied), GatewayRefusal::ScopeDenied {}));
    let disabled = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&admin_key),
        &AdminRequest::Disable {
            target: DisableTarget::All {},
            cut: true,
        },
    );
    assert!(matches!(disabled, AdminResponse::Disabled {}));
    let blocked = handle(
        &state,
        &tcp("127.0.0.1"),
        &request("GET", "/versions", Some(&admin_key), Vec::new()),
    );
    assert_eq!(blocked.status, 503);
    assert!(matches!(
        refusal(&blocked),
        GatewayRefusal::GatewayDisabled {}
    ));
}

#[test]
fn enable_drain_and_caller_management_are_local_admin_only() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let admin_key = mint(&state, "admin-two", "relay:*,admin:*", "127.0.0.1");
    let enable = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&admin_key),
        &AdminRequest::Enable {
            target: DisableTarget::All {},
        },
    );
    assert!(matches!(
        enable,
        AdminResponse::Refused {
            refusal: plakous::gateway::protocol::admin::AdminRefusal::LocalAdminRequired {}
        }
    ));
    let enabled = admin(
        &state,
        &local(),
        None,
        &AdminRequest::Enable {
            target: DisableTarget::All {},
        },
    );
    assert!(matches!(enabled, AdminResponse::Enabled {}));
}

#[test]
fn caller_keys_are_stored_hashed_and_ids_are_not_reused() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let issued = admin(
        &state,
        &local(),
        None,
        &AdminRequest::CallerAdd {
            caller: CallerId::new("edge").unwrap(),
            scopes: ScopeSet::parse("relay:*").unwrap(),
            sources: vec![SourceNet::parse("127.0.0.1").unwrap()],
        },
    );
    let AdminResponse::CallerKeyIssued { key, .. } = issued else {
        panic!("key");
    };
    let stored = std::fs::read_to_string(super::server_config::callers_path(&paths)).unwrap();
    assert!(!stored.contains(key.expose()));
    assert!(stored.contains("secret_sha256"));
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::CallerRemove {
            caller: CallerId::new("edge").unwrap(),
        },
    );
    let again = admin(
        &state,
        &local(),
        None,
        &AdminRequest::CallerAdd {
            caller: CallerId::new("edge").unwrap(),
            scopes: ScopeSet::parse("relay:*").unwrap(),
            sources: vec![SourceNet::parse("127.0.0.1").unwrap()],
        },
    );
    assert!(matches!(
        again,
        AdminResponse::Refused {
            refusal: plakous::gateway::protocol::admin::AdminRefusal::CallerExists {}
        }
    ));
    let rotated_missing = admin(
        &state,
        &local(),
        None,
        &AdminRequest::CallerRotate {
            caller: CallerId::new("missing").unwrap(),
        },
    );
    assert!(matches!(
        rotated_missing,
        AdminResponse::Refused {
            refusal: plakous::gateway::protocol::admin::AdminRefusal::CallerUnknown {}
        }
    ));
}

#[test]
fn kill_switch_is_per_account_and_per_caller() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "reader", "relay:*", "127.0.0.1");
    let codex = GatewayAccount::new("codex").unwrap();
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::KeySet {
            account: codex.clone(),
            secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                "not-a-real-key".to_owned(),
            ))
            .unwrap(),
        },
    );
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::Disable {
            target: DisableTarget::Account {
                account: codex.clone(),
            },
            cut: false,
        },
    );
    let facts = handle(
        &state,
        &tcp("127.0.0.1"),
        &request(
            "POST",
            &Endpoint::Facts.path(3),
            Some(&key),
            call::encode(&FactsRequest {
                accounts: vec![codex],
            })
            .unwrap(),
        ),
    );
    assert_eq!(facts.status, 503);
    assert!(matches!(
        refusal(&facts),
        GatewayRefusal::AccountDisabled {}
    ));
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::Disable {
            target: DisableTarget::Caller {
                caller: CallerId::new("reader").unwrap(),
            },
            cut: false,
        },
    );
    let blocked = handle(
        &state,
        &tcp("127.0.0.1"),
        &request(
            "POST",
            &Endpoint::Admin.path(3),
            Some(&key),
            call::encode(&AdminRequest::List {}).unwrap(),
        ),
    );
    assert_eq!(blocked.status, 403);
}

#[test]
fn audit_records_metadata_and_not_the_secret() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let secret = "super-secret-value";
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::KeySet {
            account: GatewayAccount::new("openai").unwrap(),
            secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                secret.to_owned(),
            ))
            .unwrap(),
        },
    );
    state.audit.flush();
    let lines =
        super::audit::read_lines(&super::server_config::audit_dir(&paths), None, None).unwrap();
    assert_ne!(lines.len(), 0);
    let joined = lines.join("\n");
    assert!(!joined.contains(secret));
    assert!(joined.contains("\"verb\":\"key_set\""));
    assert!(joined.contains("\"caller\":\"local-admin\""));
    assert!(!joined.contains("\"upstream_failure\""));
}

#[tokio::test]
async fn custodied_facts_audit_includes_time_since_authentication() {
    use plakous::gateway::server::GatewayService as _;
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let gateway = super::product::ProductGateway::new(&paths, Arc::clone(&state));
    let principal = gateway
        .authenticate(&ServerPeer::Unix { same_user: true }, None)
        .unwrap();
    let body = call::encode(&FactsRequest {
        accounts: vec![GatewayAccount::new("openai").unwrap()],
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    gateway
        .call(&principal, 3, Endpoint::Facts, &body)
        .await
        .unwrap();
    state.audit.flush();
    let lines =
        super::audit::read_lines(&super::server_config::audit_dir(&paths), None, None).unwrap();
    let entry: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert!(entry["duration_ms"].as_u64().unwrap() >= 5);
}

#[tokio::test]
async fn upstream_failure_audit_appends_only_closed_transport_fields() {
    use plakous::gateway::server::{GatewayService, RelayOutcome, RelayRecord};
    use plakous::gateway::{GatewayEndpoint, RelayCallError, RelayClient};

    let (_dir, paths) = home();
    let state = state_for(&paths);
    let gateway = super::product::ProductGateway::new(&paths, Arc::clone(&state));
    let client =
        RelayClient::new(GatewayEndpoint::Unix(state.config.socket.clone()), None).unwrap();
    let RelayCallError::Transport(failure) = client
        .version(&RelayClient::call_control())
        .await
        .unwrap_err()
    else {
        panic!("expected an unsent connect failure");
    };
    gateway.audit(RelayRecord {
        account: None,
        operation: None,
        label: None,
        upstream: None,
        method: None,
        upstream_status: None,
        bytes_up: 0,
        bytes_down: 0,
        duration: std::time::Duration::ZERO,
        outcome: RelayOutcome::UpstreamFailed(failure.transmission()),
        upstream_failure: Some(failure),
    });
    state.audit.flush();
    let lines =
        super::audit::read_lines(&super::server_config::audit_dir(&paths), None, None).unwrap();
    let entry: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(entry["gateway_error"], "upstream_failed");
    assert_eq!(
        entry["upstream_failure"],
        serde_json::json!({
            "connection_use": "fresh",
            "idle_age_ms": null,
            "http_version": null,
            "request_body_bytes_written": 0,
            "error_class": "not_found",
            "tls_alert": null,
            "http2_reason": null,
        })
    );
}

/// A login the local administrator starts reaches the account store, which
/// refuses another notice revision before any provider call.
#[test]
fn a_login_start_reaches_the_store_and_its_refusal_is_audited() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let started = admin(
        &state,
        &local(),
        None,
        &AdminRequest::LoginStart {
            account: GatewayAccount::new("codex").unwrap(),
            notice_revision: plakous::gateway::protocol::BoundedText::new("notice").unwrap(),
            replace_newer: false,
        },
    );
    assert_eq!(
        started,
        AdminResponse::Refused {
            refusal: plakous::gateway::protocol::admin::AdminRefusal::NoticeMismatch {}
        }
    );
    state.audit.flush();
    let lines = super::audit::read_lines(&super::server_config::audit_dir(&paths), None, None)
        .unwrap()
        .join("\n");
    assert!(lines.contains("\"login_start\""), "{lines}");
    assert!(lines.contains("notice_mismatch"), "{lines}");
}

#[test]
fn account_verbs_run_end_to_end_on_the_store() {
    use plakous::gateway::protocol::admin::AdminRefusal;
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let account = GatewayAccount::new("openai/fixture").unwrap();
    let local_admin = |request: AdminRequest| admin(&state, &local(), None, &request);
    assert!(matches!(
        local_admin(AdminRequest::KeySet {
            account: account.clone(),
            secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                "fixture".to_owned(),
            ))
            .unwrap(),
        }),
        AdminResponse::Changed { .. }
    ));
    let AdminResponse::Accounts { accounts } = local_admin(AdminRequest::List {}) else {
        panic!("list");
    };
    assert!(accounts.iter().any(|item| item == &account));
    let AdminResponse::Status { rows } = local_admin(AdminRequest::Status {
        accounts: vec![account.clone()],
    }) else {
        panic!("status");
    };
    assert_eq!(
        rows[0].facts.credential.status,
        plakous::gateway::protocol::facts::CredentialStatus::Ready
    );
    assert!(matches!(
        local_admin(AdminRequest::Allowance {
            account: account.clone(),
        }),
        AdminResponse::Allowance { .. }
    ));
    // An API key has no login to log out of.
    assert_eq!(
        local_admin(AdminRequest::Logout {
            account: account.clone(),
            mode: plakous::gateway::protocol::admin::LogoutMode::Local,
        }),
        AdminResponse::Refused {
            refusal: AdminRefusal::WrongAccountClass {}
        }
    );
    assert!(matches!(
        local_admin(AdminRequest::Remove {
            account: account.clone(),
        }),
        AdminResponse::Changed { .. }
    ));
    let AdminResponse::Accounts { accounts } = local_admin(AdminRequest::List {}) else {
        panic!("list");
    };
    assert!(!accounts.contains(&account));
    let facts = handle(
        &state,
        &local(),
        &request(
            "POST",
            &Endpoint::Facts.path(3),
            None,
            call::encode(&FactsRequest {
                accounts: vec![GatewayAccount::new("unknown").unwrap()],
            })
            .unwrap(),
        ),
    );
    assert_eq!(facts.status, 404);
    assert_eq!(refusal(&facts), GatewayRefusal::AccountUnknown {});
}

#[test]
fn an_authenticated_relay_is_refused_internal_without_an_upstream() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let response = handle(
        &state,
        &local(),
        &request("POST", &Endpoint::Relay.path(3), None, Vec::new()),
    );
    assert_eq!(response.status, 422);
    assert!(matches!(
        refusal(&response),
        GatewayRefusal::EnvelopeInvalid {}
    ));
}

#[test]
fn saturation_and_drain_block_facts_but_keep_local_admin_available() {
    use std::sync::atomic::Ordering;
    let fixture = KillFixture::new();
    let state = &fixture.state;
    state
        .inflight
        .store(state.config.max_inflight, Ordering::Relaxed);
    assert_eq!(fixture.remote_facts(), 503);
    assert_eq!(fixture.facts(&local(), None).status, 503);
    for verb in [
        AdminRequest::Refresh {
            account: GatewayAccount::new("codex").unwrap(),
        },
        AdminRequest::Allowance {
            account: GatewayAccount::new("claude").unwrap(),
        },
        AdminRequest::CallerList {},
    ] {
        let response = handle(
            state,
            &local(),
            &request(
                "POST",
                &Endpoint::Admin.path(3),
                None,
                dispatch::encode(&verb).unwrap(),
            ),
        );
        assert!(matches!(refusal(&response), GatewayRefusal::Busy { .. }));
    }
    assert!(matches!(
        fixture.local(&AdminRequest::Disable {
            target: DisableTarget::All {},
            cut: true
        }),
        AdminResponse::Disabled {}
    ));
    assert!(matches!(
        fixture.local(&AdminRequest::Enable {
            target: DisableTarget::All {}
        }),
        AdminResponse::Enabled {}
    ));
    let drained = fixture.local(&AdminRequest::Drain {});
    assert!(matches!(drained, AdminResponse::Draining {}));
    assert_eq!(
        state.inflight.load(Ordering::Relaxed),
        state.config.max_inflight
    );
    state.inflight.store(0, Ordering::Relaxed);
    assert!(matches!(
        fixture.local(&AdminRequest::Status {
            accounts: Vec::new()
        }),
        AdminResponse::Status { .. }
    ));
    let response = fixture.facts(&local(), None);
    assert_eq!(response.status, 503);
    assert!(matches!(refusal(&response), GatewayRefusal::Busy { .. }));
}

#[test]
fn a_non_tailnet_tcp_address_is_refused_unless_opted_in() {
    assert!(super::address::parse("tcp:192.0.2.10:9", false).is_err());
    assert!(super::address::parse("tcp:192.0.2.10:9", true).is_ok());
    assert!(super::address::parse("tcp:0.0.0.0:9", true).is_err());
    assert!(super::address::parse("tcp:100.64.1.2:9", false).is_ok());
}

fn mint(state: &Arc<GatewayState>, id: &str, scopes: &str, source: &str) -> String {
    let issued = admin(
        state,
        &local(),
        None,
        &AdminRequest::CallerAdd {
            caller: CallerId::new(id).unwrap(),
            scopes: ScopeSet::parse(scopes).unwrap(),
            sources: vec![SourceNet::parse(source).unwrap()],
        },
    );
    let AdminResponse::CallerKeyIssued { key, .. } = issued else {
        panic!("mint");
    };
    let text = key.expose().to_string();
    assert!(CallerKey::parse(&text).is_ok());
    text
}

/// A gateway with one signed-in fixture account, an admin caller, and a
/// facts call for that account from `peer`.
struct KillFixture {
    _dir: tempfile::TempDir,
    state: Arc<GatewayState>,
    key: String,
    account: GatewayAccount,
}

impl KillFixture {
    fn new() -> Self {
        let (dir, paths) = home();
        let state = state_for(&paths);
        let key = mint(&state, "operator", "relay:*,admin:*", "127.0.0.1");
        let account = GatewayAccount::new("openai/fixture").unwrap();
        admin(
            &state,
            &local(),
            None,
            &AdminRequest::KeySet {
                account: account.clone(),
                secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                    "not-a-real-key".to_owned(),
                ))
                .unwrap(),
            },
        );
        Self {
            _dir: dir,
            state,
            key,
            account,
        }
    }

    fn facts(&self, peer: &Peer, key: Option<&str>) -> Response {
        handle(
            &self.state,
            peer,
            &request(
                "POST",
                &Endpoint::Facts.path(3),
                key,
                call::encode(&FactsRequest {
                    accounts: vec![self.account.clone()],
                })
                .unwrap(),
            ),
        )
    }

    fn remote_facts(&self) -> u16 {
        self.facts(&tcp("127.0.0.1"), Some(&self.key)).status
    }

    fn local(&self, call: &AdminRequest) -> AdminResponse {
        admin(&self.state, &local(), None, call)
    }

    fn raw(&self, peer: &Peer, key: Option<&str>, call: &AdminRequest) -> u16 {
        handle(
            &self.state,
            peer,
            &request(
                "POST",
                &Endpoint::Admin.path(3),
                key,
                call::encode(call).unwrap(),
            ),
        )
        .status
    }
}

#[test]
fn a_global_disable_keeps_the_local_administrators_enable_and_status() {
    let fixture = KillFixture::new();
    fixture.local(&AdminRequest::Disable {
        target: DisableTarget::All {},
        cut: false,
    });
    for (peer, key) in [
        (tcp("127.0.0.1"), Some(fixture.key.as_str())),
        (local(), None),
    ] {
        let blocked = fixture.facts(&peer, key);
        assert_eq!(blocked.status, 503);
        assert!(matches!(
            refusal(&blocked),
            GatewayRefusal::GatewayDisabled {}
        ));
    }
    assert!(matches!(
        fixture.local(&AdminRequest::CallerList {}),
        AdminResponse::Callers { .. }
    ));
    let status = AdminRequest::Status {
        accounts: Vec::new(),
    };
    assert!(matches!(
        fixture.local(&status),
        AdminResponse::Status { .. }
    ));
    // The local administrator's other verbs stay blocked, as does any caller.
    let key_clear = AdminRequest::KeyClear {
        account: fixture.account.clone(),
    };
    assert_eq!(fixture.raw(&local(), None, &key_clear), 503);
    assert_eq!(
        fixture.raw(&tcp("127.0.0.1"), Some(&fixture.key), &status),
        503
    );
    assert!(matches!(
        fixture.local(&AdminRequest::Enable {
            target: DisableTarget::All {}
        }),
        AdminResponse::Enabled {}
    ));
    assert_eq!(fixture.remote_facts(), 200, "relays resume after enable");
}

#[test]
fn the_local_administrator_clears_an_account_disable_and_drains_a_disabled_gateway() {
    let fixture = KillFixture::new();
    let account = || DisableTarget::Account {
        account: fixture.account.clone(),
    };
    fixture.local(&AdminRequest::Disable {
        target: account(),
        cut: false,
    });
    assert_eq!(fixture.remote_facts(), 503);
    assert!(matches!(
        fixture.local(&AdminRequest::Enable { target: account() }),
        AdminResponse::Enabled {}
    ));
    assert_eq!(fixture.remote_facts(), 200);
    fixture.local(&AdminRequest::Disable {
        target: DisableTarget::All {},
        cut: false,
    });
    assert!(matches!(
        fixture.local(&AdminRequest::Drain {}),
        AdminResponse::Draining {}
    ));
    assert!(
        fixture
            .state
            .draining
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[test]
fn disable_cut_ends_only_the_matching_relays_in_flight() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let first = GatewayAccount::new("openai").unwrap();
    let second = GatewayAccount::new("anthropic").unwrap();
    let relay = |principal: super::auth::Principal, account: &GatewayAccount| {
        let token = plakous::gateway::server::CancellationToken::new();
        let id = state
            .next_relay_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        state.relays.lock().unwrap().insert(
            id,
            dispatch::RelayCut {
                principal,
                account: account.clone(),
                token: token.clone(),
            },
        );
        token
    };
    let reader = super::auth::Principal::Caller(CallerId::new("reader").unwrap());
    let streaming = relay(reader.clone(), &first);
    let other_account = relay(super::auth::Principal::LocalAdmin, &second);
    let disable = |target: DisableTarget, cut: bool| {
        admin(
            &state,
            &local(),
            None,
            &AdminRequest::Disable { target, cut },
        )
    };
    disable(
        DisableTarget::Account {
            account: first.clone(),
        },
        false,
    );
    assert!(
        !streaming.is_cancelled(),
        "without --cut a streaming relay continues"
    );
    disable(
        DisableTarget::Account {
            account: first.clone(),
        },
        true,
    );
    assert!(streaming.is_cancelled());
    assert!(!other_account.is_cancelled());
    let by_caller = relay(reader, &second);
    disable(
        DisableTarget::Caller {
            caller: CallerId::new("reader").unwrap(),
        },
        true,
    );
    assert!(by_caller.is_cancelled());
    assert!(!other_account.is_cancelled());
    assert_sync_failure(
        &state,
        &AdminRequest::Disable {
            target: DisableTarget::All {},
            cut: true,
        },
    );
    assert!(other_account.is_cancelled());
    let mut flags = state.flags.lock().unwrap();
    assert!(flags.disabled_all());
    flags.enable_account(&first).unwrap();
    assert!(
        Flags::load(&super::server_config::flags_path(&paths))
            .unwrap()
            .disabled_all()
    );
}

/// `plakd gateway drain` ends the service under a global disable: the
/// service exits and releases the holder lock.
#[test]
fn a_globally_disabled_service_still_drains_and_exits() {
    let (_dir, paths) = home();
    std::fs::set_permissions(paths.home(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = paths.home().join("gw.sock");
    let state_root = paths.home().join("state");
    std::fs::create_dir_all(&state_root).unwrap();
    let config = ServerConfig::parse(
        &paths,
        &format!(
            "socket = \"{}\"\nstate_root = \"{}\"\n",
            socket.display(),
            state_root.display()
        ),
    )
    .unwrap();
    let gateway = super::service::Gateway::open_with(&paths, config).unwrap();
    let lock = super::holder::lock_path(&state_root);
    assert!(super::holder::is_busy(
        &super::holder::advertised_socket(&lock).unwrap_err()
    ));
    let served = std::thread::spawn(move || gateway.serve_foreground());
    // The path appears at bind, before the listener accepts.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while super::holder::advertised_socket(&lock)
        .ok()
        .flatten()
        .as_ref()
        != Some(&socket)
    {
        assert!(!served.is_finished() && std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_ok());
    let address = super::GatewayAddress::Unix(socket);
    let disabled: AdminResponse = super::client::admin(
        &address,
        &AdminRequest::Disable {
            target: DisableTarget::All {},
            cut: true,
        },
    )
    .unwrap();
    assert!(matches!(disabled, AdminResponse::Disabled {}));
    let drained: AdminResponse = super::client::admin(&address, &AdminRequest::Drain {}).unwrap();
    assert!(matches!(drained, AdminResponse::Draining {}));
    served.join().unwrap().unwrap();
    super::holder::HolderLock::try_acquire(&lock, super::holder::HolderMode::Exclusive)
        .expect("a drained service releases the holder lock");
}

#[test]
fn the_service_replaces_only_its_own_stale_socket() {
    let (_dir, paths) = home();
    std::fs::set_permissions(paths.home(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = paths.home().join("gw.sock");
    std::fs::write(&socket, "not a socket").unwrap();
    let state_root = paths.home().join("state");
    std::fs::create_dir_all(&state_root).unwrap();
    let config = ServerConfig::parse(
        &paths,
        &format!(
            "socket = \"{}\"\nstate_root = \"{}\"\n",
            socket.display(),
            state_root.display()
        ),
    )
    .unwrap();
    let gateway = super::service::Gateway::open_with(&paths, config).unwrap();
    let refused = gateway.serve_foreground().unwrap_err();
    assert!(refused.contains("not this user's socket"), "{refused}");
    assert_eq!(std::fs::read_to_string(&socket).unwrap(), "not a socket");
}

#[test]
fn audit_append_failures_are_counted_and_published_for_status() {
    let (_dir, paths) = home();
    let dir = super::server_config::audit_dir(&paths);
    let published = super::server_config::audit_failures_path(&paths);
    let audit = super::audit::Audit::open(
        dir.clone(),
        30,
        Some((published.clone(), "instance-a".into())),
    )
    .unwrap();
    assert_eq!(
        super::audit::published_failures(&published, "instance-a"),
        Some(0)
    );
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, "not a directory").unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| audit.record(&super::audit::AuditEvent::default()));
        }
    });
    drop(audit);
    assert_eq!(
        super::audit::published_failures(&published, "instance-a"),
        Some(8)
    );
    assert_eq!(
        super::audit::published_failures(&published, "instance-b"),
        None,
        "another instance's count is not this one's"
    );
}

#[test]
fn audit_since_is_an_instant_not_text() {
    let (_dir, paths) = home();
    let dir = super::server_config::audit_dir(&paths);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("2026-11-18.jsonl"),
        concat!(
            "{\"ts\":\"2026-11-18T09:00:00Z\",\"caller\":\"a\"}\n",
            "{\"ts\":\"2026-11-18T11:00:00.5Z\",\"caller\":\"b\"}\n",
        ),
    )
    .unwrap();
    let since = super::audit::parse_since("2026-11-18T10:00:00+00:00").unwrap();
    let lines = super::audit::read_lines(&dir, Some(since), None).unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("\"b\""));
    assert!(super::audit::parse_since("yesterday").is_err());
}

#[tokio::test]
async fn concurrent_identical_operation_and_attempt_relays_preserve_cut_inflight_and_audit() {
    use plakous::gateway::protocol::envelope::{ExpectedFence, RelayEnvelope, RelayLimits};
    use plakous::gateway::protocol::header::RequestHeader;
    use plakous::gateway::server::{
        GatewayService as _, Peer as ServerPeer, RelayOutcome, RelayRecord,
    };

    let (_dir, paths) = home();
    let state = state_for(&paths);
    let account = GatewayAccount::new("openai/h1-test").unwrap();
    plakd_accounts::secrets::set_api_key(
        &paths,
        account.as_str(),
        zeroize::Zeroizing::new("sk-test-h1-synthetic-key".to_owned()),
    )
    .unwrap();
    let key1 = mint(&state, "caller-one", "relay:*", "127.0.0.1");
    let key2 = mint(&state, "caller-two", "relay:*", "127.0.0.1");
    let gateway = super::product::ProductGateway::new(&paths, Arc::clone(&state));
    let peer = ServerPeer::Tcp("127.0.0.1:4000".parse().unwrap());
    let authed1 = gateway.authenticate(&peer, Some(key1.as_bytes())).unwrap();
    let authed2 = gateway.authenticate(&peer, Some(key2.as_bytes())).unwrap();

    // Fetch exact fence facts for the custodied account.
    let facts_body = call::encode(&FactsRequest {
        accounts: vec![account.clone()],
    })
    .unwrap();
    let facts_raw = gateway
        .call(&authed1, 2, Endpoint::Facts, &facts_body)
        .await
        .unwrap();
    let facts_reply: FactsReply = call::decode(&facts_raw).unwrap();
    let fact = &facts_reply.facts[0];
    let binding = fact.identity.as_ref().unwrap().account_binding.clone();
    let generation = fact.credential.generation.unwrap();

    let shared_op = UuidText::new("11111111-1111-4111-8111-111111111111".to_owned()).unwrap();
    let make_envelope = |url: &str| RelayEnvelope {
        account: account.clone(),
        operation: shared_op.clone(),
        attempt: 1,
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers: vec![RequestHeader::custodied("authorization").unwrap()],
        expected: ExpectedFence {
            account_binding: binding.clone(),
            generation,
        },
        limits: RelayLimits {
            head_timeout_ms: 5000,
            body_idle_timeout_ms: 5000,
            max_response_bytes: 1024 * 1024,
            max_chunk_bytes: 64 * 1024,
        },
        deadline_unix_ms: None,
        body_len: 0,
    };

    // Relay 1 starts and stays in flight.
    let admission1 = gateway.admit_relay(&authed1).unwrap();
    let env1 = make_envelope("https://api.openai.com/v1/responses");
    let injection1 = gateway.inject(&authed1, 2, &env1).await.unwrap();
    let token1 = {
        let relays = state.relays.lock().unwrap();
        assert_eq!(relays.len(), 1);
        relays.values().next().unwrap().token.clone()
    };

    // Relay 2a uses the IDENTICAL (operation, attempt) and fails fast (unpinned path).
    let fast_fail_admission = gateway.admit_relay(&authed2).unwrap();
    let fast_fail_env = make_envelope("https://api.openai.com/v1/unpinned-fast-fail");
    let err = gateway
        .inject(&authed2, 2, &fast_fail_env)
        .await
        .unwrap_err();
    assert_eq!(err, GatewayRefusal::UpstreamNotPinned {});
    drop(fast_fail_admission);
    gateway.audit_for(
        &authed2,
        RelayRecord {
            account: Some(account.clone()),
            operation: Some((shared_op.clone(), 1)),
            label: None,
            upstream: None,
            method: Some("POST".to_owned()),
            upstream_status: None,
            bytes_up: 0,
            bytes_down: 0,
            upstream_failure: None,
            duration: std::time::Duration::from_millis(1),
            outcome: RelayOutcome::Refused(err.code()),
        },
    );

    // Relay 2b also uses the IDENTICAL (operation, attempt), succeeds inject, and finishes fast.
    let fast_ok_admission = gateway.admit_relay(&authed2).unwrap();
    let fast_ok_injection = gateway.inject(&authed2, 2, &env1).await.unwrap();
    assert_eq!(state.relays.lock().unwrap().len(), 2);
    drop(fast_ok_injection);
    drop(fast_ok_admission);
    gateway.audit_for(
        &authed2,
        RelayRecord {
            account: Some(account.clone()),
            operation: Some((shared_op.clone(), 1)),
            label: None,
            upstream: Some((
                "https://api.openai.com".to_owned(),
                "/v1/responses".to_owned(),
            )),
            method: Some("POST".to_owned()),
            upstream_status: Some(200),
            bytes_up: 0,
            bytes_down: 10,
            upstream_failure: None,
            duration: std::time::Duration::from_millis(2),
            outcome: RelayOutcome::Complete,
        },
    );

    // Relay 1 MUST still be registered, uncut so far, and counted in flight.
    assert_eq!(state.relays.lock().unwrap().len(), 1);
    assert_eq!(state.inflight.load(std::sync::atomic::Ordering::Acquire), 1);
    assert!(!token1.is_cancelled());

    // `disable --cut` MUST still cancel Relay 1!
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::Disable {
            target: DisableTarget::Account {
                account: account.clone(),
            },
            cut: true,
        },
    );
    assert!(
        token1.is_cancelled(),
        "Relay 1 must still be cut after colliding Relay 2 finished"
    );

    // Relay 1 terminates: inflight, caller_inflight, and relays all return to 0.
    drop(injection1);
    drop(admission1);
    gateway.audit_for(
        &authed1,
        RelayRecord {
            account: Some(account.clone()),
            operation: Some((shared_op, 1)),
            label: None,
            upstream: Some((
                "https://api.openai.com".to_owned(),
                "/v1/responses".to_owned(),
            )),
            method: Some("POST".to_owned()),
            upstream_status: None,
            bytes_up: 0,
            bytes_down: 0,
            upstream_failure: None,
            duration: std::time::Duration::from_millis(5),
            outcome: RelayOutcome::Cut,
        },
    );
    assert_eq!(state.inflight.load(std::sync::atomic::Ordering::Acquire), 0);
    assert_eq!(
        state
            .caller_inflight
            .lock()
            .unwrap()
            .get("caller-one")
            .copied()
            .unwrap_or(0),
        0
    );
    assert_eq!(
        state
            .caller_inflight
            .lock()
            .unwrap()
            .get("caller-two")
            .copied()
            .unwrap_or(0),
        0
    );
    assert!(state.relays.lock().unwrap().is_empty());

    state.audit.flush();
    // Audit lines must record real callers, never "unknown".
    let lines =
        super::audit::read_lines(&super::server_config::audit_dir(&paths), None, None).unwrap();
    let relay_lines: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("\"verb\":\"relay\""))
        .collect();
    assert_eq!(relay_lines.len(), 3, "{relay_lines:?}");
    assert!(
        relay_lines
            .iter()
            .all(|line| !line.contains("\"caller\":\"unknown\"")),
        "{relay_lines:?}"
    );
    assert!(
        relay_lines
            .iter()
            .any(|line| line.contains("\"caller\":\"caller-one\"") && line.contains("\"cut\"")),
        "{relay_lines:?}"
    );
    assert_eq!(
        relay_lines
            .iter()
            .filter(|line| line.contains("\"caller\":\"caller-two\""))
            .count(),
        2
    );
}

#[test]
fn authorization_scope_bypasses_are_blocked_across_list_status_disable_login_and_missing_scopes() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let sandbox = GatewayAccount::new("openai/sandbox").unwrap();
    let prod = GatewayAccount::new("anthropic/prod").unwrap();
    for account in [&sandbox, &prod] {
        admin(
            &state,
            &local(),
            None,
            &AdminRequest::KeySet {
                account: account.clone(),
                secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                    "synthetic-secret".to_owned(),
                ))
                .unwrap(),
            },
        );
    }

    let narrow = mint(
        &state,
        "narrow",
        "relay:openai/sandbox,admin:openai/sandbox",
        "127.0.0.1",
    );
    let admin_only = mint(&state, "admin-only", "admin:openai/sandbox", "127.0.0.1");
    let relay_only = mint(&state, "relay-only", "relay:*", "127.0.0.1");
    let broad_admin = mint(&state, "broad-admin", "relay:*,admin:*", "127.0.0.1");

    // 1. AdminRequest::List filters returned accounts to caller-authorized scopes.
    let AdminResponse::Accounts { accounts } = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&narrow),
        &AdminRequest::List {},
    ) else {
        panic!("expected Accounts");
    };
    assert_eq!(accounts, vec![sandbox.clone()]);

    // 2. AdminRequest::Status { accounts: [] } filters to authorized scopes,
    //    and refuses callers without any relay scope rather than vacuously passing.
    let AdminResponse::Status { rows } = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&narrow),
        &AdminRequest::Status {
            accounts: Vec::new(),
        },
    ) else {
        panic!("expected Status");
    };
    let row_accounts: Vec<_> = rows.into_iter().map(|row| row.facts.account).collect();
    assert_eq!(row_accounts, vec![sandbox.clone()]);

    let denied_status = handle(
        &state,
        &tcp("127.0.0.1"),
        &request(
            "POST",
            &Endpoint::Admin.path(3),
            Some(&admin_only),
            call::encode(&AdminRequest::Status {
                accounts: Vec::new(),
            })
            .unwrap(),
        ),
    );
    assert_eq!(denied_status.status, 403);
    assert_eq!(refusal(&denied_status), GatewayRefusal::ScopeDenied {});

    // 3. DisableTarget::Caller: narrow admin cannot disable another caller,
    //    can disable self; relay-only cannot disable anyone; broad admin:* can disable others.
    let narrow_other = handle(
        &state,
        &tcp("127.0.0.1"),
        &request(
            "POST",
            &Endpoint::Admin.path(3),
            Some(&narrow),
            call::encode(&AdminRequest::Disable {
                target: DisableTarget::Caller {
                    caller: CallerId::new("broad-admin").unwrap(),
                },
                cut: true,
            })
            .unwrap(),
        ),
    );
    assert_eq!(narrow_other.status, 403);
    assert_eq!(refusal(&narrow_other), GatewayRefusal::ScopeDenied {});

    let relay_self = handle(
        &state,
        &tcp("127.0.0.1"),
        &request(
            "POST",
            &Endpoint::Admin.path(3),
            Some(&relay_only),
            call::encode(&AdminRequest::Disable {
                target: DisableTarget::Caller {
                    caller: CallerId::new("relay-only").unwrap(),
                },
                cut: false,
            })
            .unwrap(),
        ),
    );
    assert_eq!(relay_self.status, 403);
    assert_eq!(refusal(&relay_self), GatewayRefusal::ScopeDenied {});

    let narrow_self = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&narrow),
        &AdminRequest::Disable {
            target: DisableTarget::Caller {
                caller: CallerId::new("narrow").unwrap(),
            },
            cut: false,
        },
    );
    assert_eq!(narrow_self, AdminResponse::Disabled {});
    let broad_disable_other = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&broad_admin),
        &AdminRequest::Disable {
            target: DisableTarget::Caller {
                caller: CallerId::new("relay-only").unwrap(),
            },
            cut: false,
        },
    );
    assert_eq!(broad_disable_other, AdminResponse::Disabled {});

    // 4. Pending OAuth logins: bound to (Principal, GatewayAccount); cross-caller
    //    complete/poll/cancel and post-start account/caller disables are refused.
    let claude_admin = mint(
        &state,
        "claude-admin",
        "relay:claude,admin:claude",
        "127.0.0.1",
    );
    let codex_admin = mint(
        &state,
        "codex-admin",
        "relay:codex,admin:codex",
        "127.0.0.1",
    );
    let claude = GatewayAccount::new("claude").unwrap();
    let owner = super::auth::Principal::Caller(CallerId::new("claude-admin").unwrap());
    let seeded = claude.clone();
    let attempt = state
        .accounts
        .run(move |accounts| accounts.seed_login(owner, seeded))
        .unwrap();

    for attacker_key in [&codex_admin, &broad_admin] {
        for req in [
            AdminRequest::LoginComplete {
                attempt: attempt.clone(),
                pasted: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                    "fixture-ok".to_owned(),
                ))
                .unwrap(),
            },
            AdminRequest::LoginPoll {
                attempt: attempt.clone(),
            },
            AdminRequest::LoginCancel {
                attempt: attempt.clone(),
            },
        ] {
            let denied = handle(
                &state,
                &tcp("127.0.0.1"),
                &request(
                    "POST",
                    &Endpoint::Admin.path(3),
                    Some(attacker_key),
                    call::encode(&req).unwrap(),
                ),
            );
            assert_eq!(
                denied.status, 403,
                "cross-caller login hijack must fail 403"
            );
            assert_eq!(refusal(&denied), GatewayRefusal::ScopeDenied {});
        }
    }

    // Account disabled AFTER LoginStart blocks LoginComplete / LoginPoll / LoginCancel.
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::Disable {
            target: DisableTarget::Account {
                account: claude.clone(),
            },
            cut: false,
        },
    );
    for req in [
        AdminRequest::LoginComplete {
            attempt: attempt.clone(),
            pasted: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                "fixture-ok".to_owned(),
            ))
            .unwrap(),
        },
        AdminRequest::LoginPoll {
            attempt: attempt.clone(),
        },
        AdminRequest::LoginCancel {
            attempt: attempt.clone(),
        },
    ] {
        let blocked = handle(
            &state,
            &tcp("127.0.0.1"),
            &request(
                "POST",
                &Endpoint::Admin.path(3),
                Some(&claude_admin),
                call::encode(&req).unwrap(),
            ),
        );
        assert_eq!(blocked.status, 503);
        assert_eq!(refusal(&blocked), GatewayRefusal::AccountDisabled {});
    }
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::Enable {
            target: DisableTarget::Account {
                account: claude.clone(),
            },
        },
    );
    // The kill switch ended the attempt, so enabling brings no login back.
    let ended = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&claude_admin),
        &AdminRequest::LoginPoll { attempt },
    );
    assert!(matches!(
        ended,
        AdminResponse::Progress {
            phase: LoginPhase::Cancelled,
            ..
        }
    ));

    // 5. Fail closed when scopes == None for a non-LocalAdmin principal.
    let caller_principal = super::auth::Principal::Caller(CallerId::new("missing-scopes").unwrap());
    let admin_denied = dispatch::serve_authed(
        &state,
        &caller_principal,
        None,
        (PROTOCOL_VERSION, Endpoint::Admin),
        &call::encode(&AdminRequest::List {}).unwrap(),
        std::time::Instant::now(),
    );
    assert_eq!(admin_denied, Err(GatewayRefusal::ScopeDenied {}));
    assert_eq!(
        dispatch::gate_relay(&state, &caller_principal, None, &sandbox),
        Err(GatewayRefusal::ScopeDenied {})
    );
    for request in [
        AdminRequest::Allowance {
            account: sandbox.clone(),
        },
        AdminRequest::Refresh {
            account: sandbox.clone(),
        },
    ] {
        assert_eq!(
            dispatch::gate_admin(&state, &caller_principal, None, &request, &sandbox),
            Err(GatewayRefusal::ScopeDenied {})
        );
    }
}

fn assert_sync_failure(state: &Arc<GatewayState>, request: &AdminRequest) {
    super::io_file::FAIL_SYNC.set(true);
    let response = dispatch::serve_authed(
        state,
        &super::auth::Principal::LocalAdmin,
        None,
        (PROTOCOL_VERSION, Endpoint::Admin),
        &call::encode(request).unwrap(),
        std::time::Instant::now(),
    )
    .unwrap();
    assert!(matches!(
        call::decode(&response).unwrap(),
        AdminResponse::Refused {
            refusal: plakous::gateway::protocol::admin::AdminRefusal::OutcomeUnknown {}
        }
    ));
}

#[test]
fn published_revocation_survives_a_later_save_after_directory_sync_failure() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = CallerKey::parse(&mint(&state, "worker", "relay:*", "127.0.0.1")).unwrap();
    assert_sync_failure(
        &state,
        &AdminRequest::CallerRemove {
            caller: key.id().clone(),
        },
    );
    assert!(state.callers.lock().unwrap().authenticate(&key).is_none());
    mint(&state, "other", "relay:*", "127.0.0.1");
    let reloaded = Callers::load(&super::server_config::callers_path(&paths)).unwrap();
    assert!(reloaded.authenticate(&key).is_none());
}

#[test]
fn gateway_accepts_owner_only_modes_but_not_group_access() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let chmod = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(dir.path(), 0o500);
    super::io_file::ensure_private_dir(dir.path()).unwrap();
    chmod(dir.path(), 0o2700);
    super::io_file::write_private(&path, b"first").unwrap();
    chmod(&path, 0o400);
    super::io_file::write_private(&path, b"next").unwrap();
    chmod(&path, 0o700);
    super::io_file::private_file(&path).unwrap();
    chmod(&path, 0o640);
    assert!(super::io_file::private_file(&path).is_err());
    chmod(dir.path(), 0o750);
    assert!(super::io_file::write_private(&path, b"refused").is_err());
}

#[test]
fn failed_disable_write_still_cuts_and_blocks_relays() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let token = plakous::gateway::server::CancellationToken::new();
    state.relays.lock().unwrap().insert(
        1,
        dispatch::RelayCut {
            principal: super::auth::Principal::LocalAdmin,
            account: GatewayAccount::new("openai").unwrap(),
            token: token.clone(),
        },
    );
    std::fs::create_dir_all(super::server_config::flags_path(&paths)).unwrap();
    let response = admin(
        &state,
        &local(),
        None,
        &AdminRequest::Disable {
            target: DisableTarget::All {},
            cut: true,
        },
    );
    assert!(matches!(
        response,
        AdminResponse::Refused {
            refusal: plakous::gateway::protocol::admin::AdminRefusal::OutcomeUnknown {}
        }
    ));
    assert!(token.is_cancelled());
    assert!(state.flags.lock().unwrap().disabled_all());
}

#[test]
fn only_missing_flags_default_to_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway/flags.json");
    let mut flags = Flags::load(&path).unwrap();
    assert!(!flags.disabled_all());
    for text in ["", " \n", "{", "{}"] {
        super::io_file::write_private(&path, text.as_bytes()).unwrap();
        assert!(Flags::load(&path).is_err());
    }
    flags.disable_all().unwrap();
    assert!(Flags::load(&path).unwrap().disabled_all());
    let target = path.with_extension("saved");
    std::fs::rename(&path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(Flags::load(&path).is_err());
    std::fs::remove_file(target).unwrap();
    assert!(Flags::load(&path).is_err());
}

#[test]
fn failed_writes_keep_disables_but_roll_back_enables_and_caller_changes() {
    let dir = tempfile::tempdir().unwrap();
    let gw_dir = dir.path().join("gw");
    std::fs::create_dir_all(&gw_dir).unwrap();
    std::fs::set_permissions(&gw_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Flags persist failure (path is a symlink -> write_private refuses):
    let flags_path = gw_dir.join("flags.json");
    let mut flags = Flags::load(&flags_path).unwrap();
    std::os::unix::fs::symlink(dir.path().join("elsewhere"), &flags_path).unwrap();
    let account = GatewayAccount::new("openai").unwrap();
    let caller = CallerId::new("worker").unwrap();
    assert!(flags.disable_all().is_err());
    assert!(flags.enable_all().is_err());
    assert!(flags.disabled_all());
    assert!(flags.disable_account(account.clone()).is_err());
    assert!(flags.enable_account(&account).is_err());
    assert!(flags.account_disabled(&account));
    assert!(flags.disable_caller(caller.clone()).is_err());
    assert!(flags.enable_caller(&caller).is_err());
    assert!(flags.caller_disabled(&caller));

    // Callers persist failure rollback:
    let callers_path = gw_dir.join("callers.json");
    let mut callers = Callers::load(&callers_path).unwrap();
    let initial_key = callers
        .add(
            caller.clone(),
            ScopeSet::parse("relay:*").unwrap(),
            vec![SourceNet::parse("127.0.0.1").unwrap()],
        )
        .unwrap();
    assert!(callers.authenticate(&initial_key).is_some());

    // Replace callers.json with a symlink so write_private fails.
    std::fs::remove_file(&callers_path).unwrap();
    std::os::unix::fs::symlink(dir.path().join("target"), &callers_path).unwrap();
    assert!(
        callers
            .add(
                CallerId::new("second").unwrap(),
                ScopeSet::parse("relay:*").unwrap(),
                vec![SourceNet::parse("127.0.0.1").unwrap()],
            )
            .is_err()
    );
    assert_eq!(callers.rows(PROTOCOL_VERSION).len(), 1);
    assert!(callers.rotate(&caller).is_err());
    assert!(
        callers.authenticate(&initial_key).is_some(),
        "failed rotate must keep previous secret hash in memory"
    );
    assert!(callers.remove(&caller).is_err());
    assert!(
        callers.authenticate(&initial_key).is_some(),
        "failed remove must not revoke caller in memory"
    );
}

#[test]
fn gateway_client_bounds_responses_and_rejects_chunk_size_overflow() {
    // Chunk size usize::MAX overflows `size + 2` without checked arithmetic.
    let overflow_hex = format!("{:x}", usize::MAX);
    let raw =
        format!("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{overflow_hex}\r\nab\r\n");
    assert!(super::client::parse_response(raw.as_bytes()).is_err());

    let overflow_minus_one = format!("{:x}", usize::MAX - 1);
    let raw2 = format!(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{overflow_minus_one}\r\nab\r\n"
    );
    assert!(super::client::parse_response(raw2.as_bytes()).is_err());

    // Oversized content-length and oversized unframed body are refused.
    let too_large = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
        call::MAX_CALL_BYTES + 1
    );
    assert!(super::client::parse_response(too_large.as_bytes()).is_err());
    let mut unframed = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
    unframed.resize(unframed.len() + call::MAX_CALL_BYTES + 1, b'x');
    assert!(super::client::parse_response(&unframed).is_err());

    // Real socket streaming unbounded data fails cleanly at the response bound.
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("big.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let server = std::thread::spawn(move || {
        use std::io::Write as _;
        if let Ok((mut conn, _)) = listener.accept() {
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let chunk = vec![b'a'; 32 * 1024];
            for _ in 0..16 {
                if conn.write_all(&chunk).is_err() {
                    break;
                }
            }
        }
    });
    let err = super::client::exchange(&super::GatewayAddress::Unix(sock), "GET", "/versions", &[])
        .err()
        .expect("oversized stream must be rejected");
    assert!(err.to_string().contains("exceeds size limit"), "{err}");
    server.join().unwrap();
}

#[test]
fn io_file_and_api_key_writes_refuse_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let priv_dir = dir.path().join("priv");
    super::io_file::ensure_private_dir(&priv_dir).unwrap();

    // Symlink target that must never be read or overwritten.
    let target = priv_dir.join("target.txt");
    super::io_file::write_private(&target, b"original-secret\n").unwrap();
    let link = priv_dir.join("link.key");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    // io_file::private_file and io_file::write_private refuse symlinks.
    assert!(super::io_file::private_file(&link).is_err());
    assert!(super::io_file::write_private(&link, b"overwritten").is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"original-secret\n");

    // home::secrets::set_api_key refuses writing through a symlink.
    let home_paths = AccountHome::new(dir.path().join("plak-home"));
    home_paths.ensure_layout().unwrap();
    let shelf = plakd_accounts::Vertical::OpenAi;
    let named_dir = plakd_accounts::home::secret_shelf_dir(home_paths.home(), shelf);
    plakd_accounts::home::ensure_secret_shelf_dir(&home_paths, shelf).unwrap();
    let key_link = named_dir.join("sym.secret");
    std::os::unix::fs::symlink(&target, &key_link).unwrap();
    assert!(
        plakd_accounts::secrets::set_api_key(
            &home_paths,
            "openai/sym",
            zeroize::Zeroizing::new("sk-attempt".to_owned()),
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"original-secret\n");
}

#[tokio::test]
async fn the_amp_token_relays_only_to_pinned_threads_urls() {
    use plakous::gateway::protocol::envelope::{ExpectedFence, RelayEnvelope, RelayLimits};
    use plakous::gateway::protocol::facts::CredentialStatus;
    use plakous::gateway::protocol::header::RequestHeader;
    use plakous::gateway::server::{GatewayService as _, Peer as ServerPeer};

    let (_dir, paths) = home();
    let state = state_for(&paths);
    let amp = GatewayAccount::new("amp").unwrap();

    plakd_accounts::secrets::set_api_key(
        &paths,
        amp.as_str(),
        zeroize::Zeroizing::new("sgamp_user_synthetic".to_owned()),
    )
    .unwrap();
    let key = mint(&state, "line", "relay:*", "127.0.0.1");
    let gateway = super::product::ProductGateway::new(&paths, Arc::clone(&state));
    let peer = ServerPeer::Tcp("127.0.0.1:4000".parse().unwrap());
    let authed = gateway.authenticate(&peer, Some(key.as_bytes())).unwrap();
    let facts_raw = gateway
        .call(
            &authed,
            2,
            Endpoint::Facts,
            &call::encode(&FactsRequest {
                accounts: vec![amp.clone()],
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let facts: FactsReply = call::decode(&facts_raw).unwrap();
    let fact = &facts.facts[0];
    assert_eq!(fact.credential.status, CredentialStatus::Ready);
    let expected = ExpectedFence {
        account_binding: fact.identity.as_ref().unwrap().account_binding.clone(),
        generation: fact.credential.generation.unwrap(),
    };
    let envelope = |method: &str, url: &str, attempt: u32| RelayEnvelope {
        account: amp.clone(),
        operation: UuidText::new("22222222-2222-4222-8222-222222222222".to_owned()).unwrap(),
        attempt,
        method: method.to_owned(),
        url: url.to_owned(),
        headers: vec![RequestHeader::custodied("authorization").unwrap()],
        expected: expected.clone(),
        limits: RelayLimits {
            head_timeout_ms: 5000,
            body_idle_timeout_ms: 5000,
            max_response_bytes: 1024 * 1024,
            max_chunk_bytes: 64 * 1024,
        },
        deadline_unix_ms: None,
        body_len: 0,
    };

    let mut attempt = 0;
    for (method, url) in [
        ("GET", "https://ampcode.com/api/v2/actor"),
        ("POST", "https://ampcode.com/api/v2/threads"),
        (
            "GET",
            "https://ampcode.com/api/v2/user/threads?limit=5&cursor=c1",
        ),
        ("GET", "https://ampcode.com/api/v2/threads/T-abc/metadata"),
        (
            "GET",
            "https://ampcode.com/api/v2/threads/T-abc/messages?limit=5",
        ),
        ("POST", "https://ampcode.com/api/v2/threads/T-abc/messages"),
    ] {
        attempt += 1;
        let injection = gateway
            .inject(&authed, 2, &envelope(method, url, attempt))
            .await;
        assert!(injection.is_ok(), "{method} {url}");
    }
    for (method, url) in [
        ("GET", "https://evil.example/api/v2/actor"),
        ("GET", "https://ampcode.com/api/v2/threads/T-abc/usage"),
        ("DELETE", "https://ampcode.com/api/v2/threads/T-abc"),
        ("POST", "https://ampcode.com/api/v2/threads/T-abc/metadata"),
        (
            "GET",
            "https://ampcode.com/api/v2/threads/T-abc/messages?token=x",
        ),
        ("GET", "https://ampcode.com/api/v1/threads"),
        ("POST", "https://api.openai.com/v1/responses"),
    ] {
        attempt += 1;
        let refusal = gateway
            .inject(&authed, 2, &envelope(method, url, attempt))
            .await
            .unwrap_err();
        assert_eq!(
            refusal,
            GatewayRefusal::UpstreamNotPinned {},
            "{method} {url}"
        );
    }
    // Plain HTTP never reaches the pin table.
    attempt += 1;
    let refusal = gateway
        .inject(
            &authed,
            2,
            &envelope("GET", "http://ampcode.com/api/v2/actor", attempt),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal, GatewayRefusal::EnvelopeInvalid {});
}

#[test]
fn caller_add_grants_kind_wildcards_and_refuses_malformed_scopes() {
    use plakous::gateway::protocol::scope::Capability;

    let owned = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
    let granted = |relay: &[&str], admin: &[&str]| {
        super::caller_scopes(&owned(relay), &owned(admin), &[]).map(|scopes| {
            scopes
                .scopes()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(granted(&[], &[]).unwrap(), ["relay:*"]);
    assert_eq!(granted(&["claude/*"], &[]).unwrap(), ["relay:claude/*"]);
    assert_eq!(
        granted(&["openai/work", "*"], &["codex/*"]).unwrap(),
        ["relay:*", "relay:openai/work", "admin:codex/*"]
    );
    let claude = super::caller_scopes(&owned(&["claude/*"]), &[], &[]).unwrap();
    let account = |name: &str| GatewayAccount::new(name).unwrap();
    assert!(claude.allows(Capability::Relay, &account("claude")));
    assert!(claude.allows(Capability::Relay, &account("claude/work")));
    assert!(!claude.allows(Capability::Relay, &account("openai")));
    assert!(!claude.allows(Capability::Admin, &account("claude")));
    for malformed in [
        "",
        "claude/",
        "Claude/*",
        "*/*",
        "claude/*/x",
        "claude/*,admin:*",
    ] {
        assert!(granted(&[malformed], &[]).is_err(), "relay {malformed:?}");
        assert!(granted(&[], &[malformed]).is_err(), "admin {malformed:?}");
    }
    assert!(
        granted(&["claude/*", "claude/*"], &[]).is_err(),
        "a repeated scope"
    );
}
