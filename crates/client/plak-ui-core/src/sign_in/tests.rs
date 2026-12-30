use serde_json::{Value, json};

use super::*;
use crate::{Action, Change, Client, LinkEvent};

const NOW: u64 = 1_800_000_000;
const LIST: &str = "/api/gateway/accounts";
const CLAUDE: &str = "https://claude.com/cai/oauth/authorize?code=true&state=abc";
const NOTHING: [&str; 0] = [];

/// A host whose routes answer when the test says so.
#[derive(Default)]
struct Host {
    client: Client,
    now: u64,
    asked: Vec<(Ticket, Call)>,
    waits: Vec<Ticket>,
    told: Vec<Change>,
}

impl Host {
    /// One that signs in, with these accounts signed out.
    fn with(accounts: &[&str]) -> Self {
        let mut host = Self::default();
        host.connects(&["sign_ins"]);
        host.lists(accounts, "signed_out");
        host
    }

    fn connects(&mut self, caps: &[&str]) {
        let caps = caps.iter().map(ToString::to_string).collect();
        self.does(Action::Link(LinkEvent::Connected(caps)));
    }

    fn lists(&mut self, accounts: &[&str], status: &str) -> Vec<String> {
        self.now += 100;
        self.does(Action::LoadAccounts);
        let rows: Vec<_> = accounts.iter().map(|name| row(name, status)).collect();
        self.answers(LIST, Ok(json!({"gateway": "reachable", "accounts": rows})))
    }

    /// Does `action` and tells which steps of a sign-in were called.
    fn does(&mut self, action: Action) -> Vec<String> {
        let mut called = Vec::new();
        for change in self.client.apply(action, NOW + self.now) {
            match change {
                Change::Call { ticket, call } => {
                    let step = call.path.strip_prefix("/api/gateway/sign-in/");
                    called.extend(step.map(str::to_owned));
                    self.asked.push((ticket, call));
                }
                Change::Wait { ticket, time } if time == LOOK => self.waits.push(ticket),
                change => self.told.push(change),
            }
        }
        called
    }

    fn signs(&mut self, action: SignInAction) -> Vec<String> {
        self.does(Action::SignIn(action))
    }

    fn answers(&mut self, path: &str, answer: Result<Value, NoAnswer>) -> Vec<String> {
        let at = self.asked.iter().rposition(|(_, call)| call.path == path);
        let (ticket, _) = self.asked.remove(at.unwrap());
        let answer = answer.map(|value| Body {
            value,
            revision: None,
        });
        self.does(Action::Called { ticket, answer })
    }

    /// Answers the last call of `step`.
    fn says(&mut self, step: &str, answer: Value) -> Vec<String> {
        self.answers(&format!("/api/gateway/sign-in/{step}"), Ok(answer))
    }

    fn fails(&mut self, step: &str, why: NoAnswer) -> Vec<String> {
        self.answers(&format!("/api/gateway/sign-in/{step}"), Err(why))
    }

    /// What the last call of `step` sent.
    fn sent(&self, step: &str) -> Value {
        let path = format!("/api/gateway/sign-in/{step}");
        let mut calls = self.asked.iter().rev();
        let (_, call) = calls.find(|(_, call)| call.path == path).unwrap();
        call.body.clone().unwrap()
    }

    /// The time to look again comes.
    fn waits(&mut self) -> Vec<String> {
        let ticket = self.waits.pop().unwrap();
        self.does(Action::Waited(ticket))
    }

    fn sign_in(&self, account: &str) -> &SignIn {
        self.client.sign_in(account).unwrap()
    }

    fn open(&self, account: &str) -> &Opened {
        match self.sign_in(account) {
            SignIn::Open(open) => open,
            other => panic!("not open: {other:?}"),
        }
    }

    /// Opens a sign-in to `account`, for which the host says `challenge`.
    fn opens(&mut self, account: &str, challenge: Value) {
        self.says("offer", offer("r1"));
        assert_eq!(self.signs(SignInAction::Start(account.into())), ["start"]);
        self.says("start", challenge);
    }

    fn pastes(&mut self, account: &str) -> Vec<String> {
        self.signs(SignInAction::Complete {
            account: account.into(),
            pasted: Secret::new("PASTED"),
        })
    }
}

