//! The tree's model-visible text: tool descriptions, the delegation policy
//! sentences, the template-card header lines, and the refusal messages.
//!
//! Tool descriptions are the model-visible protocol — the tests below
//! asserts the text quotes the protocol's own constants — so the canonical
//! strings belong to the tree. A shared prompt module that re-voices a
//! description constructs its own table; nothing here
//! is edited from outside.

pub mod errors;

use crate::orchestration::protocol::Delegation;

/// `spawn_agent` tool description template; `{await}` is the presented await
/// tool, `{nodes}` and `{children}` are the caller's granted tree and
/// direct-child bounds, and `{cards}` is the working-set template block.
pub const PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE: &str = "Spawn a child agent from a template below. Required: template and prompt; the child starts from prompt. tier is read_only (no file writes) or mutate, defaulting to and clipped at the template's ceiling. Children share your checkout; workspace=fork gives one its own copy, which you adopt or discard with apply_agent_changes once it finishes. machine names another paired runner and needs workspace_path, an absolute directory on it; a child there works in that directory, never in a fork. The child's final message is its result. Pass output_schema, a JSON object schema like {\"type\":\"object\",\"properties\":{\"summary\":{\"type\":\"string\"}},\"required\":[\"summary\"]}, only when you need a validated object: the child then returns it through submit_result. Results arrive as messages; {await} blocks until a child settles. Caps: {nodes} live nodes, depth 4, {children} undelivered or active direct children; messages ≤16384 bytes; results ≤262144 bytes.\n\n{cards}";

/// `message_agent` tool description.
pub const PLAK_TOPOLOGY_MESSAGE_DESCRIPTION: &str = "Message another agent by agent_id; the host picks the delivery. Your running child is steered within its current turn. Your idle finished child, or one that needs recovery, starts a new turn on the message in the same conversation, keeping its result schema; refresh=false skips first merging your current state into its fork; where both changed the same text, its files get conflict markers for it to resolve, and any other conflict, or an older runner, leaves its fork as it was, so discard it and spawn a new child. Anything else waits in the recipient's inbox. purpose is coordinate (default), finding, question or reply; a reply names the message it answers in in_reply_to.";

/// `list_agents` tool description; `{limit}`, `{max}` and `{bytes}` are the
/// page bounds.
pub const PLAK_TOPOLOGY_LIST_DESCRIPTION_TEMPLATE: &str = "List the agents you can see, active first, then the most recently finished: up to limit rows (default {limit}, max {max}) after offset. Closed agents are left out unless include_closed=true. Each row names the agent's status, template, description, machine and workspace_path, and a forked child's unadopted candidate. A page stops before {bytes} bytes; next_offset reads the next one. inbox previews your unread mail; wait_agents returns full bodies.";

/// `wait_agents` tool description.
pub const PLAK_TOPOLOGY_WAIT_DESCRIPTION: &str = "Wait until a watched child settles (finished, failed or interrupted) or sends a question, reply or urgent mail. Omit agent_ids to watch every child that has not reported; no_pending_children means all have. Returns agents[] with each child's status and attempt, whose output_json is its result once it finished: the object it submitted, or its final message as a JSON string; a failed attempt's failure names why (such as overloaded, rate_limited, provider_unreachable or context_limit) and a blocked one's blocked names the exhausted quota, and nothing reruns it until you re-task it with message_agent. mail[] carries full unread bodies, acknowledged once. timeout_ms defaults to 300000, max 3600000.";

/// `list_machines` tool description.
pub const PLAK_MACHINES_DESCRIPTION: &str = "List this home's paired machines with what each is doing and has free: CPU, memory, GPUs. Check it before you start heavy work or pick a spawn_agent machine. state is free, bursts, busy or strained, with its reason; it describes the last hour, so work about to start is not in it. GPU memory can be full on a free machine. null means the machine did not report that.";

/// `stop_agent` tool description.
pub const PLAK_TOPOLOGY_STOP_DESCRIPTION: &str = "Stop a child. mode=interrupt (default) cancels its current turn only; it stays listable and a later message_agent starts a new turn. mode=close ends it and its descendants permanently; with discard_workspace=true a forked child's copy and its unadopted work are dropped too.";

/// `apply_agent_changes` tool description.
pub const PLAK_TOPOLOGY_APPLY_DESCRIPTION: &str = "Apply a forked child's finished work. action=adopt lands the work its latest sealed attempt left, if not yet adopted, in your checkout as working-tree changes with no commit; an attempt that left its fork as its base leaves nothing to adopt, and older work is never landed in its place; refused with merge_conflict lists the conflicting paths and changes nothing, so message the child to redo its work on your current state; work still holding conflict markers is refused the same way; recovery_required means the landing's effect on your checkout is unknown, so inspect it before adopting again. With expected_target, which you read as `git rev-parse HEAD^{tree}` of your checkout with no uncommitted or untracked changes, or as `jj log --no-graph -r @ -T commit_id` on jj, a checkout that moved from it is refused with target_changed, which names its current snapshot, and nothing changes. action=discard drops the child's fork and its unadopted work. A child that shared your checkout has nothing to apply.";

/// `submit_result` tool description, on a child spawned with an
/// `output_schema`; the tool's arguments are that schema.
pub const PLAK_TOPOLOGY_SUBMIT_DESCRIPTION: &str = "Submit this assignment's result: the arguments are the result object, validated against the schema your parent asked for. Call it once the work is done, then end your turn.";

/// Delegation policy, `explicit`. Pinned model-visible policy text.
pub const PLAK_DELEGATION_EXPLICIT: &str = "Spawn sub-agents only when the user asks for delegation, sub-agents, or parallel work. Requests for depth, thoroughness, or research are not that permission. When asked, actually spawn; saying you will is not delegation. Otherwise do the work yourself.";

