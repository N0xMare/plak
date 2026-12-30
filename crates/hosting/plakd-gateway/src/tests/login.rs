//! The permission to sign in, and what is told of a login that ended.

use plakous::gateway::protocol::admin::{AdminRefusal, LoginRow, LogoutMode};
use plakous::gateway::protocol::scope::AccountGlob;
use plakous::gateway::protocol::{BoundedText, SecretText};

use super::*;
use crate::auth::Principal;
use crate::callers::CallerRecord;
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

const REPORT: AdminRequest = AdminRequest::LoginReport {};

/// Where each of the caller's logins is that `key` is told of.
fn report(state: &Arc<GatewayState>, key: &str) -> Vec<LoginRow> {
    match admin(state, &tcp("127.0.0.1"), Some(key), &REPORT) {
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
    assert_eq!(call(&state, &without, &REPORT).status, 403);
    assert_eq!(
        admin(&state, &tcp("127.0.0.1"), Some(&other), &REPORT),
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
    // It is told of no account it may not sign in to.
    assert_eq!(report(&state, &key), std::slice::from_ref(&open));
    give(&["claude"]);
    assert_eq!(report(&state, &key), [open, ended]);
    give(&[]);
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
fn an_ended_login_is_audited_once_and_told_for_as_long_as_one_is_open() {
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
    let every = |_: &GatewayAccount| true;
    let phases = || {
        let told = log.report(&owner, every);
        let of = |phase| told.iter().filter(|login| login.phase == phase).count();
        (of(LoginPhase::Succeeded), of(LoginPhase::Failed))
    };
    assert_eq!(phases(), (1, 32));
    // Its caller can still ask, and nobody else.
    assert_eq!(log.response(&owner, &first), Some(signed_in(&first)));
    assert_eq!(log.response(&owner, &id(199)), Some(failed));
    assert_eq!(log.response(&Principal::LocalAdmin, &first), None);
    assert_eq!(log.report(&Principal::LocalAdmin, every).len(), 0);

    // Nothing is told of it later, also when no other login ended since.
    log.age(crate::accounts::LOGIN_LIFETIME);
    assert_eq!(log.info(&first), None);
    assert_eq!(log.response(&owner, &first), None);
    assert_eq!(phases(), (0, 0));
}

/// The account worker is busy until the answer is dropped.
fn busy(state: &Arc<GatewayState>) -> std::sync::mpsc::Sender<()> {
    let (release, wait) = std::sync::mpsc::channel();
    state.accounts.post(move |_| {
        let _ = wait.recv();
    });
    release
}

/// The worker may only get to it when the permission is back. The login that
/// was withdrawn is over all the same, and no other is.
#[test]
fn a_withdrawn_login_ends_also_when_the_permission_is_back_at_once() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let scopes = "relay:*,login:claude,login:codex";
    let key = mint(&state, "app", scopes, "127.0.0.1");
    let other = mint(&state, "other", scopes, "127.0.0.1");
    let ask = |request: &AdminRequest| admin(&state, &local(), None, request);
    let switch = |target: DisableTarget| {
        let cut = false;
        let on = AdminRequest::Disable {
            target: target.clone(),
            cut,
        };
        assert_eq!(ask(&on), AdminResponse::Disabled {});
        let off = AdminRequest::Enable { target };
        assert_eq!(ask(&off), AdminResponse::Enabled {});
    };
    let permission = || {
        give(&state, "app", &[]);
        give(&state, "app", &["claude", "codex"]);
    };
    let one = || {
        switch(DisableTarget::Caller {
            caller: caller("app"),
        });
    };
    let claude = || {
        switch(DisableTarget::Account {
            account: account("claude"),
        });
    };
    let all = || switch(DisableTarget::All {});
    let (over, open) = (LoginPhase::Cancelled, LoginPhase::AwaitingInput);
    let changes: [(&str, &dyn Fn(), LoginPhase); 4] = [
        ("permission", &permission, open),
        ("caller", &one, open),
        ("account", &claude, open),
        ("all", &all, over),
    ];
    for (name, change, theirs_is) in changes {
        let mine = seed(&state, "app", "claude");
        let theirs = seed(&state, "other", "codex");
        let release = busy(&state);
        change();
        drop(release);
        for (key, attempt, on, end) in [
            (&key, &mine, "claude", over),
            (&other, &theirs, "codex", theirs_is),
        ] {
            let rows = report(&state, key);
            let row = rows.iter().find(|row| row.attempt == *attempt);
            assert_eq!(row, Some(&told(attempt, on, end)), "{name}");
            let cancel = AdminRequest::LoginCancel {
                attempt: attempt.clone(),
            };
            admin(&state, &tcp("127.0.0.1"), Some(key), &cancel);
        }
    }
}

/// Whoever had the old key may have opened them.
#[test]
fn a_rotated_key_ends_the_logins_of_its_caller() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let scopes = "relay:*,login:*";
    let old = mint(&state, "app", scopes, "127.0.0.1");
    let other = mint(&state, "other", scopes, "127.0.0.1");
    let [open, begun] = ["claude", "codex"].map(|on| seed(&state, "app", on));
    let theirs = seed(&state, "other", "grok");
    let (owner, attempt) = (Principal::Caller(caller("app")), begun.clone());
    let completion = state
        .accounts
        .run(move |accounts| accounts.seed_completion(&owner, &attempt))
        .unwrap();
    let rotate = AdminRequest::CallerRotate {
        caller: caller("app"),
    };
    let AdminResponse::CallerKeyIssued { key, .. } = admin(&state, &local(), None, &rotate) else {
        panic!("expected a new key");
    };
    assert_eq!(
        report(&state, key.expose()),
        [
            told(&begun, "codex", LoginPhase::Exchanging),
            told(&open, "claude", LoginPhase::Cancelled),
        ]
    );
    drop(completion);
    assert_eq!(
        report(&state, &other),
        [told(&theirs, "grok", LoginPhase::AwaitingInput)]
    );
    assert_eq!(call(&state, &old, &start("claude")).status, 401);
}

/// The caller as a call with `key` was admitted.
fn admitted(state: &Arc<GatewayState>, key: &str) -> CallerRecord {
    let key = CallerKey::parse(key).unwrap();
    let callers = state.callers.lock().unwrap();
    callers.authenticate(&key).cloned().unwrap()
}

/// The answer to `request`, which was admitted with `record` and runs now.
fn late(
    state: &Arc<GatewayState>,
    record: &CallerRecord,
    request: &AdminRequest,
) -> Result<AdminResponse, GatewayRefusal> {
    let answer = dispatch::serve_authed(
        state,
        &Principal::Caller(record.caller.clone()),
        Some(record),
        (PROTOCOL_VERSION, Endpoint::Admin),
        &call::encode(request).unwrap(),
        std::time::Instant::now(),
    );
    answer.map(|answer| call::decode(&answer).unwrap())
}

fn rotate(id: &str) -> AdminRequest {
    AdminRequest::CallerRotate { caller: caller(id) }
}

fn off_and_on(target: &DisableTarget) -> [AdminRequest; 2] {
    let (target, back) = (target.clone(), target.clone());
    [
        AdminRequest::Disable { target, cut: false },
        AdminRequest::Enable { target: back },
    ]
}

/// It would open one that nothing ends any more, or bring back a link and
/// accept the notice of an account that was taken away, also when that is back
/// by the time its turn comes.
#[test]
fn a_login_admitted_before_a_withdrawal_does_not_start_after() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let ask = |request: &AdminRequest| admin(&state, &local(), None, request);
    let AdminResponse::LoginOffer {
        notice_revision, ..
    } = ask(&AdminRequest::LoginOffer {
        account: account("claude"),
    })
    else {
        panic!("expected the notice");
    };
    let start = AdminRequest::LoginStart {
        account: account("claude"),
        notice_revision,
        replace_newer: false,
    };
    let accepted = || {
        let status = ask(&AdminRequest::Status {
            accounts: vec![account("claude")],
        });
        let AdminResponse::Status { rows } = status else {
            panic!("expected the status");
        };
        let profile = rows[0].facts.profile.clone();
        profile.unwrap().consent == plakous::gateway::protocol::facts::Consent::Current
    };
    let login = |id: &str, accounts: Vec<AccountGlob>| AdminRequest::CallerLogin {
        caller: caller(id),
        accounts,
    };
    let claude = || vec![AccountGlob::Exact(account("claude"))];
    let one = |id: &str| DisableTarget::Caller { caller: caller(id) };
    let on = |on: &str| DisableTarget::Account {
        account: account(on),
    };
    let [stop, _] = off_and_on(&one("stopped"));
    for (id, changes) in [
        ("off", vec![login("off", vec![])]),
        ("back", vec![login("back", vec![]), login("back", claude())]),
        (
            "rm",
            vec![AdminRequest::CallerRemove {
                caller: caller("rm"),
            }],
        ),
        ("rotated", vec![rotate("rotated")]),
        ("stopped", vec![stop]),
        ("caller", Vec::from(off_and_on(&one("caller")))),
        ("account", Vec::from(off_and_on(&on("claude")))),
        ("all", Vec::from(off_and_on(&DisableTarget::All {}))),
    ] {
        let key = mint(&state, id, "relay:*,login:claude", "127.0.0.1");
        let record = admitted(&state, &key);
        for change in &changes {
            ask(change);
        }
        let answer = late(&state, &record, &start);
        assert_eq!(answer, Err(GatewayRefusal::ScopeDenied {}), "{id}");
        assert!(!accepted(), "{id}");
    }

    // What was taken from another caller, or on another account, is none of
    // its business, nor is what was taken before.
    let key = mint(&state, "app", "relay:*,login:claude", "127.0.0.1");
    for change in off_and_on(&on("claude")) {
        ask(&change);
    }
    let record = admitted(&state, &key);
    ask(&rotate("off"));
    for change in off_and_on(&on("codex")) {
        ask(&change);
    }
    let answer = late(&state, &record, &start);
    assert!(matches!(answer, Ok(AdminResponse::Challenge { .. })));
    assert!(accepted());
}

