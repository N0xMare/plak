//! Portable topology tool contracts: the input schemas and descriptions a
//! node is granted, for hosts that execute the tools elsewhere.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ProductAgentTree;
use super::text::{
    PLAK_MACHINES_DESCRIPTION, PLAK_TOPOLOGY_APPLY_DESCRIPTION,
    PLAK_TOPOLOGY_LIST_DESCRIPTION_TEMPLATE, PLAK_TOPOLOGY_MESSAGE_DESCRIPTION,
    PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE, PLAK_TOPOLOGY_STOP_DESCRIPTION,
    PLAK_TOPOLOGY_SUBMIT_DESCRIPTION, PLAK_TOPOLOGY_WAIT_DESCRIPTION,
};
use crate::orchestration::protocol::{
    DEFAULT_LIST_AGENTS_LIMIT, MAX_DIRECT_CHILDREN, MAX_LIST_AGENTS_BYTES, MAX_LIST_AGENTS_LIMIT,
    MAX_TREE_NODES, TopologyError,
};

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// The argument schema of one topology tool. The spawn enum is the caller's
/// own menu; `submit_result` takes the caller's own result schema.
fn tool_schema(name: &str, spawnable_templates: &[String], result_schema: &str) -> Value {
    match name {
        "spawn_agent" => object_schema(
            json!({
                "template": {
                    "type": "string",
                    "enum": spawnable_templates,
                    "description": "Template to spawn, from the cards below."
                },
                "description": {
                    "type": "string",
                    "description": "Short label shown in the tree."
                },
                "prompt": {
                    "type": "string",
                    "description": "Task brief for the child agent."
                },
                "tier": {
                    "type": "string",
                    "enum": ["read_only", "mutate"]
                },
                "workspace": {
                    "type": "string",
                    "enum": ["inherit", "fork"],
                    "description": "inherit (default) shares your checkout; fork gives the child its own copy of it."
                },
                "machine": {
                    "type": "string",
                    "description": "Paired runner to run the child on; omit for your own. Another machine needs workspace_path."
                },
                "workspace_path": {
                    "type": "string",
                    "description": "Absolute directory the child works in on its machine."
                },
                "output_schema": {
                    "type": "string",
                    "description": "Optional JSON text of an object schema the child's result must match. Omit it to take the child's final message."
                },
                "request_key": {
                    "type": "string",
                    "description": "Your own key for this spawn: a repeat with the same key and brief returns the same child."
                }
            }),
            &["template", "prompt"],
        ),
        "message_agent" => object_schema(
            json!({
                "agent_id": { "type": "string" },
                "message": { "type": "string" },
                "purpose": {
                    "type": "string",
                    "enum": ["coordinate", "finding", "question", "reply"]
                },
                "in_reply_to": { "type": "string" },
                "refresh": { "type": "boolean" }
            }),
            &["agent_id", "message"],
        ),
        "wait_agents" => object_schema(
            json!({
                "agent_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1
                },
                "timeout_ms": { "type": "integer", "minimum": 1 }
            }),
            &[],
        ),
        "list_agents" => object_schema(
            json!({
                "include_closed": { "type": "boolean" },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_LIST_AGENTS_LIMIT
                },
                "offset": { "type": "integer", "minimum": 0 }
            }),
            &[],
        ),
        "stop_agent" => object_schema(
            json!({
                "agent_id": { "type": "string" },
                "mode": { "type": "string", "enum": ["interrupt", "close"] },
                "discard_workspace": { "type": "boolean" }
            }),
            &["agent_id"],
        ),
        "apply_agent_changes" => object_schema(
            json!({
                "agent_id": { "type": "string" },
                "action": { "type": "string", "enum": ["adopt", "discard"] },
                "expected_target": {
                    "type": "string",
                    "description": "adopt only: your checkout's `git rev-parse HEAD^{tree}` when it has no uncommitted or untracked changes, its `jj log --no-graph -r @ -T commit_id` on jj, or the snapshot a target_changed refusal names; the adopt lands only on it."
                }
            }),
            &["agent_id", "action"],
        ),
        _ => serde_json::from_str(result_schema).unwrap_or_else(|_| object_schema(json!({}), &[])),
    }
}

/// The read-only machines tool. Its calls share the history calls' path from
/// a line to Home.
pub const MACHINES_TOOL: &str = "list_machines";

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

impl ProductAgentTree {
    /// The caller's granted topology tools in the Plak vocabulary, with its
    /// own spawn menu and cards, and the machines tool, which every agent
    /// gets and Home answers.
    ///
    /// # Errors
    /// Refuses an unknown caller or a missing epoch.
    pub fn line_tool_contracts(&self, caller_id: &str) -> Result<Vec<ToolContract>, TopologyError> {
        let grant = self.grant(caller_id)?;
        let node = self.node(caller_id)?;
        let epoch = self.caller_epoch(caller_id)?;
        let template = node.template.as_ref().map(super::TemplateName::as_str);
        let spawnable: Vec<String> = epoch
            .spawnable_template_names(template)
            .map(|name| name.as_str().to_owned())
            .collect();
        let submits = caller_id != self.root_agent_id && !node.output_schema_json.is_empty();
        let mut tools = Vec::new();
        for name in grant.compiled_tool_names(node.depth < grant.max_depth, submits) {
            if name == "spawn_agent" && spawnable.is_empty() {
                continue;
            }
            let description = match name {
                "spawn_agent" => PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE
                    .replace("{await}", "wait_agents")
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
                    .replace("{cards}", &epoch.template_cards(template)),
                "message_agent" => PLAK_TOPOLOGY_MESSAGE_DESCRIPTION.to_owned(),
                "wait_agents" => PLAK_TOPOLOGY_WAIT_DESCRIPTION.to_owned(),
                "list_agents" => PLAK_TOPOLOGY_LIST_DESCRIPTION_TEMPLATE
                    .replace("{limit}", &DEFAULT_LIST_AGENTS_LIMIT.to_string())
                    .replace("{max}", &MAX_LIST_AGENTS_LIMIT.to_string())
                    .replace("{bytes}", &MAX_LIST_AGENTS_BYTES.to_string()),
                "stop_agent" => PLAK_TOPOLOGY_STOP_DESCRIPTION.to_owned(),
                "apply_agent_changes" => PLAK_TOPOLOGY_APPLY_DESCRIPTION.to_owned(),
                _ => PLAK_TOPOLOGY_SUBMIT_DESCRIPTION.to_owned(),
            };
            tools.push(ToolContract {
                name: name.to_owned(),
                description,
                schema: tool_schema(name, &spawnable, &node.output_schema_json),
            });
        }
        tools.push(ToolContract {
            name: MACHINES_TOOL.to_owned(),
            description: PLAK_MACHINES_DESCRIPTION.to_owned(),
            schema: object_schema(json!({}), &[]),
        });
        Ok(tools)
    }
}
