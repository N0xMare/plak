use serde_json::{Value, json};

use super::*;
use crate::{Action, Change, Client, LinkEvent};

const NOW: u64 = 1_800_000_000;
const LIST: &str = "/api/gateway/accounts";
const NOTHING: [&str; 0] = [];

/// A host whose routes answer when the test says so.
#[derive(Default)]
struct Host {
    client: Client,
    now: u64,
    asked: Vec<(Ticket, Call)>,
}

impl Host {
    /// The routes that `action` called.
    fn does(&mut self, action: Action) -> Vec<String> {
        let mut called = Vec::new();
        for change in self.client.apply(action, NOW + self.now) {
            if let Change::Call { ticket, call } = change {
                called.push(format!("{} {}", call.method, call.path));
                self.asked.push((ticket, call));
            }
        }
        called
    }

    /// Answers the last call of `path` and tells the routes that were called then.
    fn answers(&mut self, path: &str, answer: Result<Value, NoAnswer>) -> Vec<String> {
        let at = self.asked.iter().rposition(|(_, call)| call.path == path);
        let (ticket, _) = self.asked.remove(at.unwrap());
        let answer = answer.map(|value| Body {
            value,
            revision: None,
        });
        self.does(Action::Called { ticket, answer })
    }

    fn lists(&mut self, rows: &[Value]) -> Vec<String> {
        let list = json!({"gateway": "reachable", "latency_ms": 4, "accounts": rows});
        self.answers(LIST, Ok(list))
    }

    fn tells(&mut self, name: &str, allowance: Value) {
        let mut row = row(name, "ready");
        row["allowance"] = allowance;
        self.tells_row(&row);
    }

    fn tells_row(&mut self, row: &Value) {
        let path = path(row["account"].as_str().unwrap());
        self.answers(&path, Ok(json!({"account": row})));
    }

    fn account(&self, name: &str) -> &Account {
        let mut all = self.client.accounts().all().iter();
        all.find(|account| account.name == name).unwrap()
    }

    /// What is left of the only limit of `name`.
    fn left(&self, name: &str) -> Option<u8> {
        self.account(name).limits()?.all[0].left
    }
}

fn path(name: &str) -> String {
    format!("/api/gateway/account/{name}")
}

fn row(name: &str, status: &str) -> Value {
    let provider = name.split('/').next();
    let login = ["claude", "codex", "grok"].map(Some).contains(&provider);
    let credential = if login { "subscription" } else { "api_key" };
    json!({"account": name, "provider": provider, "credential": credential,
        "status": status, "consent": null, "ready": status == "ready", "email": null,
        "plan": null})
}

fn meter(left: impl Into<Value>, resets: impl Into<Value>) -> Value {
    json!({"kind": "meters", "observed_at": (NOW - 5) * 1000, "unavailable": null, "balances": [],
        "meters": [{"label": "5h limit", "group": null, "percent_left": left.into(),
            "resets_at": resets.into()}]})
}

fn unavailable(why: &str) -> Value {
    json!({"kind": "meters", "observed_at": null, "unavailable": why})
}

#[test]
fn accounts_are_read_after_their_list_and_again_when_a_minute_has_passed() {
    let mut host = Host::default();
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
    assert!(
        host.does(Action::LoadAccounts).is_empty(),
        "it is asked for"
    );
    let rows = [
        row("grok", "ready"),
        row("claude/b", "ready"),
        row("claude/a", "ready"),
    ];
    assert_eq!(
        host.lists(&rows),
        ["grok", "claude/b", "claude/a"].map(|name| format!("GET {}", path(name)))
    );
    let all = host.client.accounts().all().iter();
    let names: Vec<_> = all.map(|account| &*account.name).collect();
    assert_eq!(
        names,
        ["claude/b", "claude/a", "grok"],
        "as listed in each family"
    );
    host.tells("claude/a", meter(80, ()));

    host.now = 59;
    assert_eq!(host.does(Action::LoadAccounts), NOTHING);
    host.now = 60;
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
    // Those still being read are not asked for twice.
    assert_eq!(host.lists(&rows), [format!("GET {}", path("claude/a"))]);
    assert_eq!(
        host.left("claude/a"),
        Some(80),
        "the old one stays meanwhile"
    );
    host.tells("claude/a", meter(79, ()));
    assert_eq!(host.left("claude/a"), Some(79));

    host.now = 120;
    host.does(Action::LoadAccounts);
    host.lists(&rows[..1]);
    assert_eq!(host.client.accounts().all().len(), 1, "one was removed");
}

