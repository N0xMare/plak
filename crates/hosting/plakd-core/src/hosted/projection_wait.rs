//! Durable transcript facts of a wait, derived from its arguments and result.

use plakous_host_protocol::topology::WaitAgentRequest;
use plakous_host_protocol::views::transcript::WaitFacts;
use serde_json::Value;

/// The facts a wait starts with: its requested ceiling. `None` for a call
/// that is not a wait (`wait_agent`, or a process wait).
pub(crate) fn wait_started(
    name: &str,
    process_label: Option<&str>,
    args: Option<&Value>,
) -> Option<WaitFacts> {
    let timeout_ms =
        if name == "wait_agent" && args.is_some_and(|args| args.get("task_ids").is_some()) {
            // Grok's output tool over children: an omitted timeout is a snapshot.
            Some(
                args.and_then(|args| args.get("timeout_ms"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(plakous_host_protocol::topology::MAX_WAIT_TIMEOUT_MS),
            )
        } else if name == "wait_agent" && args.is_some_and(|args| args.get("ids").is_some()) {
            // Pi's `wait` over children: an omitted timeout is 300000 ms.
            Some(
                args.and_then(|args| args.get("timeout_ms"))
                    .and_then(Value::as_u64)
                    .unwrap_or(plakous_host_protocol::topology::DEFAULT_WAIT_TIMEOUT_MS)
                    .min(plakous_host_protocol::topology::MAX_WAIT_TIMEOUT_MS),
            )
        } else if name == "wait_agent" {
            args.and_then(|args| serde_json::from_value::<WaitAgentRequest>(args.clone()).ok())
                .and_then(|request| request.validate().ok())
        } else if process_label == Some("process_session_wait") {
            args.and_then(|args| {
                ["yield_time_ms", "timeout_ms"]
                    .iter()
                    .find_map(|key| args.get(key).and_then(Value::as_u64))
            })
        } else {
            return None;
        };
    Some(WaitFacts {
        timeout_ms,
        ..WaitFacts::default()
    })
}

/// The facts a wait ends with, from the facts it started with and its own
/// whole result. A failed wait keeps its timeout and actual wait; its error is
/// the row's state.
pub(crate) fn wait_settled(
    name: &str,
    started: Option<WaitFacts>,
    result: Option<&Value>,
    succeeded: bool,
    waited_ms: Option<u64>,
    process_ids: Option<&[String]>,
) -> Option<WaitFacts> {
    let mut facts = started?;
    facts.waited_ms = waited_ms;
    if let Some(result) = result.filter(|_| succeeded) {
        if name == "wait_agent" {
            agent_wake(&await_receipt(result), &mut facts);
        } else if let Some([id]) = process_ids {
            facts.woke_by =
                super::projection_tools::process_wait_outcome(result, id).map(|outcome| {
                    if outcome == "still running" {
                        "timeout".to_owned()
                    } else {
                        outcome
                    }
                });
        }
    }
    Some(facts)
}

pub(crate) fn await_receipt(result: &Value) -> std::borrow::Cow<'_, Value> {
    match result.get("result").and_then(Value::as_str) {
        Some(inner) => {
            std::borrow::Cow::Owned(serde_json::from_str::<Value>(inner).unwrap_or(Value::Null))
        }
        None => std::borrow::Cow::Borrowed(result),
    }
}

/// What woke a `wait_agent`, from its own result.
fn agent_wake(result: &Value, facts: &mut WaitFacts) {
    let rows = result
        .get("agents")
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice);
    match result.get("woke_by").and_then(Value::as_str) {
        Some("settled") => {
            // The result mail this wait delivered names the attempt that
            // settled; a row settled and delivered earlier is not it.
            let delivered = result
                .get("mail")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|mail| mail.get("purpose").and_then(Value::as_str) == Some("result"))
                .filter_map(|mail| mail.get("attempt_id"))
                .find_map(|attempt| {
                    rows.iter()
                        .find(|row| row.get("attempt_id") == Some(attempt))
                });
            let row = delivered.or_else(|| rows.iter().find(|row| settled_word(row).is_some()));
            let agent = row.and_then(|row| row.get("agent_id").and_then(Value::as_str));
            let word = row.and_then(settled_word).unwrap_or("settled");
            facts.settled_agent = agent.map(str::to_owned);
            facts.woke_by =
                Some(agent.map_or_else(|| word.to_owned(), |id| format!("{id} {word}")));
        }
        Some("mail") => {
            let from = result
                .get("mail")
                .and_then(Value::as_array)
                .and_then(|mail| mail.first())
                .and_then(|mail| mail.get("from"))
                .and_then(Value::as_str);
            facts.woke_by =
                Some(from.map_or_else(|| "mail".to_owned(), |from| format!("mail from {from}")));
        }
        Some("process") => facts.woke_by = Some("process exited".to_owned()),
        Some(reason) => facts.woke_by = Some(reason.to_owned()),
        None if result.get("timed_out").and_then(Value::as_bool) == Some(true) => {
            facts.woke_by = Some("timeout".to_owned());
        }
        None => {}
    }
}

/// How a settled wait row reads, or `None` for a row still in flight.
fn settled_word(row: &Value) -> Option<&'static str> {
    match row.get("status").and_then(Value::as_str)? {
        "completed" => Some("finished"),
        "failed" => Some("failed"),
        "interrupted" => Some("interrupted"),
        "closed" => Some("closed"),
        "recovery_required" => Some("needs recovery"),
        _ => None,
    }
}
