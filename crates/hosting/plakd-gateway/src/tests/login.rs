//! The permission to sign in, and what is told of a login that ended.

use plakous::gateway::protocol::admin::{AdminRefusal, LoginRow, LogoutMode};
use plakous::gateway::protocol::scope::AccountGlob;
use plakous::gateway::protocol::{BoundedText, SecretText};

use super::*;
use crate::auth::Principal;
use crate::login_log::LoginLog;

fn account(text: &str) -> GatewayAccount {
    GatewayAccount::new(text).unwrap()
}

fn caller(id: &str) -> CallerId {
    CallerId::new(id).unwrap()
}

fn secret(text: &str) -> SecretText {
    SecretText::new(zeroize::Zeroizing::new(text.to_owned())).unwrap()
}

/// The status and answer of one call by the holder of `key`.
fn call(state: &Arc<GatewayState>, key: &str, request: &AdminRequest) -> Response {
    let body = call::encode(request).unwrap();
    let path = Endpoint::Admin.path(PROTOCOL_VERSION);
    handle(
        state,
        &tcp("127.0.0.1"),
        &super::request("POST", &path, Some(key), body),
    )
}

/// The local administrator gives the caller `id` the permission for
/// `accounts`, or takes it away.
fn give(state: &Arc<GatewayState>, id: &str, accounts: &[&str]) -> AdminResponse {
    let accounts = accounts.iter().map(|text| AccountGlob::parse(text));
    let request = AdminRequest::CallerLogin {
        caller: caller(id),
        accounts: accounts.collect::<Result<_, _>>().unwrap(),
    };
    admin(state, &local(), None, &request)
}

/// Where each of the caller's logins is that `key` is told of.
fn report(state: &Arc<GatewayState>, key: &str, seen: Vec<UuidText>) -> Vec<LoginRow> {
    let request = AdminRequest::LoginReport { seen };
    match admin(state, &tcp("127.0.0.1"), Some(key), &request) {
        AdminResponse::LoginReport { logins } => logins,
        other => panic!("expected the logins, got {other:?}"),
    }
}

fn told(attempt: &UuidText, on: &str, phase: LoginPhase) -> LoginRow {
    LoginRow {
        attempt: attempt.clone(),
        account: account(on),
        phase,
    }
}

fn seed(state: &Arc<GatewayState>, id: &str, on: &str) -> UuidText {
    let (owner, on) = (Principal::Caller(caller(id)), account(on));
    let seeded = state
        .accounts
        .run(move |accounts| accounts.seed_login(owner, on));
    seeded.unwrap()
}

fn start(on: &str) -> AdminRequest {
    AdminRequest::LoginStart {
        account: account(on),
        // A login that may start is refused for this, before any provider call.
        notice_revision: BoundedText::new("stale").unwrap(),
        replace_newer: true,
    }
}

fn on_attempt(attempt: &UuidText) -> [AdminRequest; 3] {
    [
        AdminRequest::LoginComplete {
            attempt: attempt.clone(),
            pasted: secret("synthetic"),
        },
        AdminRequest::LoginPoll {
            attempt: attempt.clone(),
        },
        AdminRequest::LoginCancel {
            attempt: attempt.clone(),
        },
    ]
}

/// The audited lines of `verb`: who, which account and what went wrong.
fn audited(state: &Arc<GatewayState>, paths: &AccountHome, verb: &str) -> Vec<[String; 3]> {
    state.audit.flush();
    let dir = crate::server_config::audit_dir(paths);
    let lines = crate::audit::read_lines(&dir, None, None).unwrap();
    let field = |line: &serde_json::Value, name: &str| line[name].as_str().unwrap_or("").to_owned();
    lines
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|line| line["verb"] == verb)
        .map(|line| ["caller", "account", "gateway_error"].map(|name| field(&line, name)))
        .collect()
}