#[test]
fn accounts_are_read_again_after_the_clock_was_set_back() {
    let mut host = Host {
        now: 86_400,
        ..Host::default()
    };
    host.does(Action::LoadAccounts);
    let rows = [row("claude", "ready")];
    host.lists(&rows);
    host.tells("claude", meter(80, ()));
    host.now = 100;
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
    assert_eq!(host.lists(&rows), [format!("GET {}", path("claude"))]);
    host.tells("claude", meter(70, ()));
    assert_eq!(host.left("claude"), Some(70));
}

#[test]
fn what_was_asked_for_last_stands_whenever_it_is_answered() {
    let ran_out = [row("claude", "refresh_required")];
    let listed = || {
        let mut host = Host::default();
        host.does(Action::LoadAccounts);
        host.lists(&ran_out);
        host.tells_row(&ran_out[0]);
        host.now = 100;
        host
    };
    // The account answers before the list that was asked for earlier.
    let mut host = listed();
    host.does(Action::RefreshAccounts(None));
    host.tells("claude", meter(80, ()));
    assert_eq!(host.lists(&ran_out), NOTHING);
    assert!(host.account("claude").ready);
    assert!(!host.client.accounts().refreshing());
    // One that failed knows less than the list.
    host.does(Action::RefreshAccounts(None));
    host.answers(&path("claude"), Err(NoAnswer::Unknown("timeout".into())));
    assert_eq!(host.lists(&ran_out), NOTHING);
    assert!(!host.account("claude").ready);
    assert_eq!(host.account("claude").error(), Some("timeout"));

    // The list was asked for after the account and answers first: they
    // overlap, so the account is read once more.
    let mut host = listed();
    host.does(Action::RefreshAccounts(Some("claude".into())));
    host.does(Action::LoadAccounts);
    assert_eq!(host.lists(&[row("claude", "revoked")]), NOTHING, "it runs");
    let mut old = row("claude", "ready");
    old["allowance"] = meter(80, ());
    let answer = Ok(json!({"account": old}));
    assert_eq!(
        host.answers(&path("claude"), answer),
        [format!("GET {}", path("claude"))]
    );
    let account = host.account("claude");
    assert_eq!(account.status, AccountStatus::Revoked);
    assert!(account.refreshing() && account.loading() && account.limits().is_none());
    host.tells("claude", meter(70, ()));
    let account = host.account("claude");
    assert!(account.ready && !account.refreshing() && !account.loading());
    assert_eq!(host.left("claude"), Some(70));
}

#[test]
fn a_refresh_renews_logins_and_asks_for_each_account_once() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let rows = [row("claude", "ready"), row("codex", "ready")];
    host.lists(&rows);
    host.tells("claude", meter(80, ()));
    host.tells("codex", meter(70, ()));

    let one = Action::RefreshAccounts(Some("codex".into()));
    assert_eq!(host.does(one.clone()), [format!("POST {}", path("codex"))]);
    assert_eq!(host.does(one), NOTHING, "it runs");
    assert!(host.account("codex").refreshing() && !host.account("claude").refreshing());
    assert_eq!(host.left("codex"), Some(70));

    assert_eq!(
        host.does(Action::RefreshAccounts(None)),
        [format!("GET {LIST}"), format!("POST {}", path("claude"))]
    );
    assert!(host.client.accounts().refreshing());
    host.tells("claude", meter(60, ()));
    assert_eq!(host.lists(&rows), NOTHING, "both were asked for already");
    // Its refresh began before the list, so it is read once more after it.
    host.tells("codex", meter(55, ()));
    assert!(host.client.accounts().refreshing());
    host.tells("codex", meter(50, ()));
    assert_eq!(
        (host.left("claude"), host.left("codex")),
        (Some(60), Some(50))
    );
    assert!(!host.client.accounts().refreshing() && !host.account("codex").refreshing());
}