/// A remote caller may repeat it as often as it likes, and every call copies
/// the record of its caller.
#[test]
fn a_repeated_disable_is_no_withdrawal_and_leaves_every_caller_as_it_was() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = |id, scopes| mint(&state, id, scopes, "127.0.0.1");
    let admin_of_claude = key("admin", "admin:claude");
    let both = key("both", "relay:*,login:claude,login:codex");
    let codex = key("codex", "relay:*,login:codex");
    let relay = key("relay", "relay:*");
    let are = |keys: &[&String]| {
        let records = keys
            .iter()
            .map(|key| format!("{:?}", admitted(&state, key)));
        records.collect::<Vec<_>>()
    };
    let disable = || {
        let request = AdminRequest::Disable {
            target: DisableTarget::Account {
                account: account("claude"),
            },
            cut: false,
        };
        assert_eq!(call(&state, &admin_of_claude, &request).status, 200);
    };
    let untouched = are(&[&codex, &relay]);
    disable();
    assert_eq!(are(&[&codex, &relay]), untouched);
    let all = [&admin_of_claude, &both, &codex, &relay];
    let once = are(&all);
    for _ in 0..20 {
        disable();
    }
    assert_eq!(are(&all), once);
}

/// It is told of no account that was taken away since.
#[test]
fn a_report_admitted_before_a_withdrawal_does_not_tell_what_went() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    // `codex` is left to it, so that it may still ask.
    let scopes = "relay:*,admin:codex,login:claude";
    let key = mint(&state, "app", scopes, "127.0.0.1");
    let attempt = seed(&state, "app", "claude");
    let record = admitted(&state, &key);
    give(&state, "app", &[]);
    assert_eq!(
        late(&state, &record, &REPORT),
        Ok(AdminResponse::LoginReport { logins: vec![] })
    );
    give(&state, "app", &["claude"]);
    let cancelled = told(&attempt, "claude", LoginPhase::Cancelled);
    assert_eq!(report(&state, &key), [cancelled]);
}

