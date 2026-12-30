use plakous::gateway::protocol::scope::{CallerId, CallerKey};
use serde_json::{Value, json};

use super::super::Script;
use super::*;

const NOW: i64 = 1_000_000;
const LOGIN: &str = "00000000-0000-4000-8000-0000000000a1";
const URL: &str = "https://provider.invalid/authorize?state=synthetic";
const CODE: &str = "SYNTHETIC-CODE";

fn key(secret: u8) -> String {
    let caller = CallerId::new("host").unwrap();
    CallerKey::from_secret(caller, [secret; 32])
        .expose()
        .to_string()
}

fn admin_refusal(reason: &str) -> Value {
    json!({"response": "refused", "refusal": {"reason": reason}})
}

fn progress(phase: &str) -> Value {
    json!({"response": "progress", "attempt": LOGIN, "phase": phase, "warning": null})
}

/// Opens a login as `user`, with the caller key made of `secret`.
async fn opened(script: &Script, user: &str, secret: u8) -> Challenge {
    script.reply(
        200,
        json!({"response": "challenge", "attempt": LOGIN, "method": "device_code",
            "authorize_url": URL, "user_code": CODE, "expires_in_ms": 900_000, "warning": null}),
    );
    let key = key(secret);
    let sign_ins = SignIns::new(script, &key, user);
    sign_ins.start("codex", "notice", NOW).await.unwrap()
}

#[tokio::test]
async fn only_the_user_who_started_a_sign_in_can_name_it_and_only_for_a_time() {
    let script = Script::default();
    let own = opened(&script, "ann", 1).await.attempt;
    let gateway_calls = || script.calls.lock().unwrap().len();
    let (first, second) = (key(1), key(2));
    let ann = SignIns::new(&script, &first, "ann");
    script.reply(200, progress("awaiting_input"));
    let polled = ann.poll(&own, NOW + 1).await.unwrap();
    assert_eq!(polled.state, State::Waiting);
    assert_eq!(
        script.calls.lock().unwrap()[1],
        (
            ADMIN.to_owned(),
            json!({"request": "login_poll", "attempt": LOGIN})
        )
    );

    let end = NOW + 900_000 + TOLD_MS;
    let text = own.expose().to_owned();
    let (named, tag) = text.rsplit_once('.').unwrap();
    let later = named.replace(&end.to_string(), &(end + 1).to_string());
    assert_ne!(later, named);
    let bob = SignIns::new(&script, &first, "bob");
    let rotated = SignIns::new(&script, &second, "ann");
    let asked = gateway_calls();
    for (sign_ins, attempt, at) in [
        (&bob, text.clone(), NOW),
        (&rotated, text.clone(), NOW),
        (&ann, text.clone(), end),
        (&ann, format!("{later}.{tag}"), NOW),
        (&ann, named.to_owned(), NOW),
        (&ann, LOGIN.to_owned(), NOW),
        (&ann, String::new(), NOW),
    ] {
        let attempt = Secret::new(attempt);
        for answer in [
            sign_ins.poll(&attempt, at).await,
            sign_ins.cancel(&attempt, at).await,
            sign_ins.complete(&attempt, &Secret::new("x"), at).await,
        ] {
            assert_eq!(answer.unwrap().state, State::Unknown);
        }
    }
    assert_eq!(gateway_calls(), asked, "the gateway is not asked");
}

/// A name and a number that run into each other do not pass for another.
#[tokio::test]
async fn a_user_whose_name_ends_like_an_attempt_is_not_another() {
    let script = Script::default();
    let own = opened(&script, "ann", 1).await.attempt;
    let (attempt, rest) = own.expose().split_at(1);
    let key = key(1);
    let name = format!("ann{attempt}");
    let other = SignIns::new(&script, &key, &name);
    assert_eq!(other.unseal(&Secret::new(rest), NOW), None);
}