#[test]
fn a_refresh_of_all_runs_once_and_until_its_last_account_is_read() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let mut rows = vec![row("claude", "ready"), row("codex", "ready")];
    host.lists(&rows);
    host.tells("claude", meter(80, ()));
    host.tells("codex", meter(70, ()));
    let all = || Action::RefreshAccounts(None);

    // One that is refreshed already, since before the list is asked for.
    host.now = 100;
    host.does(Action::RefreshAccounts(Some("codex".into())));
    host.now = 105;
    assert_eq!(host.does(all()).len(), 2);
    host.now = 106;
    host.tells("codex", meter(60, ()));
    host.tells("claude", meter(60, ()));
    assert_eq!(host.does(all()), NOTHING, "it still reads the list");
    // One that is new in the list belongs to it.
    rows.push(row("grok", "ready"));
    host.now = 107;
    assert_eq!(
        host.lists(&rows),
        [
            format!("GET {}", path("codex")),
            format!("POST {}", path("grok"))
        ],
        "codex answered to a call from before the list"
    );
    host.tells("codex", meter(60, ()));
    host.now = 300;
    assert_eq!(host.does(all()), NOTHING, "it still reads grok");
    assert_eq!(host.does(Action::LoadAccounts), NOTHING);
    assert!(host.client.accounts().refreshing());
    host.tells("grok", meter(60, ()));
    assert!(!host.client.accounts().refreshing());

    // One that fails ends too.
    assert_eq!(host.does(all()).len(), 4);
    for name in ["claude", "codex", "grok"] {
        host.answers(&path(name), Err(NoAnswer::Unknown("timeout".into())));
    }
    assert!(host.client.accounts().refreshing());
    host.answers(LIST, Err(NoAnswer::Unknown("timeout".into())));
    assert!(!host.client.accounts().refreshing());
}

#[test]
fn what_is_read_of_an_account_leaves_the_list_as_it_was() {
    let mut client = Client::default();
    let told = json!({"gateway": "reachable", "accounts": [row("claude", "ready")],
        "account": row("claude", "ready")});
    let mut asked = client.apply(Action::LoadAccounts, NOW);
    for expected in [Change::Accounts, Change::Allowance] {
        let ticket = asked.iter().find_map(|change| match change {
            Change::Call { ticket, .. } => Some(*ticket),
            _ => None,
        });
        let body = Body {
            value: told.clone(),
            revision: None,
        };
        let answer = Ok(body);
        let ticket = ticket.unwrap();
        asked = client.apply(Action::Called { ticket, answer }, NOW);
        assert_eq!(asked.last(), Some(&expected));
    }
}

#[test]
fn a_name_that_no_gateway_gives_is_in_no_route_or_command() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let long = "a".repeat(33);
    let not = [
        "",
        "/",
        "claude/",
        "/one",
        "Claude",
        "claude/a/b",
        "claude/one;ls",
        "claude/../settings",
        "claude one",
        "claude/-a",
        "2claude",
        &long,
    ];
    let longest = format!("{}/{}", &long[1..], &long[1..]);
    let names = not.iter().copied().chain([&*longest, "mcp-docs"]);
    let rows: Vec<_> = names.map(|name| row(name, "signed_out")).collect();
    let called = host.lists(&rows);
    assert_eq!(
        called,
        [&*longest, "mcp-docs"].map(|name| format!("GET {}", path(name)))
    );
    let all = host.client.accounts().all().iter();
    assert_eq!(
        all.map(|account| &*account.name).collect::<Vec<_>>(),
        [&*longest, "mcp-docs"]
    );
    // Nor when one account answers in the name of another.
    host.answers(
        &path("mcp-docs"),
        Ok(json!({"account": row("a;b", "signed_out")})),
    );
    let docs = host.account("mcp-docs");
    assert_eq!(
        docs.error(),
        Some("the host sent what this client cannot read")
    );
    assert_eq!(
        docs.fix(),
        Some(Fix::Run("plak-gateway key set mcp-docs".into()))
    );
}

