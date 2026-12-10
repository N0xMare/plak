//! Portable topology tool contracts: the input schemas and descriptions a
//! node is granted, for hosts that execute the tools elsewhere.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ProductAgentTree;
use super::text::{
    PLAK_TOPOLOGY_ADOPT_DESCRIPTION_TEMPLATE, PLAK_TOPOLOGY_CLOSE_DESCRIPTION,
    PLAK_TOPOLOGY_DISCARD_DESCRIPTION, PLAK_TOPOLOGY_INTERRUPT_DESCRIPTION,
    PLAK_TOPOLOGY_LIST_DESCRIPTION, PLAK_TOPOLOGY_SEND_DESCRIPTION,
    PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE, PLAK_TOPOLOGY_SUBMIT_DESCRIPTION,
    PLAK_TOPOLOGY_WAIT_DESCRIPTION,
};
use crate::orchestration::protocol::{MAX_DIRECT_CHILDREN, MAX_TREE_NODES, TopologyError};

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// The argument shapes of the topology tools, in every vocabulary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TopologySchema {
    /// `spawn_agent`.
    Spawn,
    /// `send_agent_message`.
    Send,
    /// `list_agents`.
    List,
    /// `wait_agent`.
    Wait,
    /// `interrupt_agent` and `close_agent`.
    AgentScoped,
    /// `submit_result`.
    Submit,
    /// `adopt_candidate`.
    Adopt,
    /// `discard_workspace`.
    Discard,
    /// Grok's output slot.
    TaskOutput,
    /// Grok's kill slot.
    TaskKill,
    /// pi's `wait`.
    JobsWait,
    /// pi's `stop`.
    JobsStop,
}

