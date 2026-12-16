//! Topology tools on a line. The model calls them here; the owning tree
//! executes them. A call is keyed by its turn and provider call identity, so
//! a call replayed after a reset receives the tree's recorded reply.

use std::sync::Arc;

use futures_channel::{mpsc, oneshot};
use futures_util::future::{Either, select};
use plakous::model::{
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
};
use plakous::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::{Value, json};

use crate::hosted::cloud::tree::{TopologyReply, TopologyTool};
use crate::orchestration::tree::tool_surface::ToolContract;

const ISSUER: &[u8] = b"plak.hosted-topology.v1";

/// One model call waiting for the tree's reply.
pub struct TopologyRequest {
    /// Stable call identity across replays of the same tool call.
    pub call: String,
    /// The validated invocation.
    pub tool: TopologyTool,
    /// Sent by a Code Mode cell nested in a tool call.
    pub nested: bool,
    /// Receives the committed reply.
    pub reply: oneshot::Sender<TopologyReply>,
}

/// What the line's tool executors send its actor.
pub enum TopologyMessage {
    /// A call waiting for the tree's reply.
    Call(TopologyRequest),
    /// A Code Mode cell stored the answer of the call with this identity.
    Stored(String),
    /// A Code Mode cell's nested call took a step.
    Nested(crate::hosted::cloud::tree::NestedCallFact),
}

/// The sending half the line's tool executors share. It is `Send`; the
/// receiving half stays with the single-threaded line actor.
#[derive(Clone)]
pub struct TopologyPort(mpsc::UnboundedSender<TopologyMessage>);

impl TopologyPort {
    #[cfg(test)]
    pub(crate) fn send_for_test(&self, request: TopologyRequest) {
        assert!(
            self.0
                .unbounded_send(TopologyMessage::Call(request))
                .is_ok()
        );
    }

    /// Tells the actor that a cell stored the answer of the call `call`,
    /// which the line reports to the tree with its next facts. Dropped when
    /// the actor is gone.
    pub fn stored(&self, call: String) {
        let _ = self.0.unbounded_send(TopologyMessage::Stored(call));
    }

    /// Tells the actor of one nested call step of a cell, which the line
    /// reports to the tree so the call shows as its own row. Dropped when
    /// the actor is gone.
    pub fn nested(&self, step: crate::hosted::cloud::tree::NestedCallFact) {
        let _ = self.0.unbounded_send(TopologyMessage::Nested(step));
    }
}

/// A port and the receiver the actor serves.
#[must_use]
pub fn topology_port() -> (TopologyPort, mpsc::UnboundedReceiver<TopologyMessage>) {
    let (sender, receiver) = mpsc::unbounded();
    (TopologyPort(sender), receiver)
}

/// The tree-call identity of one model tool call.
#[must_use]
pub fn call_identity(turn: &str, call: &str) -> String {
    format!(
        "topology:{}",
        plakous::model::sha256_hex(&[turn.as_bytes(), b"\0", call.as_bytes()])
    )
}

/// Builds the registrations for the tools the tree granted this line.
///
/// # Errors
/// Refuses an invalid tool name, schema or identity.
pub fn topology_registrations(
    tools: &[ToolContract],
    port: &TopologyPort,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    let invalid =
        |message: &str| ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidDefinition, message);
    tools
        .iter()
        .map(|contract| {
            let name = contract.name.as_str();
            let mutating = !matches!(name, "list_agents" | "wait_agents");
            let definition = ToolDefinition::new(
                ToolName::new(name).map_err(|_| invalid("topology tool name is invalid"))?,
                "plak.topology.v1",
                contract.description.clone(),
                ToolInputContract::structured(contract.schema.clone())
                    .map_err(|_| invalid("topology tool schema is invalid"))?,
                ToolOutputContract::portable_model_content(),
                ToolConcurrency::Serial,
                if mutating {
                    ToolEffect::Mutating
                } else {
                    ToolEffect::ReadOnly
                },
            )
            .map_err(|_| invalid("topology tool definition is invalid"))?;
            Ok(ToolRegistration::new(
                RegisteredToolId::new(format!("plak.hosted-topology.{name}.v1"))
                    .map_err(|_| invalid("topology tool id is invalid"))?,
                ToolExecutorId::new(format!("plak.hosted-topology.{name}.executor.v1"))
                    .map_err(|_| invalid("topology executor id is invalid"))?,
                ToolExecutorBindingIdentity::new(1, &[ISSUER, name.as_bytes()])
                    .map_err(|_| invalid("topology binding identity is invalid"))?,
                definition,
                Arc::new(LineTopologyTool {
                    name: name.to_owned(),
                    port: port.clone(),
                }),
            )
            .nested_eligible())
        })
        .collect()
}