#[test]
fn what_was_read_stays_when_it_cannot_be_read_again() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    host.lists(&[row("claude", "ready")]);
    host.tells("claude", meter(80, ()));
    let down = |error: Value| Ok(json!({"gateway": "unreachable", "error": error}));
    let refresh = || Action::RefreshAccounts(Some("claude".into()));
    for (answer, error) in [
        (Err(NoAnswer::Unknown("timeout".into())), "timeout"),
        (down(json!(null)), "the gateway is unreachable"),
        (
            down(json!("rate_limited")),
            "the gateway refused: rate limited",
        ),
        (Ok(json!({})), "the host sent what this client cannot read"),
    ] {
        host.does(refresh());
        host.answers(&path("claude"), answer);
        let account = host.account("claude");
        assert_eq!(account.error(), Some(error));
        assert!(!account.loading() && !account.refreshing());
        assert_eq!(host.left("claude"), Some(80));
    }
    host.now = 300;
    host.does(refresh());
    host.tells("claude", unavailable("provider-unavailable"));
    let account = host.account("claude");
    assert_eq!(account.error(), Some("provider unavailable"));
    assert_eq!(
        account.limits().unwrap().told_at,
        Some(NOW - 5),
        "they are as old as they were"
    );

    // With a login that ran out the gateway cannot read them either.
    host.does(refresh());
    host.tells_row(&row("claude", "refresh_required"));
    assert_eq!(host.left("claude"), Some(80));

    host.does(Action::LoadAccounts);
    host.answers(
        LIST,
        Ok(json!({"gateway": "reachable", "accounts": null, "accounts_error": "scope_denied"})),
    );
    let accounts = host.client.accounts();
    let gateway = accounts.gateway().value().unwrap();
    assert_eq!(gateway.error.as_deref(), Some("scope_denied"));
    assert_eq!(accounts.all().len(), 1);
    host.does(refresh());
    host.tells("claude", meter(70, ()));
    assert_eq!(host.account("claude").error(), None);
}

#[test]
fn an_account_that_is_not_ready_tells_what_makes_it_so() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    host.lists(&[row("claude/work", "ready")]);
    let mut told = row("claude/work", "ready");
    told["email"] = json!("me@example.invalid");
    told["allowance"] = meter(80, ());
    host.tells_row(&told);
    let run = |command: &str| Some(Fix::Run(command.into()));
    let mut no_consent = row("claude/work", "ready");
    no_consent["ready"] = json!(false);
    let mut unknown = row("later", "unknown");
    unknown["credential"] = json!(null);
    for (row, fix) in [
        (row("claude/work", "ready"), None),
        (row("claude/work", "refreshing"), None),
        (row("claude/work", "later_status"), None),
        (row("claude/work", "refresh_required"), Some(Fix::Refresh)),
        (no_consent, run("plak-gateway login claude/work")),
        (
            row("claude/work", "revoked"),
            run("plak-gateway login claude/work"),
        ),
        (row("codex", "signed_out"), run("plak-gateway login codex")),
        (
            row("openai/two", "signed_out"),
            run("plak-gateway key set openai/two"),
        ),
        (
            row("mcp-docs", "signed_out"),
            run("plak-gateway key set mcp-docs"),
        ),
        (unknown, None),
    ] {
        let name = row["account"].as_str().unwrap().to_owned();
        host.now += 60;
        host.does(Action::LoadAccounts);
        host.lists(&[row]);
        let account = host.account(&name);
        assert_eq!(account.fix(), fix, "{name} {:?}", account.status);
        if name == "claude/work" {
            let kept = !matches!(fix, Some(Fix::Run(_)));
            assert_eq!(
                (account.limits().is_some(), account.email.is_some()),
                (kept, kept)
            );
        }
        host.asked.clear();
    }
}