/// The spawn enum is this node's menu (the working set for the root, its
/// own card's `spawns` list otherwise), never a fixed set.
///
/// A spawn runs on the caller's runner, sharing its checkout or forking a
/// copy of it, so the schema offers `workspace` but no `runner` or candidate
/// `inputs`: without a copy carried between runners they could only be
/// refused `mint_unavailable`.
pub fn topology_tool_schema(kind: TopologySchema, spawnable_templates: &[String]) -> Value {
    match kind {
        TopologySchema::Spawn => object_schema(
            json!({
                "template": {
                    "type": "string",
                    "enum": spawnable_templates,
                    "description": "Template to spawn, from the cards below."
                },
                "description": {
                    "type": "string",
                    "description": "Short label for the attempt; does not select bind."
                },
                "prompt": {
                    "type": "string",
                    "description": "Task brief for the child agent."
                },
                "output_schema_json": {
                    "type": "string",
                    "description": "JSON string holding the child's submit_result object schema. Property types are object, array, string, number, integer, or boolean; no $ref and no combinators."
                },
                "tier": {
                    "type": "string",
                    "enum": ["read_only", "execute", "mutate"]
                },
                "workspace": {
                    "type": "string",
                    "enum": ["inherit", "fork"],
                    "description": "inherit (default) shares your checkout; fork gives the child its own copy of it, which you adopt or discard once the child seals it."
                },
                "request_key": {
                    "type": "string",
                    "description": "Your own key for this spawn. A repeat with the same key and the same brief returns the same child instead of spawning a second one; the same key on a different brief is refused request_key_conflict."
                }
            }),
            &["template", "prompt", "output_schema_json", "tier"],
        ),
        TopologySchema::Send => object_schema(
            json!({
                "acknowledge_recovery": {
                    "type": "string"
                },
                "refresh": { "type": "boolean" },
                "agent_id": { "type": "string" },
                "message": { "type": "string" },
                "purpose": {
                    "type": "string",
                    "enum": ["coordinate", "finding", "question", "reply", "followup"]
                },
                "priority": {
                    "type": "string",
                    "enum": ["deferred", "urgent"]
                },
                "in_reply_to": {
                    "type": "string"
                },
                "output_schema_json": {
                    "type": "string"
                }
            }),
            &["agent_id", "message"],
        ),
        TopologySchema::List => object_schema(
            json!({
                "include_self": { "type": "boolean" },
                "include_completed": { "type": "boolean" },
                "include_read": { "type": "boolean" }
            }),
            &[],
        ),
        TopologySchema::Wait => object_schema(
            json!({
                "agent_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1
                }
            }),
            &[],
        ),
        TopologySchema::AgentScoped => object_schema(
            json!({
                "agent_id": { "type": "string" },
                "expected_attempt_id": {
                    "type": "string",
                    "description": "Refused with attempt_mismatch unless it is the child's current attempt."
                }
            }),
            &["agent_id"],
        ),
        TopologySchema::Submit => object_schema(
            json!({
                "turn_token": { "type": "integer", "minimum": 1 },
                "output_json": { "type": "string" }
            }),
            &["turn_token", "output_json"],
        ),
        TopologySchema::Adopt => object_schema(
            json!({
                "candidate_id": { "type": "string" },
                "expected_target": {
                    "type": "string",
                    "description": "Snapshot of your checkout the adoption must land on."
                },
                "evidence": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Review attempt ids recorded with the adoption."
                }
            }),
            &["candidate_id"],
        ),
        TopologySchema::Discard => object_schema(
            json!({ "workspace_id": { "type": "string" } }),
            &["workspace_id"],
        ),
        TopologySchema::TaskOutput => object_schema(
            json!({
                "task_ids": {
                    "description": "Process ids returned by run_terminal_command (N or pN) and child agent ids.",
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 128,
                    "items": { "type": "string" }
                },
                "timeout_ms": {
                    "description": "How long to await, in milliseconds, when this turn needs the result; clamped to 3600000 (1 hour). Omit or pass 0 for an immediate snapshot.",
                    "type": "integer",
                    "minimum": 0
                }
            }),
            &["task_ids"],
        ),
        TopologySchema::TaskKill => object_schema(
            json!({
                "task_id": {
                    "description": "Process id (N or pN) to stop, or child agent id to interrupt.",
                    "type": "string"
                }
            }),
            &["task_id"],
        ),
        TopologySchema::JobsWait => object_schema(
            json!({
                "ids": {
                    "description": "Process ids returned by bash (N or pN) and child agent ids; omit for every child that has not reported and every own process",
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 128,
                    "items": { "type": "string" }
                },
                "timeout_ms": {
                    "description": "Omit for 300000; clamped to 3600000; 0 returns a snapshot",
                    "type": "integer",
                    "minimum": 0
                }
            }),
            &[],
        ),
        TopologySchema::JobsStop => object_schema(
            json!({
                "id": {
                    "description": "Process id returned by bash (N or pN) to stop, or child agent id to interrupt",
                    "type": "string"
                }
            }),
            &["id"],
        ),
    }
}

/// One granted topology tool as presented to the model.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolContract {
    /// Canonical tool name.
    pub name: String,
    /// Model-facing description.
    pub description: String,
    /// JSON Schema of the arguments.
    pub schema: Value,
}

/// Topology tools a hosted tree serves. Adoption and discard run on the
/// tree's runner as VCS stages.
pub const LINE_TOPOLOGY_TOOLS: [&str; 9] = [
    "spawn_agent",
    "send_agent_message",
    "list_agents",
    "wait_agent",
    "interrupt_agent",
    "close_agent",
    "submit_result",
    "adopt_candidate",
    "discard_workspace",
];