struct LineTopologyTool {
    name: String,
    port: TopologyPort,
}

/// Decodes the model's arguments as the tree's tool request.
fn tool_request(name: &str, arguments: &Value) -> Result<TopologyTool, serde_json::Error> {
    serde_json::from_value(json!({ "name": name, "args": arguments }))
}

fn present(reply: TopologyReply) -> Result<ToolOutcome, ToolRuntimeError> {
    match reply {
        TopologyReply::Completed { result } => ToolOutcome::success_text(result.to_string()),
        TopologyReply::Refused { code, message } => ToolOutcome::failure_text(
            json!({ "error": { "code": code, "message": message } }).to_string(),
        ),
        TopologyReply::Pending => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            "topology reply is still pending",
        )),
    }
}

impl ToolExecutor for LineTopologyTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let call = call_identity(
                &invocation.turn_id().to_string(),
                &invocation.call_id().to_string(),
            );
            call_nested(
                &self.port,
                &self.name,
                invocation.arguments().value().as_ref(),
                call,
                false,
                &context,
            )
            .await
        })
    }
}

/// Runs topology tool `name` as the tree call `call`, for the model or, when
/// `nested`, for a Code Mode cell nested in its tool call. A call replayed
/// under the same identity receives the tree's recorded reply.
///
/// # Errors
/// Fails when the tree link is gone, the reply is still pending, or
/// `context` is cancelled.
pub async fn call_nested(
    port: &TopologyPort,
    name: &str,
    arguments: &Value,
    call: String,
    nested: bool,
    context: &ToolContext,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let tool = match tool_request(name, arguments) {
        Ok(tool) => tool,
        Err(error) => {
            return ToolOutcome::failure_text(
                json!({ "error": { "code": "schema_mismatch", "message": error.to_string() } })
                    .to_string(),
            );
        }
    };
    let (reply, receiver) = oneshot::channel();
    let request = TopologyMessage::Call(TopologyRequest {
        call,
        tool,
        nested,
        reply,
    });
    let unavailable = || {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            "the line's tree link is unavailable",
        )
    };
    port.0.unbounded_send(request).map_err(|_| unavailable())?;
    let cancelled = std::pin::pin!(context.cancellation().cancelled());
    match select(receiver, cancelled).await {
        Either::Left((Ok(reply), _)) => present(reply),
        Either::Left((Err(_), _)) => Err(unavailable()),
        Either::Right(((), _)) => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Cancelled,
            "topology call cancelled",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_identity_is_a_command_id_and_stable() {
        let id = call_identity("turn-1", "call-1");
        assert!(plakous::agent::CommandId::new(&id).is_ok());
        assert_eq!(id, call_identity("turn-1", "call-1"));
        assert_ne!(id, call_identity("turn-1", "call-2"));
    }

    #[test]
    fn model_arguments_decode_as_tree_requests() {
        assert!(matches!(
            tool_request("list_agents", &json!({})),
            Ok(TopologyTool::ListAgents(request)) if request.page_limit() == 20
        ));
        assert!(matches!(
            tool_request("list_agents", &json!({"include_closed": true, "limit": 5, "offset": 10})),
            Ok(TopologyTool::ListAgents(request))
                if request.include_closed == Some(true) && request.page_limit() == 5
        ));
        // The schema the model sees takes only those three; a guessed
        // option is refused, not ignored.
        assert!(tool_request("list_agents", &json!({"include_read": true})).is_err());
        assert!(matches!(
            tool_request("wait_agents", &json!({"agent_ids": ["c1"]})),
            Ok(TopologyTool::WaitAgents(_))
        ));
        assert!(matches!(
            tool_request("stop_agent", &json!({"agent_id": "c1"})),
            Ok(TopologyTool::StopAgent(request))
                if request.mode == crate::orchestration::protocol::StopMode::Interrupt
        ));
        // submit_result's arguments are the result object itself.
        assert!(matches!(
            tool_request("submit_result", &json!({"ok": true})),
            Ok(TopologyTool::SubmitResult(request)) if request.output == json!({"ok": true})
        ));
        for retired in [
            "send_agent_message",
            "wait_agent",
            "interrupt_agent",
            "close_agent",
            "adopt_candidate",
            "discard_workspace",
        ] {
            assert!(
                tool_request(retired, &json!({"agent_id": "c1"})).is_err(),
                "{retired}"
            );
        }
    }
}