#[test]
fn the_login_permission_covers_its_accounts_and_no_other_call() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "app", "relay:grok,login:claude", "127.0.0.1");
    let claude = || account("claude");
    let offer = |on| AdminRequest::LoginOffer {
        account: account(on),
    };

    let AdminResponse::LoginOffer {
        notice_revision, ..
    } = admin(&state, &tcp("127.0.0.1"), Some(&key), &offer("claude"))
    else {
        panic!("a login may be offered");
    };
    assert!(notice_revision.as_str().contains("claude"));
    assert_eq!(
        admin(&state, &tcp("127.0.0.1"), Some(&key), &start("claude")),
        AdminResponse::Refused {
            refusal: AdminRefusal::NoticeMismatch {}
        }
    );

    let own = seed(&state, "app", "claude");
    let polled = admin(
        &state,
        &tcp("127.0.0.1"),
        Some(&key),
        &AdminRequest::LoginPoll {
            attempt: own.clone(),
        },
    );
    assert!(matches!(polled, AdminResponse::Progress { .. }));

    let every_other = [
        offer("codex"),
        start("codex"),
        offer("claude/work"),
        AdminRequest::Status {
            accounts: vec![claude()],
        },
        AdminRequest::Allowance { account: claude() },
        AdminRequest::KeySet {
            account: claude(),
            secret: secret("synthetic"),
        },
        AdminRequest::KeyClear { account: claude() },
        AdminRequest::Logout {
            account: claude(),
            mode: LogoutMode::Remote,
        },
        AdminRequest::Logout {
            account: claude(),
            mode: LogoutMode::Local,
        },
        AdminRequest::Refresh { account: claude() },
        AdminRequest::Remove { account: claude() },
        AdminRequest::Disable {
            target: DisableTarget::All {},
            cut: true,
        },
        AdminRequest::Disable {
            target: DisableTarget::Account { account: claude() },
            cut: false,
        },
        AdminRequest::Disable {
            target: DisableTarget::Caller {
                caller: caller("app"),
            },
            cut: false,
        },
    ];
    for request in &every_other {
        let denied = call(&state, &key, request);
        assert_eq!(denied.status, 403, "{request:?}");
        assert_eq!(refusal(&denied), GatewayRefusal::ScopeDenied {});
    }
    for request in [
        AdminRequest::Enable {
            target: DisableTarget::All {},
        },
        AdminRequest::CallerAdd {
            caller: caller("other"),
            scopes: ScopeSet::parse("admin:*").unwrap(),
            sources: vec![SourceNet::parse("127.0.0.1").unwrap()],
        },
        AdminRequest::CallerList {},
        AdminRequest::CallerRotate {
            caller: caller("app"),
        },
        AdminRequest::CallerLogin {
            caller: caller("app"),
            accounts: vec![AccountGlob::Any],
        },
        AdminRequest::CallerRemove {
            caller: caller("app"),
        },
        AdminRequest::Drain {},
    ] {
        assert_eq!(
            admin(&state, &tcp("127.0.0.1"), Some(&key), &request),
            AdminResponse::Refused {
                refusal: AdminRefusal::LocalAdminRequired {}
            },
            "{request:?}"
        );
    }
}

#[test]
fn a_login_is_only_its_callers_and_needs_the_permission_for_its_account() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let attempt = seed(&state, "app", "claude");
    let app = mint(&state, "app", "relay:*,login:codex", "127.0.0.1");
    let other = mint(&state, "other", "login:*,admin:*", "127.0.0.1");
    let without = mint(&state, "without", "relay:*", "127.0.0.1");
    for key in [&app, &other, &without] {
        for request in on_attempt(&attempt) {
            assert_eq!(call(&state, key, &request).status, 403, "{request:?}");
        }
    }
    let report = AdminRequest::LoginReport { seen: vec![] };
    assert_eq!(call(&state, &without, &report).status, 403);
    assert_eq!(
        admin(&state, &tcp("127.0.0.1"), Some(&other), &report),
        AdminResponse::LoginReport { logins: vec![] }
    );
}

#[test]
fn signing_in_adds_no_account() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "app", "relay:grok,login:*", "127.0.0.1");
    for request in [
        start("claude/new"),
        AdminRequest::LoginOffer {
            account: account("claude/new"),
        },
    ] {
        assert_eq!(
            admin(&state, &tcp("127.0.0.1"), Some(&key), &request),
            AdminResponse::Refused {
                refusal: AdminRefusal::LocalAdminRequired {}
            }
        );
    }
    let AdminResponse::Accounts { accounts } =
        admin(&state, &local(), None, &AdminRequest::List {})
    else {
        panic!("expected accounts");
    };
    assert!(!accounts.contains(&account("claude/new")));
}

