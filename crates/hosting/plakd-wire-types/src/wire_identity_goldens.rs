//! Identity goldens for the topology payloads and closed vocabularies.
//!
//! `round_trip_tests` proves each type matches a `json!` literal; this module
//! pins the *bytes* a client actually reads, including the exact absence of
//! every `skip_serializing_if` field. A changed line here is a wire change,
//! never a refactor.
//!
//! Re-pin deliberately with
//! `PLAK_PRINT_WIRE_PINS=1 cargo test -p plakd-wire-types wire_identity -- --nocapture`.

use serde::Serialize;

use crate::topology::{
    AdoptOutcome, AgentChangesAction, ApplyAgentChangesRequest, AttemptId, AttemptScopedRequest,
    CandidateId, Delegation, INVOKE_TOOL_NAMES, ListAgentsRequest, MessageAgentRequest,
    MessagePriority, MessagePurpose, SpawnAgentRequest, SpawnWorkspace, StopAgentRequest, StopMode,
    SubmitResultRequest, TemplateName, Tier, TopologyErrorCode, WaitAgentsRequest,
};

/// identity golden: a change here is a wire/durable-format change and needs the
/// maintainers' decision.
///
/// The exact serialization of one value of every topology command payload and
/// receipt. These types move crate under the re-layering program; the bytes
/// must not.
const TOPOLOGY_PAYLOAD_PINS: &[(&str, &str)] = &[
    (
        "spawn_agent/full",
        r#"{"template":"review","description":"reviewer","prompt":"review the diff","output_schema":"{}","tier":"read_only","workspace":"fork","machine":"worker-1","workspace_path":"/work/repo","request_key":"k1"}"#,
    ),
    (
        "spawn_agent/minimal",
        r#"{"template":"review","description":"","prompt":"review the diff"}"#,
    ),
    (
        "message_agent/full",
        r#"{"agent_id":"a2","message":"follow up","purpose":"reply","in_reply_to":"m1","refresh":false}"#,
    ),
    (
        "message_agent/minimal",
        r#"{"agent_id":"a2","message":"follow up"}"#,
    ),
    (
        "list_agents/full",
        r#"{"include_closed":true,"limit":50,"offset":20}"#,
    ),
    ("list_agents/minimal", "{}"),
    (
        "wait_agents/full",
        r#"{"agent_ids":["a2"],"timeout_ms":1000}"#,
    ),
    ("wait_agents/minimal", r#"{"timeout_ms":null}"#),
    (
        "stop_agent/full",
        r#"{"agent_id":"a2","mode":"close","discard_workspace":true}"#,
    ),
    (
        "stop_agent/minimal",
        r#"{"agent_id":"a2","mode":"interrupt"}"#,
    ),
    (
        "attempt_scoped/full",
        r#"{"agent_id":"a2","expected_attempt_id":"a2-a1"}"#,
    ),
    ("attempt_scoped/minimal", r#"{"agent_id":"a2"}"#),
    (
        "apply_agent_changes/adopt",
        r#"{"agent_id":"a2","action":"adopt"}"#,
    ),
    (
        "apply_agent_changes/discard",
        r#"{"agent_id":"a2","action":"discard"}"#,
    ),
    ("submit_result", r#"{"ok":true}"#),
    (
        "adopt_outcome",
        r#"{"candidate_id":"cand-a2-1","target_before":"0000000000000000000000000000000000000000","target_after":"1111111111111111111111111111111111111111","files_changed":3}"#,
    ),
];

/// identity golden: a change here is a wire/durable-format change and needs the
/// maintainers' decision.
///
/// The closed refusal vocabulary and the closed enum spellings a client
/// branches on. Adding a variant is additive; changing one of these strings is
/// a new major.
const CLOSED_VOCABULARY_PINS: &[(&str, &str)] = &[
    (
        "invoke_tool_names",
        "spawn_agent,message_agent,wait_agents,list_agents,stop_agent,recover_agent,apply_agent_changes,submit_result",
    ),
    ("tier", "read_only,mutate"),
    ("delegation", "explicit,proactive"),
    (
        "message_purpose",
        "coordinate,finding,question,reply,followup,result",
    ),
    ("message_priority", "deferred,urgent"),
    (
        "topology_error_codes",
        "unknown_field,schema_mismatch,bound_exceeded,grant_denied,self_send,recipient_closed,recipient_attempt_terminal,recipient_recovery_required,reply_invalid,mailbox_full,spawn_budget,capacity,storage_low,request_key_conflict,depth_exhausted,template_not_spawnable,template_unknown,mint_unavailable,mint_hook_failed,input_not_sealed,workspace_identity_mismatch,workspace_recovery_required,workspace_not_owned,workspace_referenced,model_not_admitted,submit_root_forbidden,submit_duplicate_conflict,live_work,tree_restored_paused,operation_recovery_required,candidate_unknown,not_sealed,not_authorized,evidence_mismatch,target_changed,merge_conflict,adopt_not_applicable,discard_not_applicable,followup_not_idle,followup_closed,followup_binding_changed,followup_recovery_required,followup_workspace_gone,quota_blocked,attempt_mismatch,no_pending_children,wait_caller_settled,recovery_lease_held,recovery_owner_live,recovery_storage_unavailable,recovery_effect_evidence_refused,recovery_vcs_ambiguous,recovery_session_unavailable,runner_mismatch,runner_not_configured,runner_unreachable,cross_runner_copy_unavailable",
    ),
];

fn print_pins_requested() -> bool {
    std::env::var("PLAK_PRINT_WIRE_PINS").is_ok_and(|value| value == "1")
}

fn check(
    failures: &mut Vec<String>,
    rows: &mut Vec<String>,
    pins: &[(&str, &str)],
    case: &str,
    actual: &str,
) {
    rows.push(format!("    (\"{case}\", r#\"{actual}\"#),"));
    match pins.iter().find(|(name, _)| *name == case) {
        None => failures.push(format!("{case}: case has no pinned line")),
        Some((_, pinned)) if *pinned == actual => {}
        Some((_, pinned)) => failures.push(format!(
            "{case}: wire bytes changed\n  pinned {pinned}\n  actual {actual}"
        )),
    }
}

fn report(kind: &str, table: &str, rows: &[String], failures: &[String]) {
    if print_pins_requested() {
        println!("{table}:\n{}", rows.join("\n"));
    }
    assert!(
        failures.is_empty(),
        "{kind} drift; a change here is a wire/durable-format change and needs the maintainers' decision (re-pin with PLAK_PRINT_WIRE_PINS=1 cargo test -p plakd-wire-types wire_identity -- --nocapture):\n\n{}",
        failures.join("\n\n")
    );
}

fn encoded<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("topology payload is serializable")
}

fn template(name: &str) -> TemplateName {
    TemplateName::parse(name).expect("literal template name")
}

/// identity golden: a change here is a wire/durable-format change and needs the
/// maintainers' decision.
#[test]
fn wire_identity_topology_payloads_are_pinned() {
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    let cases: Vec<(&str, String)> = vec![
        (
            "spawn_agent/full",
            encoded(&SpawnAgentRequest {
                template: template("review"),
                description: "reviewer".into(),
                prompt: "review the diff".into(),
                output_schema: Some("{}".into()),
                tier: Some(Tier::ReadOnly),
                workspace: SpawnWorkspace::Fork,
                machine: Some("worker-1".into()),
                workspace_path: Some("/work/repo".into()),
                request_key: Some("k1".into()),
            }),
        ),
        (
            "spawn_agent/minimal",
            encoded(&SpawnAgentRequest {
                template: template("review"),
                description: String::new(),
                prompt: "review the diff".into(),
                output_schema: None,
                tier: None,
                workspace: SpawnWorkspace::Inherit,
                machine: None,
                workspace_path: None,
                request_key: None,
            }),
        ),
        (
            "message_agent/full",
            encoded(&MessageAgentRequest {
                agent_id: "a2".into(),
                message: "follow up".into(),
                purpose: Some(MessagePurpose::Reply),
                in_reply_to: Some("m1".into()),
                refresh: Some(false),
            }),
        ),
        (
            "message_agent/minimal",
            encoded(&MessageAgentRequest {
                agent_id: "a2".into(),
                message: "follow up".into(),
                purpose: None,
                in_reply_to: None,
                refresh: None,
            }),
        ),
        (
            "list_agents/full",
            encoded(&ListAgentsRequest {
                include_closed: Some(true),
                limit: Some(50),
                offset: Some(20),
            }),
        ),
        (
            "list_agents/minimal",
            encoded(&ListAgentsRequest::default()),
        ),
        (
            "wait_agents/full",
            encoded(&WaitAgentsRequest {
                agent_ids: Some(vec!["a2".into()]),
                timeout_ms: Some(1_000),
            }),
        ),
        (
            "wait_agents/minimal",
            encoded(&WaitAgentsRequest {
                agent_ids: None,
                timeout_ms: None,
            }),
        ),
        (
            "stop_agent/full",
            encoded(&StopAgentRequest {
                agent_id: "a2".into(),
                mode: StopMode::Close,
                discard_workspace: Some(true),
            }),
        ),
        (
            "stop_agent/minimal",
            encoded(&StopAgentRequest {
                agent_id: "a2".into(),
                mode: StopMode::Interrupt,
                discard_workspace: None,
            }),
        ),
        (
            "attempt_scoped/full",
            encoded(&AttemptScopedRequest {
                agent_id: "a2".into(),
                expected_attempt_id: Some(AttemptId::new("a2", 1)),
            }),
        ),
        (
            "attempt_scoped/minimal",
            encoded(&AttemptScopedRequest {
                agent_id: "a2".into(),
                expected_attempt_id: None,
            }),
        ),
        (
            "apply_agent_changes/adopt",
            encoded(&ApplyAgentChangesRequest {
                agent_id: "a2".into(),
                action: AgentChangesAction::Adopt,
                expected_target: None,
            }),
        ),
        (
            "apply_agent_changes/discard",
            encoded(&ApplyAgentChangesRequest {
                agent_id: "a2".into(),
                action: AgentChangesAction::Discard,
                expected_target: None,
            }),
        ),
        (
            "submit_result",
            encoded(&SubmitResultRequest {
                output: serde_json::json!({"ok": true}),
            }),
        ),
        (
            "adopt_outcome",
            encoded(&AdoptOutcome {
                reverted: false,
                candidate_id: CandidateId::from_persisted("cand-a2-1".to_owned()),
                target_before: "0".repeat(40),
                target_after: "1".repeat(40),
                files_changed: 3,
                files: Vec::new(),
                files_truncated: false,
            }),
        ),
    ];
    for (case, actual) in &cases {
        check(
            &mut failures,
            &mut rows,
            TOPOLOGY_PAYLOAD_PINS,
            case,
            actual,
        );
    }

    report(
        "topology payload",
        "TOPOLOGY_PAYLOAD_PINS",
        &rows,
        &failures,
    );
}

fn joined<T: Serialize>(values: &[T]) -> String {
    values
        .iter()
        .map(|value| {
            serde_json::to_value(value)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .expect("closed vocabulary member serializes as a string")
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// identity golden: a change here is a wire/durable-format change and needs the
/// maintainers' decision.
#[test]
fn wire_identity_closed_vocabularies_are_pinned() {
    let mut rows = Vec::new();
    let mut failures = Vec::new();

    check(
        &mut failures,
        &mut rows,
        CLOSED_VOCABULARY_PINS,
        "invoke_tool_names",
        &INVOKE_TOOL_NAMES.join(","),
    );
    check(
        &mut failures,
        &mut rows,
        CLOSED_VOCABULARY_PINS,
        "tier",
        &joined(&[Tier::ReadOnly, Tier::Mutate]),
    );
    check(
        &mut failures,
        &mut rows,
        CLOSED_VOCABULARY_PINS,
        "delegation",
        &joined(&[Delegation::Explicit, Delegation::Proactive]),
    );
    check(
        &mut failures,
        &mut rows,
        CLOSED_VOCABULARY_PINS,
        "message_purpose",
        &joined(&[
            MessagePurpose::Coordinate,
            MessagePurpose::Finding,
            MessagePurpose::Question,
            MessagePurpose::Reply,
            MessagePurpose::Followup,
            MessagePurpose::Result,
        ]),
    );
    check(
        &mut failures,
        &mut rows,
        CLOSED_VOCABULARY_PINS,
        "message_priority",
        &joined(&[MessagePriority::Deferred, MessagePriority::Urgent]),
    );

    // The refusal vocabulary is a closed set whose `snake_case` spellings a
    // client branches on; every variant is listed so adding one is deliberate.
    check(
        &mut failures,
        &mut rows,
        CLOSED_VOCABULARY_PINS,
        "topology_error_codes",
        &joined(&[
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
            TopologyErrorCode::RunnerNotConfigured,
            TopologyErrorCode::RunnerUnreachable,
            TopologyErrorCode::CrossRunnerCopyUnavailable,
        ]),
    );

    report(
        "closed vocabulary",
        "CLOSED_VOCABULARY_PINS",
        &rows,
        &failures,
    );
}

/// A receipt from a build that did not list changed files still decodes.
/// `files` and `files_truncated` stay at their defaults.
#[test]
fn adopt_outcome_golden_without_files_decodes() {
    let golden = TOPOLOGY_PAYLOAD_PINS
        .iter()
        .find(|(name, _)| *name == "adopt_outcome")
        .map(|(_, bytes)| *bytes)
        .expect("adopt_outcome pin");
    let decoded: AdoptOutcome = serde_json::from_str(golden).unwrap();
    assert_eq!(decoded.files, Vec::<String>::new());
    assert!(!decoded.files_truncated);
    assert_eq!(decoded.files_changed, 3);
    let again = serde_json::to_string(&decoded).unwrap();
    assert_eq!(again, golden);
}
