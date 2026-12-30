use super::{NodeView, TreeView};
use crate::topology::{
    AttemptStatus, CandidateId, NodeDisposition, NodeStatus, Tier, TreeAdmissionState,
    WorkspaceMode, WorkspaceStatus,
};
use crate::views::ResultState;
use crate::views::navigator::{AttemptUsage, BlockedObservation};

#[test]
fn every_node_carries_its_own_required_runner_identity() {
    let mut tree = view();
    tree.nodes[1].runner = crate::wire::RunnerLabel {
        name: "machine".into(),
        runner_id: "pinned-id".into(),
    };
    let mut value = serde_json::to_value(&tree).unwrap();
    assert_eq!(
        value["nodes"][0]["runner"],
        serde_json::json!({"name":"local","runner_id":"local"})
    );
    assert_eq!(
        value["nodes"][1]["runner"],
        serde_json::json!({"name":"machine","runner_id":"pinned-id"})
    );
    assert_eq!(
        serde_json::from_value::<TreeView>(value.clone()).unwrap(),
        tree
    );
    value["nodes"][1].as_object_mut().unwrap().remove("runner");
    assert!(serde_json::from_value::<TreeView>(value).is_err());
}

/// Every field the JSONL `tree` frame reads, set to a value that would show
/// a wrong spelling: a non-default status, a non-default tier, a workspace
/// row mid-adopt, and a quota refusal with a reset stamp.
fn view() -> TreeView {
    TreeView {
        tree_id: "tree-view".to_owned(),
        revision: 7,
        state: TreeAdmissionState::RestoredPaused,
        solicited: true,
        nodes: vec![
            NodeView {
                runner: crate::wire::RunnerLabel::local(),
                agent_id: "root".to_owned(),
                parent_agent_id: None,
                depth: 0,
                status: NodeStatus::Running,
                attempt_status: None,
                attempt_seq: None,
                attempt_id: None,
                attempts: Vec::new(),
                tier: Some(Tier::Mutate),
                description: "the root".to_owned(),
                prompt: "do the thing".to_owned(),
                workspace_path: "/w".to_owned(),
                workspace_mode: WorkspaceMode::Inherit,
                workspace_status: Some(WorkspaceStatus::Active),
                candidate_id: None,
                result: None,
                blocked: None,
                usage: None,
                active_turn: true,
                live_progress: None,
                unread_mail: 0,
                has_session: true,
                template: None,
                model_account: "codex".to_owned(),
                model_tuple: "gpt".to_owned(),
                model_effort: None,
                turns: Some(1),
                started_at_unix: None,
                ended_at_unix: None,
                fault: None,
                waiting_on: None,
                recovery_abandoned: false,
                dormancy: super::NodeDormancy::default(),
                interrupt_cause: None,
                continuation: None,
            },
            NodeView {
                runner: crate::wire::RunnerLabel::local(),
                agent_id: "c1".to_owned(),
                parent_agent_id: Some("root".to_owned()),
                depth: 1,
                status: NodeStatus::RecoveryRequired,
                attempt_status: Some(AttemptStatus::CompletedWithoutSubmission),
                attempt_seq: Some(2),
                attempt_id: Some("c1-a2".to_owned()),
                attempts: vec![1, 2],
                tier: Some(Tier::ReadOnly),
                description: "the child".to_owned(),
                prompt: "read the thing".to_owned(),
                workspace_path: "/w/.plak/worktrees/c1".to_owned(),
                workspace_mode: WorkspaceMode::Fork,
                workspace_status: Some(WorkspaceStatus::Adopting),
                candidate_id: Some(CandidateId::from_persisted("cand-c1-a2".to_owned())),
                result: Some(ResultState::Conflicts),
                blocked: Some(BlockedObservation {
                    quota: "weekly".to_owned(),
                    account: "codex".to_owned(),
                    resets_at_unix: Some(1_700_000_000),
                }),
                usage: Some(AttemptUsage {
                    elapsed_ms: 12,
                    turns: 3,
                    tool_calls: 4,
                    input_tokens: 5,
                    output_tokens: 6,
                    compaction: None,
                }),
                active_turn: false,
                live_progress: None,
                unread_mail: 2,
                has_session: false,
                template: Some("review".to_owned()),
                model_account: "grok".to_owned(),
                model_tuple: "grok-4.6".to_owned(),
                model_effort: Some("high".to_owned()),
                turns: Some(3),
                started_at_unix: Some(1_699_999_999),
                ended_at_unix: Some(1_700_000_011),
                fault: Some("bind failed".to_owned()),
                waiting_on: None,
                recovery_abandoned: false,
                dormancy: super::NodeDormancy::default(),
                interrupt_cause: None,
                continuation: None,
            },
        ],
    }
}

/// The two facts the view derives rather than stores.
/// the view's disposition is the tree's own, not a second
/// reading of the same status.
#[test]
fn the_view_reports_the_status_disposition() {
    let view = view();
    assert_eq!(view.nodes[0].disposition(), NodeDisposition::Live);
    assert_eq!(view.nodes[1].disposition(), NodeDisposition::Dead);
    for node in &view.nodes {
        assert_eq!(node.disposition(), node.status.disposition());
        assert_eq!(node.finished(), node.status.is_finished());
    }
}

#[test]
fn the_view_derives_its_paused_and_finished_facts_from_its_enums() {
    let view = view();
    assert!(view.restored_paused(), "the state says so");
    assert!(view.nodes[1].finished(), "recovery_required is finished");
    assert!(!view.nodes[0].finished(), "a running root is not finished");
}