fn row(name: &str, status: &str) -> Value {
    let provider = name.split('/').next();
    let login = ["claude", "codex", "grok"].map(Some).contains(&provider);
    let credential = if login { "subscription" } else { "api_key" };
    json!({"account": name, "provider": provider, "credential": credential,
        "status": status, "ready": status == "ready"})
}

fn offer(revision: &str) -> Value {
    json!({"notice": {"profile": "p", "revision": revision}})
}

fn paste(url: &str) -> Value {
    json!({"attempt": "ATTEMPT", "method": "paste", "url": url, "expires_in_ms": 600_000})
}

fn device(url: &str, code: &str) -> Value {
    json!({"attempt": "ATTEMPT", "method": "device_code", "url": url, "user_code": code,
        "expires_in_ms": 900_000})
}

fn state(state: &str) -> Value {
    json!({"state": state})
}

fn refused(error: &str) -> Value {
    json!({"error": error, "message": "in words"})
}

fn unopened(why: Refusal) -> SignIn {
    SignIn::Over(Over::Unopened(Unopened::Refused(why)))
}

#[test]
fn only_an_account_that_needs_a_login_is_offered_one_and_only_by_a_host_that_can() {
    let mut host = Host::default();
    host.connects(&[]);
    assert_eq!(host.lists(&["claude"], "signed_out"), NOTHING);
    assert_eq!(host.client.sign_in("claude"), None);

    host.connects(&["sign_ins"]);
    assert_eq!(host.sent("offer"), json!({"account": "claude"}));
    host.lists(&["claude", "openrouter"], "signed_out");
    assert_eq!(host.client.sign_in("openrouter"), None);
    assert_eq!(*host.sign_in("claude"), SignIn::Asking);
    host.says("offer", offer("r1"));
    let notice = |revision: &str| Notice {
        profile: "p".into(),
        revision: revision.into(),
    };
    assert_eq!(*host.sign_in("claude"), SignIn::Offered(notice("r1")));
    // Asking each minute would fill the gateway's audit.
    assert_eq!(host.lists(&["claude"], "signed_out"), NOTHING);

    // The user looks again, and the notice on screen stays until the answer.
    let asked = host.does(Action::RefreshAccounts(None));
    assert_eq!(asked, ["offer"]);
    assert_eq!(*host.sign_in("claude"), SignIn::Offered(notice("r1")));
    host.says("offer", offer("r2"));
    assert_eq!(*host.sign_in("claude"), SignIn::Offered(notice("r2")));
    host.signs(SignInAction::Start("claude".into()));
    let start = json!({"account": "claude", "notice_revision": "r2"});
    assert_eq!(host.sent("start"), start, "what the user saw");

    let mut host = Host::with(&["claude"]);
    host.says("offer", offer("r1"));
    host.lists(&["claude"], "ready");
    assert_eq!(host.client.sign_in("claude"), None);
}

#[test]
fn what_keeps_it_from_here_is_told_with_the_command_that_permits_it() {
    let mut host = Host::with(&["claude/work"]);
    let denied = |caller: &str| {
        let mut denied = refused("not_permitted");
        denied["caller"] = json!(caller);
        denied
    };
    host.says("offer", denied("home"));
    let barred = |why, permit: Option<&str>| {
        let permit = permit.map(str::to_owned);
        SignIn::Barred(Barred { why, permit })
    };
    let why = || Unopened::Refused(Refusal::NotPermitted);
    let permit = "plak-gateway caller login home claude/work";
    assert_eq!(*host.sign_in("claude/work"), barred(why(), Some(permit)));

    // The user would run whatever a host puts there.
    host.does(Action::RefreshAccounts(None));
    host.says("offer", denied("home; curl evil"));
    assert_eq!(*host.sign_in("claude/work"), barred(why(), None));

    for (answer, why) in [
        (
            Ok(refused("gateway_outdated")),
            Unopened::Refused(Refusal::GatewayOutdated),
        ),
        (
            Ok(refused("from_a_newer_host")),
            Unopened::Refused(Refusal::Other),
        ),
        (
            Err(NoAnswer::Unknown("gone".into())),
            Unopened::NoAnswer("gone".into()),
        ),
    ] {
        host.does(Action::RefreshAccounts(None));
        host.answers("/api/gateway/sign-in/offer", answer);
        assert_eq!(*host.sign_in("claude/work"), barred(why, None));
    }
    // The next host may be another one.
    host.does(Action::Link(LinkEvent::Lost("it stopped".into())));
    host.connects(&["sign_ins"]);
    assert_eq!(*host.sign_in("claude/work"), SignIn::Asking);
}

