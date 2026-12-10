use std::collections::BTreeSet;
use std::path::PathBuf;

use super::super::{AttemptRecord, NodePlacement, NodeRecord, SubmitNudgeBudget, UsageRow};
use super::*;
use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};
use crate::orchestration::protocol::{AttemptId, AttemptStatus, TemplateName, WriterMode};

const ROOT: &str = "root";

/// A tree whose epoch caps `review` at two turns and leaves `explore`
/// unbounded, with one child of each template.
fn tree() -> ProductAgentTree {
    let mut input = RosterInput::test_working_set("model");
    let review = TemplateName::parse("review").unwrap();
    input.templates.get_mut(&review).unwrap().max_turns = Some(2);
    let mut tree = ProductAgentTree::bootstrap_root_at(
        "tree".to_owned(),
        ROOT.to_owned(),
        "root".to_owned(),
        PathBuf::from("/work"),
        "model".to_owned(),
        WriterMode::SingleLease,
        NodePlacement {
            runner_id: None,
            workspace: None,
        },
    )
    .unwrap();
    tree.snapshot = OrchestrationSnapshot::freeze(input);
    for (agent, template) in [("c1", "review"), ("c2", "explore")] {
        let attempt_id = AttemptId::new(agent, 1);
        let node = NodeRecord {
            agent_id: agent.to_owned(),
            parent_agent_id: Some(ROOT.to_owned()),
            depth: 1,
            template: Some(TemplateName::parse(template).unwrap()),
            attempt_id: Some(attempt_id.clone()),
            ..tree.nodes[ROOT].clone()
        };
        tree.nodes.insert(agent.to_owned(), node);
        tree.attempts.insert(
            attempt_id.clone(),
            AttemptRecord {
                output_schema_json: String::new(),
                schema_digest: String::new(),
                attempt_id,
                agent_id: agent.to_owned(),
                retry_of: None,
                request_key: None,
                spawn_identity: None,
                started_at: 0,
                ended_at: None,
                blocked: None,
                failure: None,
                usage: UsageRow::default(),
                status: AttemptStatus::Running,
                turn_token: 1,
                turn_id: None,
                applied_terminal_read_seqs: BTreeSet::new(),
                output_json: None,
                submit_harness_nudge: SubmitNudgeBudget::NONE,
                candidate_id: None,
            },
        );
    }
    tree
}

fn spend(tree: &mut ProductAgentTree, agent: &str, turns: u32) {
    let id = tree.nodes[agent].attempt_id.clone().unwrap();
    tree.attempts.get_mut(&id).unwrap().usage.turns = turns;
}

#[test]
fn a_child_attempt_is_spent_at_its_templates_ceiling_and_not_before() {
    let mut tree = tree();
    assert_eq!(tree.attempt_turn_ceiling("c1"), Some(2));
    for (turns, spent) in [(0, false), (1, false), (2, true), (3, true)] {
        spend(&mut tree, "c1", turns);
        assert_eq!(tree.attempt_turns_spent("c1"), spent, "{turns} turns");
    }
}

#[test]
fn the_root_an_unknown_node_and_an_unbounded_template_have_no_ceiling() {
    let mut tree = tree();
    spend(&mut tree, "c2", u32::MAX);
    for agent in [ROOT, "c2", "missing"] {
        assert_eq!(tree.attempt_turn_ceiling(agent), None, "{agent}");
        assert!(!tree.attempt_turns_spent(agent), "{agent}");
    }
}
