//! The permission to sign in, and what is told of a login that ended.

use plakous::gateway::protocol::admin::{AdminRefusal, LoginRow, LogoutMode};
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
    let path = Endpoint::Admin.path(4);
    handle(
        state,
        &tcp("127.0.0.1"),
        &super::request("POST", &path, Some(key), body),
    )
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
    let key = mint(&state, "app", "login:claude", "127.0.0.1");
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
        AdminRequest::List {},
        AdminRequest::Status { accounts: vec![] },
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
        AdminRequest::CallerScopes {
            caller: caller("app"),
            scopes: ScopeSet::parse("admin:*").unwrap(),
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
    let key = mint(&state, "app", "login:*", "127.0.0.1");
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
    let key = mint(&state, "app", "relay:*", "127.0.0.1");
    let report = AdminRequest::LoginReport { seen: vec![] };
    let give = |scopes: &str| {
        let scopes = ScopeSet::parse(scopes).unwrap();
        let request = AdminRequest::CallerScopes {
            caller: caller("app"),
            scopes: scopes.clone(),
        };
        assert_eq!(
            admin(&state, &local(), None, &request),
            AdminResponse::CallerChanged {
                caller: caller("app"),
                scopes
            }
        );
    };
    assert_eq!(call(&state, &key, &report).status, 403);

    give("relay:*,login:claude,login:codex");
    assert_eq!(call(&state, &key, &report).status, 200);
    let [claude, codex] = ["claude", "codex"].map(|on| seed(&state, "app", on));

    give("relay:*,login:codex");
    let AdminResponse::LoginReport { logins } =
        admin(&state, &tcp("127.0.0.1"), Some(&key), &report)
    else {
        panic!("expected the logins");
    };
    let told = |attempt: UuidText, on, phase| LoginRow {
        attempt,
        account: account(on),
        phase,
    };
    assert_eq!(
        logins,
        [
            told(codex, "codex", LoginPhase::AwaitingInput),
            told(claude, "claude", LoginPhase::Cancelled),
        ]
    );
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
    assert_eq!(stored.scopes.to_string(), "relay:*,login:codex");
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

#[test]
fn the_operator_gives_and_takes_the_permission_and_nothing_else() {
    let accounts = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
    let before = ScopeSet::parse("relay:*,admin:codex,login:claude").unwrap();
    let after = |names: &[&str]| {
        crate::with_login(&before, &accounts(names)).map(|scopes| scopes.to_string())
    };
    assert_eq!(
        after(&["codex", "claude", "grok/*"]).unwrap(),
        "relay:*,admin:codex,login:grok/*,login:claude,login:codex",
        "those it had stay"
    );
    assert_eq!(after(&[]).unwrap(), "relay:*,admin:codex");
    assert!(after(&["claude,admin:*"]).is_err());
    let alone = ScopeSet::parse("login:claude").unwrap();
    assert!(crate::with_login(&alone, &[]).is_err());
}