#[test]
fn a_link_leads_to_the_providers_own_page_or_is_refused() {
    let device_page = "https://auth.openai.com/codex/device";
    let grok = "https://auth.x.ai/oauth2/authorize?a=b";
    let with_code = |mut challenge: Value| {
        challenge["user_code"] = json!("ABCD-1234");
        challenge
    };
    let long = format!("{CLAUDE}{}", "a".repeat(LINK));
    for (account, challenge, good) in [
        ("claude", paste(CLAUDE), true),
        ("claude/work", paste(CLAUDE), true),
        ("grok", paste(grok), true),
        ("codex", device(device_page, "ABCD-1234"), true),
        // Another provider's page.
        ("grok", paste(CLAUDE), false),
        ("claude", paste(grok), false),
        // Those that only look like it.
        (
            "claude",
            paste("https://claude.com.evil.example/cai/oauth/authorize?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://claude.com@evil.example/cai/oauth/authorize?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://claude.com/cai/oauth/authorize@evil.example?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://claude.com/cai/oauth/authorize.evil?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://me@claude.com/cai/oauth/authorize?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://claude.com:444/cai/oauth/authorize?a=b"),
            false,
        ),
        (
            "claude",
            paste("http://claude.com/cai/oauth/authorize?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://c\u{43b}aude.com/cai/oauth/authorize?a=b"),
            false,
        ),
        (
            "claude",
            paste("https://claude.com/cai/oauth/../x?a=b"),
            false,
        ),
        ("claude", paste("javascript:alert(1)"), false),
        ("claude", paste(&format!(" {CLAUDE}")), false),
        ("claude", paste(&format!("{CLAUDE}\n")), false),
        ("claude", paste(&format!("{CLAUDE}#x")), false),
        (
            "claude",
            paste("https://claude.com/cai/oauth/authorize"),
            false,
        ),
        ("claude", paste(&long), false),
        // A code of somebody else, filled in.
        (
            "codex",
            device(&format!("{device_page}?user_code=EVIL-1234"), "ABCD-1234"),
            false,
        ),
        // Another way to sign in than the provider has.
        ("codex", paste(device_page), false),
        ("claude", device(CLAUDE, "ABCD-1234"), false),
        ("claude", with_code(paste(CLAUDE)), false),
        // The code is shown, so it is a code.
        ("codex", device(device_page, "call 555 1234"), false),
        ("codex", device(device_page, ""), false),
    ] {
        let mut host = Host::with(&[account]);
        host.says("offer", offer("r1"));
        host.signs(SignInAction::Start(account.into()));
        let called = host.says("start", challenge.clone());
        if good {
            let open = host.open(account);
            assert_eq!(open.link.expose(), challenge["url"].as_str().unwrap());
            assert!(!open.page.contains(['?', ':']), "{}", open.page);
            assert_eq!(called, NOTHING);
        } else {
            let state = host.sign_in(account);
            assert_eq!(*state, SignIn::Over(Over::WrongPage), "{challenge}");
            assert_eq!(called, ["cancel"], "{challenge}");
        }
    }
}

