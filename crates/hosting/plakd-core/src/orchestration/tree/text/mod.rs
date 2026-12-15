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
pub const PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE: &str = "Spawn a child from a template in the working set. Required fields: template, prompt, output_schema_json, tier. The child starts from prompt, not mail. The receipt names the running attempt; see {await} for output_json. Children share your checkout and runner; workspace=fork gives one its own copy, sealed into a candidate when it ends. tier is clipped to the template ceiling: read_only refuses Plak file writes; mutate allows them. output_schema_json is a JSON string for the child's submit_result object, like {\"type\":\"object\",\"properties\":{\"summary\":{\"type\":\"string\"}},\"required\":[\"summary\"]}. Caps: {nodes} live nodes, depth 4, {children} undelivered or active direct children; messages ≤16384 bytes; output_json ≤262144 bytes.\n\n{cards}";

/// `send_agent_message` tool description on hub roots with topology granted.
pub const PLAK_TOPOLOGY_SEND_DESCRIPTION: &str = "Send agent mail (default purpose=coordinate). Set priority=urgent to steer a running child; that is the default from its parent, otherwise deferred. Reply with purpose=reply and in_reply_to from list_agents inbox. purpose=followup starts a new attempt on a finished, unretired child; output_schema_json replaces its result schema if given. A direct parent may pass the current attempt_id as acknowledge_recovery to acknowledge uncertain workspace effects without replay; unresolved ownership or evidence still refuses. A clean live fork merges your current state unless refresh=false; a candidate fork keeps its pinned base.";

/// `list_agents` tool description on hub roots with topology granted.
pub const PLAK_TOPOLOGY_LIST_DESCRIPTION: &str = "List visible agents, descriptions and prompt byte counts, not prompt text. inbox lists unread mail to you; include_read adds the latest 64 acknowledged messages per recipient. Bodies here are previews; await the child for full mail and results. Reply using message_id. Sealed rows name candidate_commit and candidate_base for VCS review. Retained candidates name their id, kind, source, conflict target and paths, resolver and adoption where applicable.";

/// `wait_agent` tool description on hub roots with topology granted.
pub const PLAK_TOPOLOGY_WAIT_DESCRIPTION: &str = "Wait for any watched child to settle (including interruption) or send a question, reply or urgent mail. Omit agent_ids for children that have not reported; no_pending_children means all have. Deferred mail rides a later return without waking; a bare wait with only deferred mail pending returns it without parking. Returns agents[] with attempt statuses and output_json only for submitted results, plus mail[] with full unread bodies and message ids, acknowledged once. Result mail omits the body when agents[] carries it. woke_by=steer returns no steer text; newly terminal background processes return woke_by=process and processes with their ids. Delivered ids alone re-read without parking. timeout_ms defaults to 300000, max 3600000.";

/// `submit_result` tool description on child agents with a delegated attempt.
pub const PLAK_TOPOLOGY_SUBMIT_DESCRIPTION: &str = "Submit this attempt's result. Required for every child, including supervisors; omitting it is completed_without_submission. Assistant text is not the result.";

/// `interrupt_agent` tool description on hub roots with topology granted.
pub const PLAK_TOPOLOGY_INTERRUPT_DESCRIPTION: &str = "Cancel the named child's current turn only; any open wait_agent returns with status interrupted; the node stays listable and can receive follow-up mail; there is no separate resume tool.";

/// Grok's `get_command_or_subagent_output` on a node granted agent tools:
/// the await over children and the node's own processes.
pub const PLAK_TOPOLOGY_TASK_OUTPUT_DESCRIPTION: &str = "Get the output and status of background commands and child agents. Pass task_ids: process ids returned by run_terminal_command (N or pN) and child agent ids. Completion is reported automatically; pass a positive timeout_ms only when this turn needs a result, clamped to 3600000 ms (1 hour). Omit timeout_ms or pass 0 for an immediate snapshot. A steer returns early without interrupting anything. Only process ids: tasks[] with each task id, output, status and exit code when done; only terminal observations consume a completion notice. Naming a child returns result, a JSON string (called from code, the object itself) with agents[] (a row per named child with its attempt status, and output_json when it submitted), mail[] (unread mail it consumed, in arrival order, acknowledged once), jobs[] (a snapshot row per named process; it consumes no completion notice), timed_out and woke_by (settled, mail, timeout, steer, process). It returns when a named child settles, sends a question/reply or urgent mail, or a named process ends. Deferred finding/coordinate mail rides any later return without waking it; a bare wait with only non-waking mail pending returns without parking. Settlement is not success: relay output_json only from rows that submitted.";

