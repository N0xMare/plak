use crate::topology::{
    AdoptOutcome, AgentChangesAction, ApplyAgentChangesRequest, AttemptId, AttemptScopedRequest,
    AttemptStatus, CandidateId, Delegation, ListAgentsRequest, MessageAgentRequest,
    MessagePriority, MessagePurpose, NodeStatus, SpawnAgentRequest, SpawnWorkspace,
    StopAgentRequest, StopMode, SubmitResultRequest, TemplateName, Tier, TopologyErrorCode,
    WaitAgentsRequest, WorkspaceMode, WorkspaceStatus, WriterMode,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt::Debug;

fn round_trip<T: Serialize + DeserializeOwned + Debug + PartialEq>(value: &T, wire: Value) {
    let encoded = serde_json::to_value(value).unwrap();
    assert_eq!(encoded, wire, "{value:?}");
    let decoded: T = serde_json::from_value(wire).unwrap();
    assert_eq!(&decoded, value);
}

#[test]
fn every_topology_request_kind_round_trips() {
    round_trip(
        &SpawnAgentRequest {
            template: TemplateName::parse("review").unwrap(),
            description: "reviewer".into(),
            prompt: "review the diff".into(),
            output_schema: Some("{}".into()),
            tier: Some(Tier::ReadOnly),
            workspace: SpawnWorkspace::Inherit,
            machine: Some("build".into()),
            workspace_path: Some("/srv/repo".into()),
            request_key: Some("k1".into()),
        },
        json!({
            "template": "review",
            "description": "reviewer",
            "prompt": "review the diff",
            "output_schema": "{}",
            "tier": "read_only",
            "machine": "build",
            "workspace_path": "/srv/repo",
            "request_key": "k1",
        }),
    );
    round_trip(
        &MessageAgentRequest {
            agent_id: "a1".into(),
            message: "status?".into(),
            purpose: Some(MessagePurpose::Question),
            in_reply_to: None,
            refresh: None,
        },
        json!({"agent_id": "a1", "message": "status?", "purpose": "question"}),
    );
    round_trip(
        &ListAgentsRequest {
            include_closed: Some(true),
            limit: Some(10),
            offset: None,
        },
        json!({"include_closed": true, "limit": 10}),
    );
    round_trip(
        &WaitAgentsRequest {
            agent_ids: Some(vec!["a1".into(), "a2".into()]),
            timeout_ms: Some(1_000),
        },
        json!({"agent_ids": ["a1", "a2"], "timeout_ms": 1000}),
    );
    round_trip(
        &StopAgentRequest {
            agent_id: "a1".into(),
            mode: StopMode::Close,
            discard_workspace: Some(true),
        },
        json!({"agent_id": "a1", "mode": "close", "discard_workspace": true}),
    );
    round_trip(
        &AttemptScopedRequest {
            agent_id: "a1".into(),
            expected_attempt_id: Some(AttemptId::new("a1", 1)),
        },
        json!({"agent_id": "a1", "expected_attempt_id": "a1-a1"}),
    );
    round_trip(
        &SubmitResultRequest {
            output: json!({"ok": true}),
        },
        json!({"ok": true}),
    );
    round_trip(
        &ApplyAgentChangesRequest {
            agent_id: "a1".into(),
            action: AgentChangesAction::Discard,
            expected_target: None,
        },
        json!({"agent_id": "a1", "action": "discard"}),
    );
    round_trip(
        &ApplyAgentChangesRequest {
            agent_id: "a1".into(),
            action: AgentChangesAction::Adopt,
            expected_target: Some("c0ffee:7ree".into()),
        },
        json!({"agent_id": "a1", "action": "adopt", "expected_target": "c0ffee:7ree"}),
    );
}

/// An object schema and its JSON text both admit; an empty string is the
/// freeform child; `execute` reads back as `read_only`.
#[test]
fn spawn_accepts_schema_objects_and_reads_retired_execute_as_read_only() {
    let object: SpawnAgentRequest = serde_json::from_value(
        json!({"template": "review", "prompt": "p", "output_schema": {"type": "object"}, "tier": "execute"}),
    )
    .unwrap();
    assert_eq!(
        object.output_schema.as_deref(),
        Some(r#"{"type":"object"}"#)
    );
    assert_eq!(object.tier, Some(Tier::ReadOnly));
    let freeform: SpawnAgentRequest =
        serde_json::from_value(json!({"template": "review", "prompt": "p", "output_schema": ""}))
            .unwrap();
    assert_eq!(freeform.output_schema, None);
    assert_eq!(freeform.tier, None);
    assert!(
        serde_json::from_value::<SpawnAgentRequest>(
            json!({"template": "review", "prompt": "p", "output_schema": 3})
        )
        .is_err()
    );
    assert_eq!(StopMode::default(), StopMode::Interrupt);
}

#[test]
fn adopt_outcome_round_trips_without_its_empty_file_list() {
    round_trip(
        &AdoptOutcome {
            reverted: false,
            candidate_id: CandidateId::from_persisted("c1".to_owned()),
            target_before: "deadbeef".into(),
            target_after: "cafebabe".into(),
            files_changed: 3,
            files: Vec::new(),
            files_truncated: false,
        },
        json!({
            "candidate_id": "c1",
            "target_before": "deadbeef",
            "target_after": "cafebabe",
            "files_changed": 3,
        }),
    );
}

#[test]
fn every_row_vocabulary_round_trips() {
    for (value, wire) in [(Tier::ReadOnly, "read_only"), (Tier::Mutate, "mutate")] {
        round_trip(&value, Value::from(wire));
        assert_eq!(value.as_str(), wire);
        assert_eq!(Tier::parse(wire), Ok(value));
    }
    for (value, wire) in [
        (Delegation::Explicit, "explicit"),
        (Delegation::Proactive, "proactive"),
    ] {
        round_trip(&value, Value::from(wire));
        assert_eq!(Delegation::parse(wire), Ok(value));
    }
    for (value, wire) in [
        (NodeStatus::Pending, "pending"),
        (NodeStatus::Running, "running"),
        (NodeStatus::Paused, "paused"),
        (NodeStatus::Sealing, "sealing"),
        (NodeStatus::Completed, "completed"),
        (NodeStatus::Interrupted, "interrupted"),
        (NodeStatus::Failed, "failed"),
        (NodeStatus::Closed, "closed"),
        (NodeStatus::RecoveryRequired, "recovery_required"),
    ] {
        round_trip(&value, Value::from(wire));
    }
    for (value, wire) in [
        (AttemptStatus::Running, "running"),
        (AttemptStatus::Submitted, "submitted"),
        (AttemptStatus::Completed, "completed"),
        (
            AttemptStatus::CompletedWithoutSubmission,
            "completed_without_submission",
        ),
        (AttemptStatus::Failed, "failed"),
        (AttemptStatus::Cancelled, "cancelled"),
        (AttemptStatus::RecoveryRequired, "recovery_required"),
        (AttemptStatus::Closed, "closed"),
        (AttemptStatus::Blocked, "blocked"),
        (AttemptStatus::Adopted, "adopted"),
    ] {
        round_trip(&value, Value::from(wire));
    }
    for (value, wire) in [
        (WorkspaceStatus::Active, "active"),
        (WorkspaceStatus::Adopting, "adopting"),
        (WorkspaceStatus::Discarding, "discarding"),
        (WorkspaceStatus::CleanRemoved, "clean_removed"),
        (WorkspaceStatus::Adopted, "adopted"),
        (WorkspaceStatus::Discarded, "discarded"),
    ] {
        round_trip(&value, Value::from(wire));
    }
    round_trip(&WriterMode::SingleLease, Value::from("single_lease"));
    assert_eq!(
        WriterMode::parse("single_lease"),
        Ok(WriterMode::SingleLease)
    );
    for (value, wire) in [
        (WorkspaceMode::Inherit, "inherit"),
        (WorkspaceMode::Snapshot, "snapshot"),
        (WorkspaceMode::Fork, "fork"),
    ] {
        round_trip(&value, Value::from(wire));
        assert_eq!(value.as_str(), wire);
    }
    for (value, wire) in [
        (MessagePurpose::Coordinate, "coordinate"),
        (MessagePurpose::Finding, "finding"),
        (MessagePurpose::Question, "question"),
        (MessagePurpose::Reply, "reply"),
        (MessagePurpose::Followup, "followup"),
        (MessagePurpose::Result, "result"),
    ] {
        round_trip(&value, Value::from(wire));
    }
    for (value, wire) in [
        (MessagePriority::Deferred, "deferred"),
        (MessagePriority::Urgent, "urgent"),
    ] {
        round_trip(&value, Value::from(wire));
    }
    round_trip(&AttemptId::new("agent-1", 3), Value::from("agent-1-a3"));
    round_trip(
        &TemplateName::parse("review").unwrap(),
        Value::from("review"),
    );
}

#[test]
fn every_error_code_has_a_distinct_snake_case_wire_form() {
    let codes = [
        TopologyErrorCode::UnknownField,
        TopologyErrorCode::SchemaMismatch,
        TopologyErrorCode::BoundExceeded,
        TopologyErrorCode::GrantDenied,
        TopologyErrorCode::SelfSend,
        TopologyErrorCode::RecipientClosed,
        TopologyErrorCode::RecipientAttemptTerminal,
        TopologyErrorCode::RecipientRecoveryRequired,
        TopologyErrorCode::ReplyInvalid,
        TopologyErrorCode::MailboxFull,
        TopologyErrorCode::SpawnBudget,
        TopologyErrorCode::Capacity,
        TopologyErrorCode::StorageLow,
        TopologyErrorCode::RequestKeyConflict,
        TopologyErrorCode::DepthExhausted,
        TopologyErrorCode::TemplateNotSpawnable,
        TopologyErrorCode::TemplateUnknown,
        TopologyErrorCode::MintUnavailable,
        TopologyErrorCode::MintHookFailed,
        TopologyErrorCode::InputNotSealed,
        TopologyErrorCode::WorkspaceIdentityMismatch,
        TopologyErrorCode::WorkspaceRecoveryRequired,
        TopologyErrorCode::WorkspaceNotOwned,
        TopologyErrorCode::WorkspaceReferenced,
        TopologyErrorCode::ModelNotAdmitted,
        TopologyErrorCode::SubmitRootForbidden,
        TopologyErrorCode::SubmitDuplicateConflict,
        TopologyErrorCode::LiveWork,
        TopologyErrorCode::TreeRestoredPaused,
        TopologyErrorCode::OperationRecoveryRequired,
        TopologyErrorCode::CandidateUnknown,
        TopologyErrorCode::NotSealed,
        TopologyErrorCode::NotAuthorized,
        TopologyErrorCode::EvidenceMismatch,
        TopologyErrorCode::TargetChanged,
        TopologyErrorCode::MergeConflict,
        TopologyErrorCode::AdoptNotApplicable,
        TopologyErrorCode::DiscardNotApplicable,
        TopologyErrorCode::FollowupNotIdle,
        TopologyErrorCode::FollowupClosed,
        TopologyErrorCode::FollowupBindingChanged,
        TopologyErrorCode::FollowupRecoveryRequired,
        TopologyErrorCode::FollowupWorkspaceGone,
        TopologyErrorCode::QuotaBlocked,
        TopologyErrorCode::AttemptMismatch,
        TopologyErrorCode::NoPendingChildren,
        TopologyErrorCode::WaitCallerSettled,
        TopologyErrorCode::RecoveryLeaseHeld,
        TopologyErrorCode::RecoveryOwnerLive,
        TopologyErrorCode::RecoveryStorageUnavailable,
        TopologyErrorCode::RecoveryEffectEvidenceRefused,
        TopologyErrorCode::RecoveryVcsAmbiguous,
        TopologyErrorCode::RecoverySessionUnavailable,
        TopologyErrorCode::RunnerMismatch,
        TopologyErrorCode::CrossRunnerCopyUnavailable,
        TopologyErrorCode::RunnerNotConfigured,
        TopologyErrorCode::RunnerUnreachable,
    ];
    let mut seen = std::collections::BTreeSet::new();
    for code in codes {
        let wire = serde_json::to_value(code).unwrap();
        let text = wire.as_str().unwrap().to_owned();
        assert!(
            text.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{text}"
        );
        assert!(seen.insert(text), "{code:?} duplicates a wire form");
        let decoded: TopologyErrorCode = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, code);
    }
    assert_eq!(seen.len(), codes.len());
}