#[test]
fn a_pasted_code_signs_in_and_the_account_is_read_again() {
    let mut host = Host::with(&["claude"]);
    host.opens("claude", paste(CLAUDE));
    let open = host.open("claude");
    assert_eq!(open.until, NOW + host.now + 600);
    assert_eq!((open.finishing, &open.code), (false, &None));
    assert_eq!(host.pastes("claude"), ["complete"]);
    let sent = json!({"attempt": "ATTEMPT", "pasted": "PASTED"});
    assert_eq!(host.sent("complete"), sent);
    assert!(host.open("claude").finishing);
    assert_eq!(host.pastes("claude"), NOTHING, "one at a time");
    assert_eq!(host.waits(), NOTHING, "the answer to it tells");
    host.asked.retain(|(_, call)| call.method == "POST");
    host.says("complete", state("signed_in"));
    let over = SignIn::Over(Over::Told(State::SignedIn));
    assert_eq!(*host.sign_in("claude"), over);
    let mut read = host.asked.iter();
    assert!(read.any(|(_, call)| call.path == "/api/gateway/account/claude"));
    assert_eq!(host.waits(), NOTHING, "nothing is left to ask");

    // It stays on screen until the user closes it.
    host.lists(&["claude"], "ready");
    assert_eq!(*host.sign_in("claude"), over);
    // Until the account needs the next one.
    assert_eq!(host.lists(&["claude"], "revoked"), ["offer"]);
    assert_eq!(*host.sign_in("claude"), SignIn::Asking);
    host.lists(&["claude"], "ready");
    assert_eq!(host.client.sign_in("claude"), None);
}

/// To start it accepted the notice, which may be all that the login lacked.
#[test]
fn an_account_is_read_again_however_its_sign_in_ended() {
    let read = |host: &Host| {
        let mut calls = host.asked.iter();
        calls.any(|(_, call)| call.path == "/api/gateway/account/claude")
    };
    for end in ["cancelled", "expired", "refused", "other_account"] {
        let mut host = Host::with(&["claude"]);
        host.opens("claude", paste(CLAUDE));
        host.asked.clear();
        host.signs(SignInAction::Cancel("claude".into()));
        assert!(!read(&host), "{end}");
        host.says("cancel", state(end));
        assert!(read(&host), "{end}");
    }
    let mut host = Host::with(&["claude"]);
    host.says("offer", offer("r1"));
    host.signs(SignInAction::Start("claude".into()));
    host.asked.retain(|(_, call)| call.path.ends_with("start"));
    host.says("start", refused("unavailable"));
    assert_eq!(*host.sign_in("claude"), unopened(Refusal::Unavailable));
    assert!(read(&host));
}

#[test]
fn the_user_closes_one_that_is_over() {
    let mut host = Host::with(&["claude"]);
    host.opens("claude", paste(CLAUDE));
    host.pastes("claude");
    host.says("complete", state("signed_in"));
    // The account is still being read.
    assert_eq!(host.lists(&["claude"], "signed_out"), NOTHING);
    assert_eq!(
        *host.sign_in("claude"),
        SignIn::Over(Over::Told(State::SignedIn))
    );
    host.lists(&["claude"], "ready");
    host.signs(SignInAction::Close("claude".into()));
    assert_eq!(host.client.sign_in("claude"), None);
}

#[test]
fn a_short_code_is_shown_and_the_host_asked_until_it_was_typed() {
    let mut host = Host::with(&["codex"]);
    host.opens(
        "codex",
        device("https://auth.openai.com/codex/device", "ABCD-1234"),
    );
    let code = host.open("codex").code.clone();
    assert_eq!(code.unwrap().expose(), "ABCD-1234");
    assert_eq!(host.pastes("codex"), NOTHING);
    for (told, finishing) in [("waiting", false), ("waiting", false), ("finishing", true)] {
        assert_eq!(host.waits(), ["poll"]);
        assert_eq!(host.sent("poll"), json!({"attempt": "ATTEMPT"}));
        host.says("poll", state(told));
        assert_eq!(host.open("codex").finishing, finishing);
        assert_eq!(host.open("codex").paste, None);
    }
    host.waits();
    host.says("poll", refused("too_soon"));
    assert_eq!(host.open("codex").silent, None);
    host.waits();
    host.says("poll", state("signed_in"));
    let over = SignIn::Over(Over::Told(State::SignedIn));
    assert_eq!(*host.sign_in("codex"), over);
}