#[test]
fn a_limit_tells_only_what_the_provider_did() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    host.lists(&[row("claude", "ready"), row("openrouter", "ready")]);
    let told = |text: &str| Reset::Told(text.into());
    for (left, resets, expected) in [
        (json!(null), json!(null), (None, None)),
        (
            json!(0),
            json!("2027-01-15T10:00:00+02:00"),
            (Some(0), Some(Reset::At(NOW))),
        ),
        (
            json!(99.6),
            json!("05:46 on 15 Jan"),
            (Some(99), Some(told("05:46 on 15 Jan"))),
        ),
    ] {
        host.does(Action::RefreshAccounts(Some("claude".into())));
        host.tells("claude", meter(left, resets));
        let limit = &host.account("claude").limits().unwrap().all[0];
        assert_eq!((limit.left, limit.resets.clone()), expected);
    }

    // A cap of nothing has no share that is left.
    let money = |limit: Value, left: Value, today: Value| {
        json!({"kind": "openrouter", "observed_at": null, "unavailable": null,
            "limit_usd": limit, "remaining_usd": left, "limit_reset": "monthly",
            "usage_daily_usd": today, "usage_usd": null})
    };
    let figure = |label: &str, value: &str| Figure {
        label: label.into(),
        value: value.into(),
    };
    for (limit, left, today, share, cap, spent) in [
        (8.0, 2.0, 0.5, Some(25), ("of $8.00 left", "$2.00"), "$0.50"),
        (0.0, 0.0, 0.004, None, ("of $0.00 left", "$0.00"), "< $0.01"),
        (0.0, 3.0, 0.01, None, ("of $0.00 left", "$3.00"), "$0.01"),
        (5.0, 0.0, 0.0, Some(0), ("of $5.00 left", "$0.00"), "$0.00"),
    ] {
        host.does(Action::RefreshAccounts(Some("openrouter".into())));
        host.tells("openrouter", money(json!(limit), json!(left), json!(today)));
        let limits = host.account("openrouter").limits().unwrap();
        assert_eq!(limits.told_at, Some(NOW));
        assert_eq!(limits.spent, [figure("Today", spent)]);
        let credit = &limits.all[0];
        assert_eq!(
            (credit.left, &credit.resets),
            (share, &Some(told("monthly")))
        );
        assert_eq!(credit.amounts, [figure(cap.0, cap.1)]);
    }
    host.does(Action::RefreshAccounts(Some("openrouter".into())));
    host.tells("openrouter", money(json!(null), json!(null), json!(1)));
    let without = host.account("openrouter").limits().unwrap().clone();
    assert_eq!((&without.all, without.spent.len()), (&vec![], 1));
    // What failed says nothing of the money, and that stays.
    let mut failed = money(json!(null), json!(null), json!(null));
    failed["unavailable"] = json!("rate_limited");
    host.does(Action::RefreshAccounts(Some("openrouter".into())));
    host.tells("openrouter", failed);
    let account = host.account("openrouter");
    assert_eq!(
        (account.limits(), account.error()),
        (Some(&without), Some("rate limited"))
    );
}

#[test]
fn a_limit_is_used_up_only_when_nothing_is_left() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    host.lists(&[row("claude", "ready"), row("openrouter", "ready")]);
    for (used, left, expected) in [
        // The gateway rounds both down: this is what it tells of 99.6% used.
        (json!(99), json!(0), (Some(0), false)),
        (json!(100), json!(0), (Some(0), true)),
        (json!(98), json!(1), (Some(1), false)),
        (json!(null), json!(0), (Some(0), true)),
        (json!(null), json!(null), (None, false)),
    ] {
        let mut told = meter(left, ());
        told["meters"][0]["percent_used"] = used.clone();
        host.does(Action::RefreshAccounts(Some("claude".into())));
        host.tells("claude", told);
        let limit = &host.account("claude").limits().unwrap().all[0];
        assert_eq!((limit.left, limit.used_up), expected, "{used} used");
    }
    for (cap, left, expected) in [
        (100.0, 0.5, (Some(0), false)),
        (100.0, 0.0, (Some(0), true)),
        (0.0, 0.0, (None, true)),
        (0.0, 3.0, (None, false)),
    ] {
        let told = json!({"kind": "openrouter", "limit_usd": cap, "remaining_usd": left});
        host.does(Action::RefreshAccounts(Some("openrouter".into())));
        host.tells("openrouter", told);
        let limit = &host.account("openrouter").limits().unwrap().all[0];
        assert_eq!((limit.left, limit.used_up), expected, "{left} of {cap}");
    }
}