/// As it may not poll that one either. Those on other accounts are told.
#[test]
fn a_report_tells_nothing_of_an_account_that_the_kill_switch_stops() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let scopes = "relay:*,login:claude,login:codex";
    let key = mint(&state, "app", scopes, "127.0.0.1");
    let [claude, codex] = ["claude", "codex"].map(|on| seed(&state, "app", on));
    let [stop, back] = off_and_on(&DisableTarget::Account {
        account: account("claude"),
    });
    let record = admitted(&state, &key);
    admin(&state, &local(), None, &stop);
    let open = told(&codex, "codex", LoginPhase::AwaitingInput);
    assert_eq!(report(&state, &key), std::slice::from_ref(&open));
    let logins = vec![open.clone()];
    let answer = late(&state, &record, &REPORT);
    assert_eq!(answer, Ok(AdminResponse::LoginReport { logins }));

    admin(&state, &local(), None, &back);
    let cancelled = told(&claude, "claude", LoginPhase::Cancelled);
    assert_eq!(report(&state, &key), [open, cancelled]);
}

/// Its caller and scopes are the same, and the login is one of whoever has the
/// new key.
#[test]
fn a_call_admitted_with_a_key_that_was_replaced_since_reaches_no_login() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "app", "relay:*,login:claude", "127.0.0.1");
    let record = admitted(&state, &key);
    let rotated = admin(&state, &local(), None, &rotate("app"));
    let AdminResponse::CallerKeyIssued { key, .. } = rotated else {
        panic!("expected a new key");
    };
    let attempt = seed(&state, "app", "claude");
    for request in on_attempt(&attempt).into_iter().chain([REPORT]) {
        let answer = late(&state, &record, &request);
        assert_eq!(answer, Err(GatewayRefusal::ScopeDenied {}), "{request:?}");
    }
    let open = told(&attempt, "claude", LoginPhase::AwaitingInput);
    assert_eq!(report(&state, key.expose()), [open]);
}

/// The call was let in before, and waits for its turn.
#[test]
fn the_kill_switch_stops_a_call_that_waits_for_its_turn() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "app", "relay:*,login:claude", "127.0.0.1");
    seed(&state, "app", "claude");
    let record = admitted(&state, &key);
    let release = busy(&state);
    let answer = std::thread::scope(|scope| {
        let waits = scope.spawn(|| late(&state, &record, &REPORT));
        // Counted just before it is let in.
        while state.inflight.load(std::sync::atomic::Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let [stop, _] = off_and_on(&DisableTarget::Caller {
            caller: caller("app"),
        });
        admin(&state, &local(), None, &stop);
        drop(release);
        waits.join().unwrap()
    });
    assert_eq!(answer, Err(GatewayRefusal::ScopeDenied {}));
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
        REPORT,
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