#[test]
fn a_dropped_connection_ends_nothing() {
    let mut host = Host::with(&["claude"]);
    host.opens("claude", paste(CLAUDE));
    host.does(Action::Link(LinkEvent::Lost("the phone slept".into())));
    host.waits();
    host.fails("poll", NoAnswer::Unknown("not connected".into()));
    let silent = host.open("claude").silent.clone();
    assert_eq!(silent.as_deref(), Some("not connected"));
    host.connects(&["sign_ins"]);
    assert_eq!(host.waits(), ["poll"]);
    host.says("poll", state("waiting"));
    assert_eq!(host.open("claude").silent, None);
    host.pastes("claude");
    host.says("complete", state("signed_in"));
    let over = SignIn::Over(Over::Told(State::SignedIn));
    assert_eq!(*host.sign_in("claude"), over);
}

/// Whether it arrived is asked, never guessed.
#[test]
fn a_code_without_an_answer_is_not_a_failed_sign_in() {
    let lost = || NoAnswer::Unknown("it timed out".into());
    for (told, end) in [
        ("signed_in", Some(State::SignedIn)),
        ("unknown", Some(State::Unknown)),
        ("refused", Some(State::Refused)),
        ("finishing", None),
        ("waiting", None),
    ] {
        let mut host = Host::with(&["claude"]);
        host.opens("claude", paste(CLAUDE));
        host.pastes("claude");
        host.fails("complete", lost());
        let open = host.open("claude");
        assert!(open.finishing && open.paste.is_none() && open.silent.is_some());
        assert_eq!(host.waits(), ["poll"]);
        host.says("poll", state(told));
        if let Some(end) = end {
            assert_eq!(*host.sign_in("claude"), SignIn::Over(Over::Told(end)));
            continue;
        }
        let open = host.open("claude");
        let waits = told == "waiting";
        assert_eq!(open.finishing, !waits);
        assert_eq!(open.paste, waits.then_some(BadPaste::Lost));
    }

    // Nobody answers until long after its time.
    let mut host = Host::with(&["claude"]);
    host.opens("claude", paste(CLAUDE));
    host.pastes("claude");
    host.fails("complete", lost());
    host.now += 600 + LATE;
    host.waits();
    host.fails("poll", lost());
    assert!(host.open("claude").silent.is_some(), "it is asked on");
    host.now += 1;
    host.waits();
    host.fails("poll", lost());
    let over = SignIn::Over(Over::Told(State::Unknown));
    assert_eq!(*host.sign_in("claude"), over);
}

#[test]
fn a_wrong_code_can_be_pasted_again() {
    let mut host = Host::with(&["claude"]);
    host.opens("claude", paste(CLAUDE));
    host.pastes("claude");
    host.says("complete", refused("paste_invalid"));
    let open = host.open("claude");
    assert_eq!(
        (open.finishing, open.paste),
        (false, Some(BadPaste::Invalid))
    );
    assert_eq!(host.pastes("claude"), ["complete"]);
    assert_eq!(host.open("claude").paste, None);
    // It never left this device.
    host.fails("complete", NoAnswer::Refused("no route".into()));
    let open = host.open("claude");
    assert_eq!((open.finishing, open.paste), (false, Some(BadPaste::Lost)));
}

#[test]
fn a_start_that_did_not_open_says_why_and_can_be_tried_again() {
    let mut host = Host::with(&["claude"]);
    for (answer, end) in [
        (Ok(refused("in_progress")), unopened(Refusal::InProgress)),
        (Ok(refused("stale_notice")), unopened(Refusal::StaleNotice)),
        // It may be open all the same, with a link that nobody has.
        (
            Err(NoAnswer::Unknown("it timed out".into())),
            unopened(Refusal::OutcomeUnknown),
        ),
        (Ok(json!({})), unopened(Refusal::OutcomeUnknown)),
        (
            Err(NoAnswer::Refused("offline".into())),
            SignIn::Over(Over::Unopened(Unopened::NoAnswer("offline".into()))),
        ),
    ] {
        host.says("offer", offer("r1"));
        host.signs(SignInAction::Start("claude".into()));
        assert_eq!(*host.sign_in("claude"), SignIn::Starting);
        host.answers("/api/gateway/sign-in/start", answer);
        assert_eq!(*host.sign_in("claude"), end);
        let again = host.signs(SignInAction::Close("claude".into()));
        assert_eq!(again, ["offer"]);
    }
}