impl ProductAgentTree {
    /// The topology tools this caller is granted right now, in wire order.
    ///
    /// `spawn_agent` is withheld when the caller's spawn menu is empty: an
    /// advertised tool that can only fail closed is worse than an absent one.
    ///
    /// # Errors
    ///
    /// Refuses when `caller_id` is not a node of this tree.
    pub fn compiled_tool_names(&self, caller_id: &str) -> Result<Vec<&'static str>, TopologyError> {
        let grant = self.grant(caller_id)?;
        let node = self.node(caller_id)?;
        let remaining_depth = node.depth < grant.max_depth;
        let mut names = grant.compiled_tool_names(caller_id == self.root_agent_id, remaining_depth);
        // An empty menu must not advertise spawn_agent. The tree API still
        // fails closed with template_not_spawnable or template_unknown.
        let caller_template = node.template.as_ref().map(super::TemplateName::as_str);
        if self
            .caller_epoch(caller_id)?
            .spawnable_template_names(caller_template)
            .next()
            .is_none()
        {
            names.retain(|name| *name != "spawn_agent");
        }
        Ok(names)
    }

    /// The caller's granted topology tools in the Plak vocabulary, limited
    /// to [`LINE_TOPOLOGY_TOOLS`], with its own spawn menu and cards.
    ///
    /// # Errors
    /// Refuses an unknown caller or a missing epoch.
    pub fn line_tool_contracts(&self, caller_id: &str) -> Result<Vec<ToolContract>, TopologyError> {
        let compiled = self.compiled_tool_names(caller_id)?;
        let epoch = self.caller_epoch(caller_id)?;
        let template = self
            .node(caller_id)?
            .template
            .as_ref()
            .map(|template| template.as_str().to_owned());
        let spawnable: Vec<String> = epoch
            .spawnable_template_names(template.as_deref())
            .map(|name| name.as_str().to_owned())
            .collect();
        let mut tools = Vec::new();
        for name in LINE_TOPOLOGY_TOOLS {
            if !compiled.contains(&name) {
                continue;
            }
            let description = match name {
                "spawn_agent" => {
                    let grant = self.grant(caller_id)?;
                    PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE
                        .replace("{await}", "wait_agent")
                        .replace(
                            "{nodes}",
                            &MAX_TREE_NODES.min(usize::from(grant.max_nodes)).to_string(),
                        )
                        .replace(
                            "{children}",
                            &MAX_DIRECT_CHILDREN
                                .min(usize::from(grant.max_children))
                                .to_string(),
                        )
                        .replace("{cards}", &epoch.template_cards(template.as_deref()))
                }
                "send_agent_message" => PLAK_TOPOLOGY_SEND_DESCRIPTION.to_owned(),
                "list_agents" => PLAK_TOPOLOGY_LIST_DESCRIPTION.to_owned(),
                "wait_agent" => PLAK_TOPOLOGY_WAIT_DESCRIPTION.to_owned(),
                "interrupt_agent" => PLAK_TOPOLOGY_INTERRUPT_DESCRIPTION.to_owned(),
                "close_agent" => PLAK_TOPOLOGY_CLOSE_DESCRIPTION.to_owned(),
                "adopt_candidate" => {
                    PLAK_TOPOLOGY_ADOPT_DESCRIPTION_TEMPLATE.replace("{await}", "wait_agent")
                }
                "discard_workspace" => PLAK_TOPOLOGY_DISCARD_DESCRIPTION.to_owned(),
                _ => PLAK_TOPOLOGY_SUBMIT_DESCRIPTION.to_owned(),
            };
            let schema = match name {
                "spawn_agent" => topology_tool_schema(TopologySchema::Spawn, &spawnable),
                "send_agent_message" => topology_tool_schema(TopologySchema::Send, &spawnable),
                // The tree lists the caller's visible roster; it takes no options.
                "list_agents" => object_schema(json!({}), &[]),
                "wait_agent" => topology_tool_schema(TopologySchema::Wait, &spawnable),
                "submit_result" => topology_tool_schema(TopologySchema::Submit, &spawnable),
                "adopt_candidate" => topology_tool_schema(TopologySchema::Adopt, &spawnable),
                "discard_workspace" => topology_tool_schema(TopologySchema::Discard, &spawnable),
                _ => topology_tool_schema(TopologySchema::AgentScoped, &spawnable),
            };
            tools.push(ToolContract {
                name: name.to_owned(),
                description,
                schema,
            });
        }
        Ok(tools)
    }
}
