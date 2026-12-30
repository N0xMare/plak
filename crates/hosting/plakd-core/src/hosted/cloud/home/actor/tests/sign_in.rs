use super::*;

const LOGIN: &str = "00000000-0000-4000-8000-0000000000b1";

fn logins(phases: &[&str]) -> Value {
    let logins: Vec<_> = phases
        .iter()
        .map(|phase| json!({"attempt": LOGIN, "account": "codex", "phase": phase}))
        .collect();
    json!({"response": "login_report", "logins": logins})
}

/// An actor whose user opened a sign-in at time 0.
async fn started() -> Rc<HomeActor<Mock>> {
    let actor = actor();
    let script = Script::default();
    script.reply(
        200,
        json!({"response": "challenge", "attempt": LOGIN, "method": "device_code",
            "authorize_url": "https://provider.invalid", "user_code": "SYNTHETIC",
            "expires_in_ms": 900_000, "warning": null}),
    );
    assert!(actor.host().gateway.set(script).is_ok());
    let body = json!({"account": "codex", "notice_revision": "notice"}).to_string();
    let operation = json!({"kind": "signIn", "step": "start"});
    let opened = actor
        .browser(&identity("browser"), &operation, Some(&body))
        .await
        .unwrap();
    assert!(matches!(opened, HomeResponse::Http { status: 200, .. }));
    actor
}

/// Runs the alarm at `now` and what it started, and tells what the gateway
/// was asked: the logins each report names as seen.
async fn looked(actor: &Rc<HomeActor<Mock>>, now: i64, replies: &[Value]) -> Vec<Value> {
    let script = actor.host().gateway.get().unwrap();
    script.calls.lock().unwrap().clear();
    for reply in replies {
        script.reply(200, reply.clone());
    }
    actor.host().now.set(now);
    actor.alarm().await.unwrap();
    let tasks = actor.host().tasks.take();
    join_all(tasks).await;
    let calls = script.calls.lock().unwrap();
    calls.iter().map(|(_, body)| body["seen"].clone()).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_sign_in_is_watched_until_every_device_was_told_of_its_end() {
    let actor = started().await;
    assert_eq!(actor.host().alarm.get(), Some(10_000));

    let open = looked(&actor, 10_000, &[logins(&["awaiting_input"])]).await;
    assert_eq!(open, [json!([])]);
    assert_eq!(actor.host().alarm.get(), Some(20_000));
    // The gateway keeps the end until Home has told it.
    actor.host().fail_sockets.set(true);
    let script = actor.host().gateway.get().unwrap();
    script.reply(200, logins(&["succeeded"]));
    assert!(actor.tell_sign_ins(&[]).await.is_err());
    actor.host().fail_sockets.set(false);

    let ended = looked(&actor, 20_000, &[logins(&["succeeded"]), logins(&[])]).await;
    assert_eq!(ended, [json!([]), json!([LOGIN])]);
    actor.publish_alarm().await.unwrap();
    assert_eq!(actor.host().alarm.get(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn a_gateway_that_does_not_answer_is_not_asked_for_ever() {
    let actor = started().await;
    let silent = json!("cut");
    assert_eq!(
        looked(&actor, 10_000, std::slice::from_ref(&silent)).await,
        [json!([])]
    );
    assert_eq!(actor.host().alarm.get(), Some(20_000));
    let over = 30 * 60 * 1_000;
    assert_eq!(looked(&actor, over, &[]).await, [] as [Value; 0]);
    assert_eq!(actor.host().alarm.get(), None);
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