#[tokio::test]
async fn an_answer_that_is_lost_is_never_told_as_a_failure() {
    let script = Script::default();
    let own = opened(&script, "ann", 1).await.attempt;
    let key = key(1);
    let ann = SignIns::new(&script, &key, "ann");
    let pasted = Secret::new("synthetic");

    // Not even an end: the sign-in may go on, so the app asks again.
    script.reply(200, json!("cut"));
    let lost = ann.complete(&own, &pasted, NOW).await.unwrap_err();
    assert_eq!(lost.error, Refusal::GatewayUnavailable);
    // The gateway took the paste before, and tells how that went.
    script.reply(200, admin_refusal("attempt_unknown"));
    script.reply(200, progress("exchanging"));
    let again = ann.complete(&own, &pasted, NOW).await.unwrap();
    assert_eq!(again.state, State::Finishing);
    // It restarted since, and nobody can tell.
    for _ in 0..2 {
        script.reply(200, admin_refusal("attempt_unknown"));
    }
    let gone = ann.cancel(&own, NOW).await.unwrap();
    assert_eq!(gone.state, State::Unknown);

    for (answer, expected) in [
        (progress("succeeded"), Ok(State::SignedIn)),
        (progress("outcome_unknown"), Ok(State::Unknown)),
        (progress("expired"), Ok(State::Expired)),
        (admin_refusal("outcome_unknown"), Ok(State::Unknown)),
        (
            admin_refusal("local_admin_required"),
            Ok(State::OtherAccount),
        ),
        (admin_refusal("provider_rejected"), Ok(State::Refused)),
        (admin_refusal("unavailable"), Ok(State::Unavailable)),
        (admin_refusal("paste_invalid"), Err(Refusal::PasteInvalid)),
        (admin_refusal("attempt_limit"), Err(Refusal::TooSoon)),
    ] {
        script.reply(200, answer.clone());
        let told = ann.poll(&own, NOW).await;
        let told = told
            .map(|progress| progress.state)
            .map_err(|refused| refused.error);
        assert_eq!(told, expected, "{answer}");
    }

    script.reply(200, json!("cut"));
    let start = ann.start("claude", "notice", NOW).await.unwrap_err();
    assert_eq!(start.error, Refusal::OutcomeUnknown);
}

#[tokio::test]
async fn a_refusal_says_what_stands_in_the_way() {
    let script = Script::default();
    let key = key(1);
    let ann = SignIns::new(&script, &key, "ann");
    let gateway = |code: &str| json!({"gateway_error": {"code": code}});
    for (status, body, error, caller) in [
        (
            426,
            json!({"gateway_error": {"code": "version_unsupported", "supported": [2, 3]}}),
            Refusal::GatewayOutdated,
            None,
        ),
        (
            403,
            gateway("scope_denied"),
            Refusal::NotPermitted,
            Some("host"),
        ),
        (
            503,
            gateway("account_disabled"),
            Refusal::NotPermitted,
            None,
        ),
        (503, gateway("busy"), Refusal::GatewayUnavailable, None),
        (
            200,
            admin_refusal("local_admin_required"),
            Refusal::GatewayMachineOnly,
            None,
        ),
        (
            200,
            admin_refusal("notice_mismatch"),
            Refusal::StaleNotice,
            None,
        ),
        (
            200,
            admin_refusal("attempt_limit"),
            Refusal::InProgress,
            None,
        ),
    ] {
        script.reply(status, body.clone());
        let refused = ann.start("claude", "notice", NOW).await.unwrap_err();
        assert_eq!(refused.error, error, "{body}");
        assert_eq!(refused.caller.as_deref(), caller, "{body}");
    }
    let odd = ann.offer("not an account").await.unwrap_err();
    assert_eq!(odd.error, Refusal::NoSignIn);
}

#[tokio::test]
async fn nothing_about_a_sign_in_shows_in_debug_output() {
    let script = Script::default();
    let challenge = opened(&script, "ann", 1).await;
    let shown = format!("{challenge:?}");
    for secret in [LOGIN, URL, CODE, challenge.attempt.expose()] {
        assert!(!shown.contains(secret), "{shown}");
    }
}