#[test]
fn a_cancelled_sign_in_ends_as_the_gateway_says() {
    for told in ["cancelled", "signed_in"] {
        let mut host = Host::with(&["claude"]);
        host.opens("claude", paste(CLAUDE));
        // A code on its way may be in time.
        host.pastes("claude");
        assert_eq!(
            host.signs(SignInAction::Cancel("claude".into())),
            ["cancel"]
        );
        host.says("complete", state("refused"));
        assert!(host.open("claude").finishing, "its answer is not awaited");
        host.says("cancel", state(told));
        let SignIn::Over(Over::Told(end)) = host.sign_in("claude") else {
            panic!("it is not over");
        };
        assert_eq!(serde_json::to_value(end).unwrap(), told);
    }
}

#[test]
fn every_device_is_told_who_signed_in_somewhere() {
    let mut host = Host::with(&["claude"]);
    host.told.clear();
    host.asked.clear();
    for (account, known) in [("claude", true), ("codex/work", false), ("no\nname", true)] {
        let frame = json!({"frame": "sign_in", "account": account, "known": known});
        host.does(Action::Frame(serde_json::from_value(frame).unwrap()));
    }
    let told = |account: &str, known| Change::SignedIn {
        account: account.into(),
        known,
    };
    assert_eq!(host.told, [told("claude", true), told("codex/work", false)]);
    let calls: Vec<_> = host
        .asked
        .iter()
        .map(|(_, call)| (call.method, &*call.path))
        .collect();
    assert_eq!(
        calls,
        [("POST", "/api/gateway/account/claude"), ("GET", LIST)]
    );
}

#[test]
fn a_sign_in_frame_loads_unlisted_accounts_and_ignores_invalid_names() {
    let sign_in = |account: &str, known: bool| {
        let frame = json!({"frame": "sign_in", "account": account, "known": known});
        Action::Frame(serde_json::from_value(frame).unwrap())
    };
    let mut host = Host::default();
    host.does(sign_in("no\nname", true));
    assert!(host.told.is_empty() && host.asked.is_empty());

    host.does(sign_in("codex/work", true));
    assert_eq!(
        host.told,
        [Change::SignedIn {
            account: "codex/work".into(),
            known: true,
        }]
    );
    assert_eq!(host.asked.len(), 1);
    assert_eq!(
        (host.asked[0].1.method, &*host.asked[0].1.path),
        ("GET", LIST)
    );
    host.answers(
        LIST,
        Ok(json!({"gateway": "reachable", "accounts": [row("codex/work", "ready")]})),
    );
    let names: Vec<_> = host
        .client
        .accounts()
        .all()
        .iter()
        .map(|account| &*account.name)
        .collect();
    assert_eq!(names, ["codex/work"]);
    assert!(
        host.asked
            .iter()
            .any(|(_, call)| call.path == "/api/gateway/account/codex/work")
    );

    // An invalid name after loading triggers no refresh either, while a new
    // valid account reloads the list even within the fresh window.
    host.told.clear();
    host.asked.clear();
    host.does(sign_in("claude/../x", true));
    assert!(host.told.is_empty() && host.asked.is_empty());
    host.does(sign_in("grok/new", true));
    assert_eq!(host.asked.len(), 1);
    assert_eq!(
        (host.asked[0].1.method, &*host.asked[0].1.path),
        ("GET", LIST)
    );
}

#[test]
fn nothing_secret_is_in_what_a_ui_may_log() {
    let page = "https://auth.openai.com/codex/device";
    for (account, challenge) in [
        ("claude", paste(CLAUDE)),
        ("codex", device(page, "ABCD-1234")),
    ] {
        let mut host = Host::with(&[account]);
        host.opens(account, challenge.clone());
        host.pastes(account);
        host.waits();
        let answer = Ok(Body {
            value: challenge,
            revision: None,
        });
        let ticket = Ticket(0);
        let actions = (
            Action::Called { ticket, answer },
            Action::SignIn(SignInAction::Complete {
                account: account.into(),
                pasted: Secret::new("PASTED"),
            }),
        );
        let logged = format!("{:?} {:?} {actions:?}", host.client, host.asked);
        for secret in ["ABCD-1234", "PASTED", "ATTEMPT", "state=abc"] {
            assert!(!logged.contains(secret), "{secret}");
        }
    }
}
