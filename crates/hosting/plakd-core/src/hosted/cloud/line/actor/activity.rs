//! What the running turn does now, as one line for the agent's row in a
//! client. Home holds it in memory only: it is never committed, a lost send
//! is corrected by the next, and the turn's end clears it.

use std::borrow::Cow;
use std::cell::RefCell;
use std::task::{Poll, Waker};
use std::time::Duration;

use plakd_wire_types::views::ChildProgress;
use plakous::agent::{AgentEvent, AgentEventKind, NormalizedModelEventKind};
use plakous::model::CallId;
use serde_json::json;

use super::{LineActor, LineHost, LineState};
use crate::hosted::cloud::gateway::sleep;
use crate::hosted::projection_tools::tool_action;

/// The least time between two sends of a turn: calls can start faster than
/// anyone reads.
const ACTIVITY_MS: u64 = 100;

/// The running turn's action and the calls it is made of.
#[derive(Default)]
pub(super) struct Activity(RefCell<Turn>);

#[derive(Default)]
struct Turn {
    /// The agent whose turn it is.
    agent: String,
    /// The action; none before the turn's first.
    action: Option<Cow<'static, str>>,
    /// The calls that run, each with its action, the latest last.
    calls: Vec<(Option<CallId>, String)>,
    /// The calls started so far.
    started: u64,
    /// Whether the model request waits for its account's login.
    login: bool,
    /// Whether any of it changed since it was sent.
    changed: bool,
    /// Whether Home holds any of it.
    sent: bool,
    waker: Option<Waker>,
}

impl Turn {
    fn act(&mut self, action: impl Into<Cow<'static, str>>) {
        let action = action.into();
        if self.action.as_ref() != Some(&action) {
            self.action = Some(action);
            self.touch();
        }
    }