/// Delegation policy, `proactive`. Pinned model-visible policy text.
pub const PLAK_DELEGATION_PROACTIVE: &str = "Spawn sub-agents for independent subtasks when that keeps your own context clean or lets work run in parallel with yours. Do small or sequential work yourself. Choose the template from the cards below.";

/// Exactly one delegation sentence per spawn-capable node.
#[must_use]
pub const fn delegation_policy_sentence(delegation: Delegation) -> &'static str {
    match delegation {
        Delegation::Explicit => PLAK_DELEGATION_EXPLICIT,
        Delegation::Proactive => PLAK_DELEGATION_PROACTIVE,
    }
}

/// First line of template cards compiled into `spawn_agent` descriptions.
pub const PLAK_TEMPLATE_CARDS_HEADER: &str = "Spawn by template name only. Do not name accounts, models, or effort. Templates you may spawn:";

/// Card bullet when the working set leaves this node nothing to spawn.
pub const PLAK_TEMPLATE_CARDS_NONE: &str =
    "- (none; spawn_agent fails closed until [roster] working_set names another template)";

/// The capability-line segment naming the optional tools a template selects,
/// in the template's order, so a parent can route by capability. `None` when
/// the template selects none, which leaves the card unchanged.
pub fn template_card_tools<I>(names: I) -> Option<String>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let names = names
        .into_iter()
        .map(|name| name.as_ref().to_owned())
        .collect::<Vec<_>>();
    (!names.is_empty()).then(|| format!("tools {}", names.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::protocol::{
        DEFAULT_WAIT_TIMEOUT_MS, MAX_MESSAGE_BYTES, MAX_OUTPUT_JSON_BYTES, MAX_TREE_DEPTH,
        MAX_WAIT_TIMEOUT_MS,
    };

    #[test]
    fn topology_spawn_limits_match_protocol_constants() {
        assert!(PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE.contains("{nodes} live nodes"));
        assert!(PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE.contains(&MAX_TREE_DEPTH.to_string()));
        assert!(
            PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE
                .contains("{children} undelivered or active direct children")
        );
        assert!(PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE.contains(&MAX_MESSAGE_BYTES.to_string()));
        assert!(
            PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE.contains(&MAX_OUTPUT_JSON_BYTES.to_string())
        );
        assert!(
            PLAK_TOPOLOGY_WAIT_DESCRIPTION.contains(&DEFAULT_WAIT_TIMEOUT_MS.to_string())
                && PLAK_TOPOLOGY_WAIT_DESCRIPTION.contains(&MAX_WAIT_TIMEOUT_MS.to_string())
        );
    }

    /// Retired sentences must not come back through a constant.
    #[test]
    fn topology_descriptions_name_no_removed_surface() {
        for text in [
            PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE,
            PLAK_TOPOLOGY_MESSAGE_DESCRIPTION,
            PLAK_TOPOLOGY_LIST_DESCRIPTION_TEMPLATE,
            PLAK_MACHINES_DESCRIPTION,
            PLAK_TOPOLOGY_WAIT_DESCRIPTION,
            PLAK_TOPOLOGY_STOP_DESCRIPTION,
            PLAK_TOPOLOGY_APPLY_DESCRIPTION,
            PLAK_TOPOLOGY_SUBMIT_DESCRIPTION,
            PLAK_TEMPLATE_CARDS_HEADER,
            PLAK_TEMPLATE_CARDS_NONE,
            PLAK_DELEGATION_EXPLICIT,
            PLAK_DELEGATION_PROACTIVE,
        ] {
            for removed in [
                "merge_workspace",
                "workspace_mode",
                "write_effect",
                "new_worktree",
                "immediately",
                "until it settles",
                "roster class",
                "does not merge worktrees",
                "rejects it",
                "child_may_spawn",
                "turn_token",
                "send_agent_message",
                "wait_agent ",
                "interrupt_agent",
                "close_agent",
                "adopt_candidate",
                "discard_workspace,",
                "output_schema_json",
            ] {
                assert!(!text.contains(removed), "{removed} in {text}");
            }
        }
    }

    /// each `delegation` value renders its own sentence, and
    /// exactly one of them.
    #[test]
    fn a_card_names_selected_tools_in_template_order_and_nothing_when_none() {
        assert_eq!(
            template_card_tools(["web_search", "x_search", "mcp:github"]).as_deref(),
            Some("tools web_search, x_search, mcp:github")
        );
        assert_eq!(
            template_card_tools(["mcp:linear/list_issues"]).as_deref(),
            Some("tools mcp:linear/list_issues")
        );
        assert_eq!(template_card_tools(Vec::<String>::new()), None);
    }

    #[test]
    fn each_delegation_value_renders_exactly_one_sentence() {
        for (delegation, expected) in [
            (Delegation::Explicit, PLAK_DELEGATION_EXPLICIT),
            (Delegation::Proactive, PLAK_DELEGATION_PROACTIVE),
        ] {
            let sentence = delegation_policy_sentence(delegation);
            assert_eq!(sentence, expected);
            assert_eq!(sentence.matches("Spawn sub-agents").count(), 1);
            let other = delegation_policy_sentence(match delegation {
                Delegation::Explicit => Delegation::Proactive,
                Delegation::Proactive => Delegation::Explicit,
            });
            assert_ne!(sentence, other);
            assert!(!sentence.contains(other));
        }
        assert!(PLAK_DELEGATION_EXPLICIT.starts_with("Spawn sub-agents only when the user asks"));
        assert!(PLAK_DELEGATION_PROACTIVE.starts_with("Spawn sub-agents for independent subtasks"));
    }
}