#[test]
fn changed_scopes_keep_the_key_and_end_the_logins_they_no_longer_allow() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "app", "relay:*,admin:codex", "127.0.0.1");
    let give = |accounts: &[&str]| match give(&state, "app", accounts) {
        AdminResponse::CallerChanged { scopes, .. } => scopes.to_string(),
        other => format!("{other:?}"),
    };
    assert_eq!(call(&state, &key, &start("claude")).status, 403);

    assert_eq!(give(&["claude"]), "relay:*,admin:codex,login:claude");
    assert_eq!(
        give(&["grok/*", "claude", "grok/*"]),
        "relay:*,admin:codex,login:grok/*,login:claude",
        "those it had stay"
    );
    assert_eq!(call(&state, &key, &start("claude")).status, 200);
    let many: Vec<_> = (0..13).map(|n| format!("claude/n{n}")).collect();
    let many: Vec<_> = many.iter().map(String::as_str).collect();
    assert_eq!(give(&many), "Refused { refusal: ScopeLimit }");
    let [claude, codex] = ["claude", "codex"].map(|on| seed(&state, "app", on));

    assert_eq!(give(&[]), "relay:*,admin:codex");
    let open = told(&codex, "codex", LoginPhase::AwaitingInput);
    let ended = told(&claude, "claude", LoginPhase::Cancelled);
    assert_eq!(report(&state, &key, vec![]), [open, ended]);
    assert_eq!(
        audited(&state, &paths, "login"),
        [["app", "claude", "cancelled"].map(str::to_owned)]
    );

    // A caller the kill switch stops finishes nothing either.
    let disable = AdminRequest::Disable {
        target: DisableTarget::Caller {
            caller: caller("app"),
        },
        cut: false,
    };
    admin(&state, &local(), None, &disable);
    state.accounts.run(|_| ()).unwrap();
    assert_eq!(audited(&state, &paths, "login").len(), 2);

    // Read back from the file, as after a restart.
    let stored = Callers::load(&crate::server_config::callers_path(&paths)).unwrap();
    let stored = stored
        .authenticate(&CallerKey::parse(&key).unwrap())
        .unwrap();
    assert_eq!(stored.scopes.to_string(), "relay:*,admin:codex");
}

#[test]
fn an_ended_login_is_audited_once_and_told_until_it_is_seen() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let id = |n: u32| UuidText::new(format!("00000000-0000-4000-8000-{n:012}")).unwrap();
    let log = LoginLog::new(Arc::clone(&state.audit), id(0));
    let owner = Principal::Caller(caller("app"));
    let signed_in = |attempt: &UuidText| AdminResponse::Progress {
        attempt: attempt.clone(),
        phase: LoginPhase::Succeeded,
        warning: None,
    };
    let failed = AdminResponse::Refused {
        refusal: AdminRefusal::ProviderRejected {},
    };

    let (first, claude) = (id(1), account("claude"));
    log.settle(&first, &owner, &claude, &signed_in(&first));
    log.settle(&first, &owner, &claude, &failed);
    assert_eq!(
        audited(&state, &paths, "login"),
        [["app", "claude", ""].map(str::to_owned)]
    );
    // Failures cannot hide it.
    for n in 2..200 {
        log.settle(&id(n), &owner, &claude, &failed);
    }
    let phases = |seen: &[UuidText]| {
        let told = log.report(&owner, seen);
        let of = |phase| told.iter().filter(|login| login.phase == phase).count();
        (of(LoginPhase::Succeeded), of(LoginPhase::Failed))
    };
    assert_eq!(phases(&[]), (1, 32));
    assert_eq!(phases(std::slice::from_ref(&first)), (0, 32));
    assert_eq!(phases(&[]), (0, 32));
    // Its caller can still ask, and nobody else.
    assert_eq!(log.response(&owner, &first), Some(signed_in(&first)));
    assert_eq!(log.response(&owner, &id(199)), Some(failed));
    assert_eq!(log.response(&Principal::LocalAdmin, &first), None);
    assert_eq!(log.report(&Principal::LocalAdmin, &[]).len(), 0);
}