#[test]
fn a_sum_of_costs_tells_of_how_many_turns_it_is() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let used = |turns: u64, cost: Value, priced: Value| {
        let mut used = json!({"turns": turns, "input_tokens": 1, "output_tokens": 1,
            "cached_input_tokens": 0, "cost_micros": cost});
        if !priced.is_null() {
            used["costed_turns"] = priced;
        }
        used
    };
    host.answers(
        LIST,
        Ok(json!({"gateway": "reachable", "accounts": [], "usage": {
            "24h": {"claude": used(41, json!(null), json!(0)),
                "openrouter": used(7, json!(523), json!(3))},
            // From a host that does not tell how many have a price.
            "7d": {"claude": used(41, json!(null), json!(null))},
            "30d": {"claude": used(41, json!(null), json!(null)),
                "openrouter": used(7, json!(523), json!(null))}}})),
    );
    let told = host.client.accounts().gateway().value().unwrap();
    let usage = told.usage.as_ref().unwrap();
    let of = |period, name| usage.of(period, name).unwrap().costed();
    let total = |period| {
        let total = usage.total(period).unwrap();
        (total.turns, total.cost_micros, total.costed())
    };
    assert_eq!(total(Period::Day), (48, Some(523), Some(3)));
    assert_eq!(of(Period::Day, "openrouter"), Some(3));
    assert_eq!(total(Period::Week), (41, None, Some(0)));
    assert_eq!(total(Period::Month), (48, Some(523), None));
    assert_eq!(of(Period::Month, "openrouter"), None);
}

#[test]
fn an_account_without_limits_was_told_nothing() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    host.lists(&[row("openai", "ready"), row("claude", "signed_out")]);
    assert_eq!(host.account("openai").limits(), None, "it is not read yet");
    host.tells_row(&row("openai", "ready"));
    host.tells_row(&row("claude", "signed_out"));
    assert_eq!(host.account("openai").limits(), Some(&Limits::default()));
    assert_eq!(host.account("openai").limits().unwrap().told_at, None);
    assert_eq!(host.account("claude").limits(), None);
}

#[test]
fn each_account_is_listed_with_its_provider_or_as_a_key() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let names = [
        "mcp-docs",
        "xai-api",
        "openai-compat",
        "openrouter/two",
        "grok/two",
        "codex",
        "claude",
    ];
    let mut rows: Vec<Value> = names.into_iter().map(|name| row(name, "ready")).collect();
    // An older gateway may still report a legacy API-key or unknown account;
    // the UI model classifies it without panicking.
    rows.push(row("legacy-key", "ready"));
    rows.push(json!({
        "account": "legacy-unknown",
        "provider": "legacy-unknown",
        "credential": null,
        "status": "signed_out",
        "consent": null,
        "ready": false,
        "email": null,
        "plan": null
    }));
    host.lists(&rows);
    let all = host.client.accounts().all().iter();
    let families: Vec<_> = all
        .map(|account| (&*account.name, account.family))
        .collect();
    assert_eq!(
        families,
        [
            ("claude", Family::Claude),
            ("codex", Family::Codex),
            ("grok/two", Family::Grok),
            ("openrouter/two", Family::OpenRouter),
            ("mcp-docs", Family::ApiKeys),
            ("xai-api", Family::ApiKeys),
            ("openai-compat", Family::ApiKeys),
            ("legacy-key", Family::ApiKeys),
            ("legacy-unknown", Family::Other),
        ]
    );
}

#[test]
fn use_adds_up_with_the_accounts_that_are_gone_and_is_unknown_when_untold() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let used = |turns: u64, cost: Value| {
        json!({"turns": turns, "model_calls": 9, "input_tokens": 100, "output_tokens": 10,
            "reasoning_tokens": 0, "cached_input_tokens": 40, "cache_write_tokens": 0,
            "cost_micros": cost})
    };
    host.answers(
        LIST,
        Ok(json!({"gateway": "reachable", "accounts": [row("claude", "ready"), row("codex", "ready")],
            "usage": {"24h": {"claude": used(2, json!(null)), "gone": used(3, json!(700))},
                "7d": {}}})),
    );
    let accounts = host.client.accounts();
    let usage = accounts.gateway().value().unwrap().usage.as_ref().unwrap();
    let gone = Used {
        turns: 3,
        input_tokens: 100,
        cached_input_tokens: 40,
        output_tokens: 10,
        cost_micros: Some(700),
        costed_turns: None,
    };
    let all = Used {
        turns: 5,
        input_tokens: 200,
        cached_input_tokens: 80,
        output_tokens: 20,
        cost_micros: Some(700),
        costed_turns: None,
    };
    assert_eq!(usage.total(Period::Day), Some(all));
    assert_eq!(
        accounts.unlisted(Period::Day).collect::<Vec<_>>(),
        [("gone", gone)]
    );
    assert_eq!(usage.of(Period::Day, "claude").unwrap().cost_micros, None);
    assert_eq!(usage.of(Period::Day, "codex"), Some(Used::default()));
    assert_eq!(usage.total(Period::Week), Some(Used::default()));
    assert_eq!(
        (
            usage.total(Period::Month),
            usage.of(Period::Month, "claude")
        ),
        (None, None)
    );
    // It is known no longer when its gateway is down, but what was read stays.
    let all = usage.clone();
    host.now = 60;
    host.does(Action::LoadAccounts);
    host.answers(LIST, Ok(json!({"gateway": "unreachable"})));
    let gateway = host.client.accounts().gateway().value().unwrap();
    assert_eq!(
        (gateway.state, &gateway.usage),
        (GatewayState::Unreachable, &Some(all))
    );
}