    fn touch(&mut self) {
        self.changed = true;
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl Activity {
    /// Starts over for a new turn of the line in `state`.
    pub(super) fn reset(&self, state: &LineState) {
        let agent = match &state.attempt {
            // An attempt is its agent's id and its number: `c1-a2`.
            Some(attempt) => {
                let attempt = attempt.as_str();
                attempt
                    .rsplit_once("-a")
                    .map_or(attempt, |(agent, _)| agent)
            }
            // The root's id is its tree's.
            None => state.tree.trim_start_matches("tree:"),
        };
        *self.0.borrow_mut() = Turn {
            agent: agent.to_owned(),
            ..Turn::default()
        };
    }

    /// Notes what `event` says the turn does now.
    pub(super) fn observe(&self, event: &AgentEvent) {
        let mut turn = self.0.borrow_mut();
        match event.kind() {
            AgentEventKind::ModelStarted
            | AgentEventKind::ModelDispatchStarted
            | AgentEventKind::CompactionFinished { .. }
            | AgentEventKind::Model {
                kind: NormalizedModelEventKind::ReasoningDelta,
                ..
            } => turn.act("Thinking"),
            AgentEventKind::Model {
                kind: NormalizedModelEventKind::TextDelta,
                ..
            } => turn.act("Writing"),
            AgentEventKind::ModelRequestQueued { .. } => turn.act("Waiting for a model slot"),
            AgentEventKind::ModelCredentialWait { waiting } => {
                turn.login = *waiting;
                turn.act(if *waiting {
                    "Waiting for a login"
                } else {
                    "Thinking"
                });
            }
            AgentEventKind::CompactionStarted { .. } => turn.act("Compacting"),
            AgentEventKind::ToolStarted {
                identity,
                observation,
                ..
            } => {
                let action = tool_action(
                    identity.canonical_name().as_str(),
                    identity
                        .exposed_name()
                        .map(plakous::model::ToolName::as_str),
                    observation.as_ref(),
                );
                turn.started += 1;
                turn.touch();
                turn.act(action.clone());
                turn.calls.push((event.call_id(), action));
            }
            // A call that ends leaves the ones beside it. After the last,
            // its action stays until the model goes on.
            AgentEventKind::ToolCompleted { .. } => {
                let call = event.call_id();
                let Some(at) = turn.calls.iter().position(|(held, _)| *held == call) else {
                    return;
                };
                let (_, ended) = turn.calls.remove(at);
                if turn.action.as_deref() == Some(ended.as_str())
                    && let Some((_, running)) = turn.calls.last()
                {
                    let running = running.clone();
                    turn.act(running);
                }
            }
            _ => {}
        }
    }

    /// Resolves once something is to be sent.
    async fn changed(&self) {
        std::future::poll_fn(|context| {
            let mut turn = self.0.borrow_mut();
            if turn.changed {
                return Poll::Ready(());
            }
            turn.waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

impl<H: LineHost> LineActor<H> {
    /// Sends Home what the turn does as it changes; never completes, and the
    /// turn's end drops it.
    pub(super) async fn serve_activity(&self, tree: &str, turn: &str, account: &str) {
        loop {
            self.activity.changed().await;
            let progress = {
                let mut now = self.activity.0.borrow_mut();
                (now.changed, now.sent) = (false, true);
                ChildProgress {
                    turn_id: turn.to_owned(),
                    activity: now.action.as_deref().map(str::to_owned),
                    credential_wait: now.login.then(|| account.to_owned()),
                    tool_calls: now.started,
                    last_activity_unix_ms: u64::try_from(self.host.now_ms()).ok(),
                    input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_tokens: 0,
                }
            };
            self.send_activity(tree, Some(progress));
            sleep(Duration::from_millis(ACTIVITY_MS)).await;
        }
    }

    /// Tells Home the turn is over, if it holds anything of it.
    pub(super) fn end_activity(&self, tree: &str) {
        if std::mem::take(&mut self.activity.0.borrow_mut().sent) {
            self.send_activity(tree, None);
        }
    }

    fn send_activity(&self, tree: &str, progress: Option<ChildProgress>) {
        let agent = self.activity.0.borrow().agent.clone();
        let delta = json!({"kind": "activity", "agent": agent, "progress": progress});
        self.project(tree, &self.activity_revision, delta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_reads_as_one_short_line_without_its_secrets() {
        let action = |name: &str, arguments: serde_json::Value, subject: Option<&str>| {
            let arguments = arguments
                .as_str()
                .map_or_else(|| arguments.to_string(), str::to_owned);
            let call = json!({"subject": subject, "arguments_preview": arguments});
            tool_action(name, None, Some(&serde_json::from_value(call).unwrap()))
        };
        let read = json!({"path": "src/main.rs", "offset": 1, "limit": 80});
        let cases = [
            (
                "bash",
                json!({"command": "cargo test"}),
                "Running cargo test",
            ),
            ("read_file", read, "Reading src/main.rs (1-80)"),
            (
                "wait_agents",
                json!({"agent_ids": ["c2"]}),
                "Waiting for c2",
            ),
            (
                "exec",
                json!({"code": "await tools.read({})"}),
                "Running code",
            ),
            (
                "submit_result",
                json!({"answer": "x"}),
                "Submitting its result",
            ),
            (
                "mcp__tracker__close",
                json!({"id": 4}),
                "Using mcp__tracker__close",
            ),
            (
                "bash",
                json!({"command": "make\nmake check"}),
                "Running make↵make check",
            ),
        ];
        for (name, arguments, expected) in cases {
            assert_eq!(action(name, arguments, None), expected);
        }
        // A call cut to its preview keeps the subject the runtime took.
        let cut = json!("{\"path\": \"notes.md\", \"content\": \"a long");
        assert_eq!(
            action("write_file", cut, Some("notes.md")),
            "Writing notes.md"
        );
        let key = format!("curl -H 'Authorization: Bearer sk-{}'", "a1B2".repeat(12));
        let secret = action("bash", json!({"command": key}), None);
        assert!(!secret.contains("a1B2"), "{secret}");
        let long = action("bash", json!({"command": "x".repeat(9_000)}), None);
        assert!(long.len() <= 240, "{}", long.len());
        assert_eq!(tool_action("bash", None, None), "Running a command");
    }
}