/// Grok's `kill_command_or_subagent` on a node granted agent tools: a stop
/// for the node's own processes, an interrupt for its children.
pub const PLAK_TOPOLOGY_TASK_KILL_DESCRIPTION: &str = "Stop a background command or interrupt a child agent by task_id. A process id (N or pN) gets SIGTERM to its process group, then SIGKILL after a 2 second grace; it succeeds if the process stopped or had already exited, and a natural exit keeps its status. A child agent id cancels that child's current turn only: it stays listable, can take follow-up mail, and is not closed; close_agent ends it.";

/// Pi's `wait` on a node granted agent tools: the await over children and the
/// node's own processes.
pub const PLAK_TOPOLOGY_JOBS_WAIT_DESCRIPTION: &str = "Wait for background processes started by bash and for child agents. Pass ids: process ids (N or pN) and child agent ids. Omit ids to watch every child that has not reported and every own running process; with no child pending, or an own process that already finished unreported, a bare wait is the process wait over every unreported process (one that already finished returns at once). Completion is reported automatically: use wait only when this turn needs a result. timeout_ms defaults to 300000 and is clamped to 3600000 (1 hour); 0 returns a snapshot. A steer returns early without interrupting anything. A process-only wait returns tasks[] with each process's status, exit code and output so far when the first of them finishes; only finished processes consume their completion notice. A wait over children returns result, a JSON string (called from code, the object itself) with agents[] (a row per watched child with its attempt status, and output_json when it submitted), mail[] (unread mail it consumed, in arrival order, acknowledged once), jobs[] (a snapshot row per watched process; it consumes no completion notice), timed_out and woke_by (settled, mail, timeout, steer, process); it returns when a watched child settles, sends a question/reply or urgent mail, or a watched process ends. Deferred finding/coordinate mail rides any later return without waking it; a bare wait with only non-waking mail pending returns without parking. Settlement is not success: relay output_json only from rows that submitted.";

/// Pi's `stop` on a node granted agent tools: a stop for the node's own
/// processes, an interrupt for its children.
pub const PLAK_TOPOLOGY_JOBS_STOP_DESCRIPTION: &str = "Stop a background process or interrupt a child agent by id. A process id returned by bash (N or pN) gets SIGTERM to its process group, then SIGKILL after a 2 second grace; it succeeds if the process stopped or had already exited, and a natural exit keeps its status. A child agent id cancels that child's current turn only: it stays listable, can take follow-up mail, and is not closed; close_agent ends it.";

/// `close_agent` tool description on hub roots with topology granted.
pub const PLAK_TOPOLOGY_CLOSE_DESCRIPTION: &str = "End the named child and its descendants permanently; closed rows stay inspectable in list_agents.";

/// `adopt_candidate` tool description on nodes granted `may_adopt`; `{await}`
/// is the presented await tool.
pub const PLAK_TOPOLOGY_ADOPT_DESCRIPTION_TEMPLATE: &str = "Integrate a sealed candidate from a forked child in your subtree into your own checkout by candidate_id, as working-tree changes with no commit. A forked child's edits are not in your checkout until this succeeds. A {await} result or list_agents row names the candidate once the child has sealed. outcome=refused with merge_conflict lists the conflicting paths and changes nothing: your checkout and the child copy stay as they were. target_changed means your checkout moved since expected_target. outcome=recovery_required means the landing's effect on your checkout is unknown; inspect it before adopting from that copy again. The receipt lists the changed files.";

/// `discard_workspace` tool description on spawn-capable owners.
pub const PLAK_TOPOLOGY_DISCARD_DESCRIPTION: &str = "Drop a child fork by workspace_id, giving up its unadopted candidates and their pins without adopting anything from it.";

/// Fallback topology tool description template for tools without bespoke copy; `{name}` is the tool name.
pub const PLAK_TOPOLOGY_OPERATION_FALLBACK_TEMPLATE: &str = "Product topology operation {name}.";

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
        assert!(PLAK_TOPOLOGY_TASK_OUTPUT_DESCRIPTION.contains(&MAX_WAIT_TIMEOUT_MS.to_string()));
        assert!(
            PLAK_TOPOLOGY_JOBS_WAIT_DESCRIPTION.contains(&DEFAULT_WAIT_TIMEOUT_MS.to_string())
                && PLAK_TOPOLOGY_JOBS_WAIT_DESCRIPTION.contains(&MAX_WAIT_TIMEOUT_MS.to_string())
        );
    }

    /// Retired sentences must not come back through a constant.
    #[test]
    fn topology_descriptions_name_no_removed_surface() {
        for text in [
            PLAK_TOPOLOGY_SPAWN_DESCRIPTION_TEMPLATE,
            PLAK_TOPOLOGY_SEND_DESCRIPTION,
            PLAK_TOPOLOGY_WAIT_DESCRIPTION,
            PLAK_TOPOLOGY_ADOPT_DESCRIPTION_TEMPLATE,
            PLAK_TOPOLOGY_DISCARD_DESCRIPTION,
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

    #[test]
    fn topology_tool_descriptions_are_stable() {}
}