#[test]
fn a_failed_list_or_a_new_connection_lets_accounts_load_again() {
    let mut host = Host::default();
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
    host.answers(LIST, Err(NoAnswer::Unknown("timeout".into())));
    assert_eq!(host.client.accounts().gateway().error(), Some("timeout"));
    // Failing does not lock out retries for a minute.
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
    host.answers(LIST, Ok(json!({})));
    assert_eq!(host.does(Action::LoadNewSession), [format!("GET {LIST}")]);

    let rows = [row("claude", "ready")];
    host.lists(&rows);
    host.tells("claude", meter(80, ()));
    assert_eq!(host.does(Action::LoadAccounts), NOTHING);

    // Reconnecting invalidates the 60-second freshness window.
    host.does(Action::Link(LinkEvent::Connected(Vec::new())));
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
    host.lists(&rows);
    host.tells("claude", meter(80, ()));

    // A failed full refresh clears both refreshing and asked_at.
    assert_eq!(
        host.does(Action::RefreshAccounts(None)),
        [format!("GET {LIST}"), format!("POST {}", path("claude"))]
    );
    assert!(host.client.accounts().refreshing());
    host.answers(&path("claude"), Err(NoAnswer::Unknown("timeout".into())));
    host.answers(LIST, Err(NoAnswer::Unknown("timeout".into())));
    assert!(!host.client.accounts().refreshing());
    assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
}

#[test]
fn huge_usage_numbers_saturate_without_overflow() {
    let mut host = Host::default();
    host.does(Action::LoadAccounts);
    let max = json!({
        "turns": u64::MAX,
        "input_tokens": u64::MAX,
        "cached_input_tokens": u64::MAX,
        "output_tokens": u64::MAX,
        "cost_micros": u64::MAX,
        "costed_turns": u64::MAX,
    });
    host.answers(
        LIST,
        Ok(json!({
            "gateway": "reachable",
            "accounts": [],
            "usage": {"24h": {"claude": max, "codex": max}},
        })),
    );
    let usage = host
        .client
        .accounts()
        .gateway()
        .value()
        .unwrap()
        .usage
        .as_ref()
        .unwrap();
    let total = usage.total(Period::Day).unwrap();
    assert_eq!(
        total,
        Used {
            turns: u64::MAX,
            input_tokens: u64::MAX,
            cached_input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cost_micros: Some(u64::MAX),
            costed_turns: Some(u64::MAX),
        }
    );
    assert_eq!(total.costed(), Some(u64::MAX));
}

#[test]
fn an_unreachable_or_accountless_gateway_answer_does_not_lock_out_reloads() {
    for reply in [
        json!({"gateway": "unreachable"}),
        json!({"gateway": "unreachable", "accounts": []}),
        json!({"gateway": "reachable", "accounts": null}),
    ] {
        let mut host = Host::default();
        assert_eq!(host.does(Action::LoadAccounts), [format!("GET {LIST}")]);
        host.answers(LIST, Ok(reply.clone()));
        assert_eq!(
            host.does(Action::LoadAccounts),
            [format!("GET {LIST}")],
            "reply {reply} must not lock out reloads for 60s"
        );
    }
}
