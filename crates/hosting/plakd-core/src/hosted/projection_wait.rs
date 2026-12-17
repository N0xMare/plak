//! Durable transcript facts of a wait, derived from its arguments and result.

use plakd_wire_types::topology::WaitAgentsRequest;
use plakd_wire_types::views::transcript::{ToolItem, WaitFacts};
use serde_json::Value;

pub(crate) fn wait_started(name: &str, args: Option<&str>) -> Option<WaitFacts> {
    if name != "wait_agents" {
        return None;
    }
    let timeout_ms = args
        .and_then(|args| serde_json::from_str(args).ok())
        .and_then(|args| serde_json::from_value::<WaitAgentsRequest>(args).ok())
        .and_then(|request| request.validate().ok());
    Some(WaitFacts {
        timeout_ms,
        ..WaitFacts::default()
    })
}

/// The facts a wait ends with, from the facts it started with and its own
/// whole result. A failed wait keeps its timeout and actual wait; its error is
/// the row's state.
pub(crate) fn wait_settled(tool: &mut ToolItem, succeeded: bool, preview: &str) {
    let waited_ms = tool.duration_ms();
    let Some(facts) = &mut tool.wait else {
        return;
    };
    facts.waited_ms = waited_ms;
    if succeeded
        && tool.name == "wait_agents"
        && let Ok(result) = serde_json::from_str(preview)
    {
        agent_wake(&await_receipt(&result), facts);
    }
}

pub(crate) fn await_receipt(result: &Value) -> std::borrow::Cow<'_, Value> {
    match result.get("result").and_then(Value::as_str) {
        Some(inner) => {
            std::borrow::Cow::Owned(serde_json::from_str::<Value>(inner).unwrap_or(Value::Null))
        }
        None => std::borrow::Cow::Borrowed(result),
    }
}

/// What woke a `wait_agents`, from its own result.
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
