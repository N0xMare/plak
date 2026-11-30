use super::{Value, io, json};

pub(super) fn response(
    request: &Value,
    mut exchange: impl FnMut(&Value) -> io::Result<Value>,
) -> io::Result<Value> {
    let id = request["id"].as_u64().expect("captured attach request id");
    let first = exchange(request)?;
    if first
        != json!({"frame": "response", "id": id, "outcome": {"refused": {"refusal": "backpressure"}}})
    {
        return Ok(first);
    }

    // As the native client does, retry only a definite Backpressure and use
    // a fresh id. Keep it separate from capture ids and older-history ids.
    let mut retry = request.clone();
    let retry_id_base = 1 << 62;
    assert!(id < retry_id_base, "capture id overlaps recovery retry ids");
    let retry_id = retry_id_base + id;
    retry["id"] = json!(retry_id);
    let mut settled = exchange(&retry)?;
    if settled["frame"] != "response" || settled["id"] != retry_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected recovery attach retry response: {settled}"),
        ));
    }
    // Correlate the settled reply to the capture without changing its outcome.
    settled["id"] = json!(id);
    Ok(settled)
}

#[test]
fn recovery_attach_retries_backpressure_once_and_preserves_the_settled_outcome() {
    let attach = json!({"frame": "request", "id": 2, "op": {
        "op": "attach", "node": {"tree_id": "root", "agent_id": "root"}
    }});
    let backpressure = json!({"refused": {"refusal": "backpressure"}});
    let unavailable = json!({"refused": {"refusal": "session_unavailable", "detail": "offline"}});
    let attached = json!({"ok": {"answer": "attached", "attachment": 1, "transcript": {"mode": "first_page"}}});
    for outcomes in [
        vec![attached.clone()],
        vec![unavailable.clone()],
        vec![backpressure.clone(), attached],
        vec![backpressure.clone(), backpressure.clone()],
        vec![backpressure, unavailable],
    ] {
        let mut requests = Vec::new();
        let settled = response(&attach, |request| {
            let outcome = &outcomes[requests.len()];
            requests.push(request.clone());
            Ok(json!({"frame": "response", "id": request["id"], "outcome": outcome}))
        })
        .unwrap();
        assert_eq!(settled["outcome"], *outcomes.last().unwrap());
        assert_eq!(settled["id"], attach["id"]);
        assert_eq!(requests.len(), outcomes.len());
        assert_eq!(requests[0], attach);
        if let Some(retry) = requests.get(1) {
            assert_ne!(retry["id"], attach["id"]);
            assert_eq!(retry["op"], attach["op"]);
        }
    }
}

#[test]
fn recovery_attach_does_not_replay_an_unknown_outcome_or_accept_a_stale_reply() {
    let attach = json!({"frame": "request", "id": 2, "op": {"op": "attach"}});
    let lost = response(&attach, |request| {
        assert_eq!(*request, attach, "a lost reply must not retry");
        Err(io::Error::from(io::ErrorKind::UnexpectedEof))
    });
    assert_eq!(lost.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    let stale = response(&attach, |_| {
        Ok(
            json!({"frame": "response", "id": 2, "outcome": {"refused": {"refusal": "backpressure"}}}),
        )
    });
    assert_eq!(stale.unwrap_err().kind(), io::ErrorKind::InvalidData);
}