/// A command of protocol 3 cannot read `login`, so its rows tell what else the
/// caller may do, and nothing that protocol 4 added is taken from it.
#[test]
fn protocol_3_neither_reads_nor_changes_the_permission() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    mint(
        &state,
        "app",
        "relay:grok,admin:codex,login:claude",
        "127.0.0.1",
    );
    let ask = |version, request: &AdminRequest| {
        let body = call::encode(request).unwrap();
        let path = Endpoint::Admin.path(version);
        handle(&state, &local(), &super::request("POST", &path, None, body))
    };
    let scopes = |version| {
        let answer = ask(version, &AdminRequest::CallerList {});
        let answer: serde_json::Value = serde_json::from_slice(&answer.body).unwrap();
        answer["callers"][0]["scopes"].as_str().unwrap().to_owned()
    };
    assert_eq!(scopes(3), "relay:grok,admin:codex");
    assert_eq!(scopes(4), "relay:grok,admin:codex,login:claude");

    for request in [
        AdminRequest::LoginOffer {
            account: account("claude"),
        },
        AdminRequest::LoginReport { seen: vec![] },
        AdminRequest::CallerLogin {
            caller: caller("app"),
            accounts: vec![],
        },
        AdminRequest::CallerAdd {
            caller: caller("new"),
            scopes: ScopeSet::parse("relay:*,login:claude").unwrap(),
            sources: vec![SourceNet::parse("127.0.0.1").unwrap()],
        },
    ] {
        let refused = ask(3, &request);
        assert_eq!(refused.status, 422, "{request:?}");
        assert_eq!(refusal(&refused), GatewayRefusal::EnvelopeInvalid {});
        assert_eq!(ask(4, &request).status, 200, "{request:?}");
    }
}

/// A gateway before protocol 4 reads the revoked callers too, and does not
/// start when one kept `login`.
#[test]
fn a_revoked_caller_keeps_no_permission_that_an_older_gateway_cannot_read() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let path = crate::server_config::callers_path(&paths);
    let stored = || {
        let file = std::fs::read(&path).unwrap();
        let file: serde_json::Value = serde_json::from_slice(&file).unwrap();
        let of = |row: &serde_json::Value| row["scopes"].as_str().unwrap().to_owned();
        let rows = file["callers"].as_array().unwrap();
        rows.iter().map(of).collect::<Vec<_>>()
    };
    for id in ["gone", "live"] {
        mint(&state, id, "relay:*,login:claude", "127.0.0.1");
    }
    let kept = std::fs::read_to_string(&path).unwrap();
    let remove = AdminRequest::CallerRemove {
        caller: caller("gone"),
    };
    admin(&state, &local(), None, &remove);
    let ends = ["relay:*", "relay:*,login:claude"];
    assert_eq!(stored(), ends);

    // As the first build with the permission left it.
    let mut file: serde_json::Value = serde_json::from_str(&kept).unwrap();
    file["callers"][0]["revoked_at_unix_ms"] = 1.into();
    std::fs::write(&path, file.to_string()).unwrap();
    let callers = Callers::load(&path).unwrap();
    assert_eq!(stored(), ends);
    assert!(callers.scopes(&caller("gone")).is_none());
}

/// Two commands at once end as if one had run after the other: neither brings
/// back what the other took away, nor drops what it added.
#[test]
fn changes_of_the_permission_at_once_do_not_undo_each_other() {
    let (dir, paths) = home();
    let gateway = fixture::GatewayFixture::start(&paths, &dir.path().join("state"));
    let address = gateway.address();
    let owned = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
    let login = |id: &str, accounts: &[&str]| {
        crate::caller_login(&address, id, &owned(accounts), &mut Vec::new()).unwrap();
    };
    let source = owned(&["127.0.0.1"]);
    // On each caller once, as only some overlap.
    for round in 0..12 {
        for (name, had, both, ends) in [
            (
                "add",
                &[][..],
                [&["codex"][..], &["grok"]],
                &["relay:*,login:codex,login:grok"][..],
            ),
            (
                "off",
                &["claude"],
                [&[], &["codex"]],
                &["relay:*", "relay:*,login:codex"],
            ),
        ] {
            let id = format!("{name}-{round}");
            let had = owned(had);
            crate::caller_add(
                &address,
                &id,
                &source,
                &[],
                &[],
                &had,
                None,
                &mut Vec::new(),
            )
            .unwrap();
            let ready = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for accounts in both {
                    let (id, ready, login) = (&id, &ready, &login);
                    scope.spawn(move || {
                        ready.wait();
                        login(id, accounts);
                    });
                }
            });
            let stored = Callers::load(&crate::server_config::callers_path(&paths)).unwrap();
            let left = stored.scopes(&caller(&id)).unwrap().to_string();
            assert!(ends.contains(&left.as_str()), "{id}: {left}");
        }
    }
}
