use super::*;

const LOGIN: &str = "00000000-0000-4000-8000-0000000000b1";
/// The attempt of a later sign-in to the same account.
const NEXT: &str = "00000000-0000-4000-8000-0000000000b2";
/// When the connection of the device ends: the alarm of a Home that watches
/// no sign-in.
const DEVICE_ENDS: i64 = 100_000_000;

fn logins(rows: &[(&str, &str)]) -> Value {
    let logins: Vec<_> = rows
        .iter()
        .map(|(attempt, phase)| json!({"attempt": attempt, "account": "codex", "phase": phase}))
        .collect();
    json!({"response": "login_report", "logins": logins})
}

/// What the devices were told since the last look.
fn told(actor: &HomeActor<Mock>) -> Vec<Value> {
    actor.host().sent.take()
}

fn signed_in(known: bool) -> Value {
    json!({"frame": "sign_in", "account": "codex", "known": known})
}

/// An actor with one device, whose user opened a sign-in at time 0.
async fn started() -> Rc<HomeActor<Mock>> {
    let actor = actor();
    let device = json!({
        "conn": "c", "principal": "browser", "exp": DEVICE_ENDS / 1_000, "helloBy": null,
        "generation": "1", "checked": "1", "ids": [], "next": 1, "node": null, "watch": null,
        "rateAt": 0, "rate": 60, "outputAt": 0, "outputBytes": 0, "caps": ["sign_ins"],
    });
    *actor.host().device.borrow_mut() = Some(device.to_string());
    assert!(actor.host().gateway.set(Script::default()).is_ok());
    start(&actor, LOGIN).await;
    actor
}

/// The gateway opens a sign-in, which it calls `attempt`.
async fn start(actor: &HomeActor<Mock>, attempt: &str) {
    actor.host().gateway.get().unwrap().reply(
        200,
        json!({"response": "challenge", "attempt": attempt, "method": "device_code",
            "authorize_url": "https://provider.invalid", "user_code": "SYNTHETIC",
            "expires_in_ms": 900_000, "warning": null}),
    );
    let body = json!({"account": "codex", "notice_revision": "notice"}).to_string();
    let operation = json!({"kind": "signIn", "step": "start"});
    let opened = actor
        .browser(&identity("browser"), &operation, Some(&body))
        .await
        .unwrap();
    assert!(matches!(opened, HomeResponse::Http { status: 200, .. }));
}

async fn settle(actor: &HomeActor<Mock>) {
    loop {
        let tasks = actor.host().tasks.take();
        if tasks.is_empty() {
            return;
        }
        join_all(tasks).await;
    }
}

/// Runs the alarm at `now` and what it started, and tells how often the
/// gateway was asked.
async fn looked(actor: &Rc<HomeActor<Mock>>, now: i64, replies: &[Value]) -> usize {
    let script = actor.host().gateway.get().unwrap();
    script.calls.lock().unwrap().clear();
    for reply in replies {
        script.reply(200, reply.clone());
    }
    actor.host().now.set(now);
    actor.alarm().await.unwrap();
    settle(actor).await;
    script.calls.lock().unwrap().len()
}

#[tokio::test(flavor = "current_thread")]
async fn a_sign_in_is_watched_until_every_device_was_told_of_its_end() {
    let actor = started().await;
    assert_eq!(actor.host().alarm.get(), Some(10_000));

    let open = logins(&[(LOGIN, "awaiting_input")]);
    assert_eq!(looked(&actor, 10_000, &[open]).await, 1);
    assert_eq!(actor.host().alarm.get(), Some(20_000));
    // Home goes on until it has told the end.
    actor.host().fail_sockets.set(true);
    let script = actor.host().gateway.get().unwrap();
    let succeeded = logins(&[(LOGIN, "succeeded")]);
    script.reply(200, succeeded.clone());
    assert!(actor.tell_sign_ins().await.is_err());
    actor.host().fail_sockets.set(false);

    assert_eq!(looked(&actor, 20_000, &[succeeded]).await, 1);
    assert_eq!(told(&actor), [signed_in(true)]);
    actor.publish_alarm().await.unwrap();
    assert_eq!(actor.host().alarm.get(), Some(DEVICE_ENDS));
}

#[tokio::test(flavor = "current_thread")]
async fn a_gateway_that_does_not_answer_is_not_asked_for_ever_and_the_devices_hear_of_it() {
    let actor = started().await;
    let silent = json!("cut");
    let asked = looked(&actor, 10_000, std::slice::from_ref(&silent)).await;
    assert_eq!(asked, 1);
    assert_eq!(actor.host().alarm.get(), Some(20_000));
    assert_eq!(told(&actor), [] as [Value; 0]);
    let over = 30 * 60 * 1_000;
    looked(&actor, over, &[silent]).await;
    assert_eq!(told(&actor), [signed_in(false)]);
    actor.publish_alarm().await.unwrap();
    assert_eq!(actor.host().alarm.get(), Some(DEVICE_ENDS));
}

#[tokio::test(flavor = "current_thread")]
async fn a_restarted_home_goes_on_watching() {
    let actor = started().await;
    let database = actor.host().database();
    let reopened = Home::open(database, "00000000-0000-4000-8000-0000000000c1", 5_000).unwrap();
    let next = database
        .transaction(|tx| reopened.bind(tx)?.protocol().next_alarm())
        .unwrap();
    assert_eq!(next, Some(10_000));
    // What it goes by does not name the attempt.
    let timers = database
        .transaction(|tx| reopened.bind(tx)?.protocol().due_timers(i64::MAX, 9))
        .unwrap();
    assert!(!format!("{timers:?}").contains(LOGIN), "{timers:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_body_that_cannot_be_read_is_refused_without_repeating_it() {
    let actor = started().await;
    for (step, body) in [
        ("offer", json!({})),
        ("start", json!({"account": "codex"})),
        (
            "complete",
            json!({"attempt": "a", "pasted": "SYNTHETIC", "x": 1}),
        ),
        ("poll", json!("SYNTHETIC")),
        ("cancel", Value::Null),
    ] {
        let operation = json!({"kind": "signIn", "step": step});
        let answer = actor
            .browser(&identity("browser"), &operation, Some(&body.to_string()))
            .await
            .unwrap();
        assert!(
            matches!(
                answer,
                HomeResponse::Http {
                    status: 400,
                    body: None,
                    ..
                }
            ),
            "{step}: {answer:?}"
        );
    }
}

/// The gateway tells nothing of a login once its permission is gone, though
/// one that had begun to finish still signs the account in. The devices hear
/// of it once, whatever the gateway tells later.
#[tokio::test(flavor = "current_thread")]
async fn a_sign_in_that_the_gateway_tells_no_more_of_is_told_once_as_one_that_may_have_worked() {
    let denied = |code: &str| json!({"gateway_error": {"code": code}});
    for (status, answer) in [
        // Another account is left to it, or none, or its key was replaced.
        (200, logins(&[])),
        (403, denied("scope_denied")),
        (401, denied("unauthenticated")),
    ] {
        let actor = started().await;
        looked(&actor, 10_000, &[logins(&[(LOGIN, "exchanging")])]).await;
        assert_eq!(told(&actor), [] as [Value; 0]);
        // A gateway that is busy tells nothing of it either way.
        let script = actor.host().gateway.get().unwrap();
        script.reply(503, denied("busy"));
        looked(&actor, 20_000, &[]).await;
        assert_eq!(told(&actor), [] as [Value; 0]);

        script.reply(status, answer.clone());
        looked(&actor, 30_000, &[]).await;
        assert_eq!(told(&actor), [signed_in(false)], "{answer}");
        actor.publish_alarm().await.unwrap();
        assert_eq!(actor.host().alarm.get(), Some(DEVICE_ENDS));
        looked(&actor, 40_000, &[logins(&[(LOGIN, "succeeded")])]).await;
        assert_eq!(told(&actor), [] as [Value; 0]);
    }
}

/// Also when it ends before the first look, as one that is cancelled does.
#[tokio::test(flavor = "current_thread")]
async fn a_sign_in_that_did_not_work_is_told_to_nobody() {
    for phase in ["cancelled", "expired", "failed"] {
        let actor = started().await;
        looked(&actor, 10_000, &[logins(&[(LOGIN, phase)])]).await;
        looked(&actor, 20_000, &[]).await;
        assert_eq!(told(&actor), [] as [Value; 0], "{phase}");
        actor.publish_alarm().await.unwrap();
        assert_eq!(actor.host().alarm.get(), Some(DEVICE_ENDS));
    }
}

/// The gateway was not allowed to tell of the first, and is again. The second
/// is given up, and the devices must not take the first one's end for its.
#[tokio::test(flavor = "current_thread")]
async fn a_sign_in_is_not_told_with_the_end_of_an_earlier_one_to_the_account() {
    let actor = started().await;
    looked(&actor, 10_000, &[logins(&[])]).await;
    assert_eq!(told(&actor), [signed_in(false)]);

    start(&actor, NEXT).await;
    let earlier = (LOGIN, "succeeded");
    let open = logins(&[(NEXT, "awaiting_input"), earlier]);
    looked(&actor, 20_000, &[open]).await;
    looked(&actor, 30_000, &[logins(&[earlier, (NEXT, "cancelled")])]).await;
    assert_eq!(told(&actor), [] as [Value; 0]);
    actor.publish_alarm().await.unwrap();
    assert_eq!(actor.host().alarm.get(), Some(DEVICE_ENDS));
}

/// The gateway goes on telling of an end for a while, and of one that ends
/// right now in two rows.
#[tokio::test(flavor = "current_thread")]
async fn two_sign_ins_to_one_account_are_each_told_once() {
    let actor = started().await;
    let first = (LOGIN, "succeeded");
    looked(&actor, 10_000, &[logins(&[first])]).await;
    assert_eq!(told(&actor), [signed_in(true)]);

    start(&actor, NEXT).await;
    for now in [20_000, 30_000, 40_000] {
        looked(&actor, now, &[logins(&[(NEXT, "exchanging"), first])]).await;
    }
    assert_eq!(told(&actor), [] as [Value; 0]);
    let both = logins(&[(NEXT, "exchanging"), first, (NEXT, "succeeded")]);
    looked(&actor, 50_000, std::slice::from_ref(&both)).await;
    assert_eq!(told(&actor), [signed_in(true)]);
    assert_eq!(looked(&actor, 60_000, &[both]).await, 0);
    assert_eq!(told(&actor), [] as [Value; 0]);
}

/// Whoever is signed in to this host can send them, as often as they like.
#[tokio::test(flavor = "current_thread")]
async fn an_attempt_that_this_host_did_not_give_out_costs_no_call_to_the_gateway() {
    let actor = started().await;
    let script = actor.host().gateway.get().unwrap();
    script.calls.lock().unwrap().clear();
    let mut body = json!({"attempt": format!("{LOGIN}.99999999.c3ludGhldGlj")});
    for step in ["poll", "cancel", "complete"] {
        if step == "complete" {
            body["pasted"] = json!("SYNTHETIC");
        }
        let operation = json!({"kind": "signIn", "step": step});
        let answer = actor
            .browser(&identity("browser"), &operation, Some(&body.to_string()))
            .await
            .unwrap();
        let HomeResponse::Http {
            status: 200,
            body: Some(answer),
            ..
        } = answer
        else {
            panic!("{step}: {answer:?}");
        };
        assert!(answer.contains("unknown"), "{step}: {answer}");
        settle(&actor).await;
    }
    assert_eq!(script.calls.lock().unwrap().len(), 0);
}
