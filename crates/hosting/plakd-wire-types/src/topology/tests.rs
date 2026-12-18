use super::*;

#[test]
fn process_task_ids_are_numbers_with_an_optional_p() {
    for (id, process) in [
        ("p1", true),
        ("7", true),
        ("p0", false),
        ("0", false),
        ("c1", false),
    ] {
        assert_eq!(is_process_task_id(id), process, "{id}");
    }
}

#[test]
fn spawn_request_parses_template_and_tier_and_refuses_removed_fields() {
    let parsed = serde_json::from_str::<SpawnAgentRequest>(
        r#"{"template":"smol","description":"r","prompt":"t","output_schema":"{}","tier":"read_only"}"#,
    )
    .unwrap();
    assert_eq!(parsed.template.as_str(), "smol");
    assert_eq!(parsed.tier, Some(Tier::ReadOnly));
    assert_eq!(parsed.validate(), Ok(()));
    let retired = r#"{"template":"smol","prompt":"t","tier":"execute"}"#;
    let error = serde_json::from_str::<SpawnAgentRequest>(retired).unwrap_err();
    assert!(
        error.to_string().contains("unknown variant `execute`"),
        "{error}"
    );
    for removed in [
        "class",
        "workspace_mode",
        "workspace_from",
        "workspace_id",
        "write_effect",
        "output_schema_json",
        "runner",
        "inputs",
    ] {
        let request =
            format!(r#"{{"template":"smol","prompt":"t","tier":"mutate","{removed}":"x"}}"#);
        let error = serde_json::from_str::<SpawnAgentRequest>(&request).unwrap_err();
        assert!(error.to_string().contains(removed), "{removed}");
    }
    for rejected in ["Smol", "1smol", "-smol", "sm_ol", "roster", "agent", ""] {
        let request = format!(r#"{{"template":"{rejected}","prompt":"t"}}"#);
        let error = serde_json::from_str::<SpawnAgentRequest>(&request).unwrap_err();
        assert!(
            error.to_string().contains("template name"),
            "{rejected}: {error}"
        );
    }
}

#[test]
fn tier_and_schema_are_optional_and_tier_clips_to_the_ceiling() {
    let request: SpawnAgentRequest =
        serde_json::from_str(r#"{"template":"smol","prompt":"t"}"#).unwrap();
    assert_eq!(request.tier, None);
    assert_eq!(request.output_schema, None);
    assert_eq!(request.description, "");
    assert_eq!(Tier::Mutate.clipped_to(Tier::ReadOnly), Tier::ReadOnly);
    assert_eq!(Tier::ReadOnly.clipped_to(Tier::Mutate), Tier::ReadOnly);
    assert!(!Tier::ReadOnly.allows_file_writes());
    assert!(Tier::Mutate.allows_file_writes());
    assert!(Tier::parse("execute").is_err());
    assert_eq!(SpawnWorkspace::default(), SpawnWorkspace::Inherit);
}

/// `machine` must be a runner name and `workspace_path` an absolute path;
/// `local` is the caller's own runner.
#[test]
fn spawn_validates_machine_and_workspace_path_shapes() {
    let mut request = SpawnAgentRequest::test_review();
    request.machine = Some("worker-1".into());
    request.workspace_path = Some("/srv/repo".into());
    assert_eq!(request.validate(), Ok(()));
    assert_eq!(request.named_machine(), Some("worker-1"));
    request.machine = Some("local".into());
    assert_eq!(request.named_machine(), None);
    request.machine = Some("Bad Name".into());
    assert_eq!(
        request.validate(),
        Err(TopologyErrorCode::RunnerNotConfigured)
    );
    request.machine = Some("mac".into());
    for path in ["relative/repo", "", "/a\0b"] {
        request.workspace_path = Some(path.into());
        assert_eq!(
            request.validate(),
            Err(TopologyErrorCode::SchemaMismatch),
            "{path:?}"
        );
    }
    request.workspace_path = None;
    request.prompt.clear();
    assert_eq!(request.validate(), Err(TopologyErrorCode::SchemaMismatch));
}

#[test]
fn error_codes_serialize_snake_case() {
    for (code, wire) in [
        (TopologyErrorCode::TemplateUnknown, "template_unknown"),
        (
            TopologyErrorCode::TemplateNotSpawnable,
            "template_not_spawnable",
        ),
        (TopologyErrorCode::InputNotSealed, "input_not_sealed"),
        (TopologyErrorCode::NotSealed, "not_sealed"),
        (TopologyErrorCode::TargetChanged, "target_changed"),
        (TopologyErrorCode::MergeConflict, "merge_conflict"),
        (TopologyErrorCode::FollowupNotIdle, "followup_not_idle"),
        (TopologyErrorCode::FollowupClosed, "followup_closed"),
        (
            TopologyErrorCode::FollowupBindingChanged,
            "followup_binding_changed",
        ),
        (
            TopologyErrorCode::FollowupRecoveryRequired,
            "followup_recovery_required",
        ),
        (
            TopologyErrorCode::FollowupWorkspaceGone,
            "followup_workspace_gone",
        ),
        (TopologyErrorCode::MintUnavailable, "mint_unavailable"),
        (
            TopologyErrorCode::WorkspaceRecoveryRequired,
            "workspace_recovery_required",
        ),
        (TopologyErrorCode::Capacity, "capacity"),
        (TopologyErrorCode::StorageLow, "storage_low"),
        (TopologyErrorCode::DepthExhausted, "depth_exhausted"),
        (TopologyErrorCode::AttemptMismatch, "attempt_mismatch"),
        (TopologyErrorCode::NoPendingChildren, "no_pending_children"),
        (TopologyErrorCode::RecoveryLeaseHeld, "recovery_lease_held"),
        (
            TopologyErrorCode::RecoveryVcsAmbiguous,
            "recovery_vcs_ambiguous",
        ),
        (
            TopologyErrorCode::WorkspaceReferenced,
            "workspace_referenced",
        ),
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), serde_json::json!(wire));
    }
    assert!(serde_json::from_str::<TopologyErrorCode>("\"lease_saturated\"").is_err());
    assert!(serde_json::from_str::<TopologyErrorCode>("\"class_not_pinned\"").is_err());
    assert!(serde_json::from_str::<TopologyErrorCode>("\"merge_not_owner\"").is_err());
}

#[test]
fn account_model_effort_on_spawn_wire_reject() {
    let err = serde_json::from_str::<SpawnAgentRequest>(
        r#"{"template":"review","description":"r","prompt":"t","tier":"read_only","account":"grok"}"#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("account"));
}

fn message(purpose: Option<MessagePurpose>, in_reply_to: Option<&str>) -> MessageAgentRequest {
    MessageAgentRequest {
        agent_id: "c1".into(),
        message: "hi".into(),
        purpose,
        in_reply_to: in_reply_to.map(str::to_owned),
        refresh: None,
    }
}

/// A model never names a re-task or a result: the host infers the first
/// and authors the second. Retired delivery knobs do not parse.
#[test]
fn message_agent_refuses_host_purposes_and_retired_fields() {
    for retired in [
        "priority",
        "output_schema_json",
        "acknowledge_recovery",
        "expected_attempt_id",
    ] {
        let request = format!(r#"{{"agent_id":"c1","message":"hi","{retired}":"x"}}"#);
        let error = serde_json::from_str::<MessageAgentRequest>(&request).unwrap_err();
        assert!(error.to_string().contains(retired), "{retired}");
    }
    assert!(
        serde_json::from_str::<MessageAgentRequest>(
            r#"{"agent_id":"c1","message":"hi","purpose":"delegate"}"#
        )
        .is_err()
    );
    assert_eq!(message(None, None).validate("root"), Ok(()));
    for purpose in [MessagePurpose::Followup, MessagePurpose::Result] {
        assert_eq!(
            message(Some(purpose), None).validate("root"),
            Err(TopologyErrorCode::SchemaMismatch),
            "{purpose:?}"
        );
    }
    assert_eq!(
        message(None, None).validate("c1"),
        Err(TopologyErrorCode::SelfSend)
    );
    let mut empty = message(None, None);
    empty.message.clear();
    assert_eq!(
        empty.validate("root"),
        Err(TopologyErrorCode::BoundExceeded)
    );
}

#[test]
fn reply_requires_in_reply_to_and_only_reply_carries_one() {
    assert_eq!(
        message(Some(MessagePurpose::Reply), None).validate("root"),
        Err(TopologyErrorCode::ReplyInvalid)
    );
    assert_eq!(
        message(Some(MessagePurpose::Reply), Some("m1")).validate("root"),
        Ok(())
    );
    assert_eq!(
        message(Some(MessagePurpose::Question), Some("m1")).validate("root"),
        Err(TopologyErrorCode::ReplyInvalid)
    );
    assert_eq!(message(None, Some("")).validate("root"), Ok(()));
}

#[test]
fn list_agents_pages_default_to_twenty_and_clamp_to_the_ceiling() {
    let request: ListAgentsRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(request.page_limit(), DEFAULT_LIST_AGENTS_LIMIT as usize);
    for (limit, expected) in [(0, 1), (7, 7), (10_000, MAX_LIST_AGENTS_LIMIT as usize)] {
        let request = ListAgentsRequest {
            limit: Some(limit),
            ..ListAgentsRequest::default()
        };
        assert_eq!(request.page_limit(), expected, "{limit}");
    }
    for retired in ["include_self", "include_completed", "include_read"] {
        let error = serde_json::from_str::<ListAgentsRequest>(&format!(r#"{{"{retired}":true}}"#))
            .unwrap_err();
        assert!(error.to_string().contains(retired), "{retired}");
    }
}

#[test]
fn stop_agent_defaults_to_interrupt_and_apply_names_its_action() {
    let stop: StopAgentRequest = serde_json::from_str(r#"{"agent_id":"c1"}"#).unwrap();
    assert_eq!(stop.mode, StopMode::Interrupt);
    assert_eq!(stop.discard_workspace, None);
    assert!(
        serde_json::from_str::<StopAgentRequest>(r#"{"agent_id":"c1","mode":"kill"}"#).is_err()
    );
    assert!(serde_json::from_str::<ApplyAgentChangesRequest>(r#"{"agent_id":"c1"}"#).is_err());
    let apply: ApplyAgentChangesRequest =
        serde_json::from_str(r#"{"agent_id":"c1","action":"adopt"}"#).unwrap();
    assert_eq!(apply.action, AgentChangesAction::Adopt);
}

#[test]
fn spawn_wires_parent_peer_to_child_and_adopt_follows_may_adopt() {
    let mut parent = TopologyGrant {
        may_spawn: true,
        may_adopt: true,
        max_depth: 1,
        ..TopologyGrant::default()
    };
    let mut child = TopologyGrant::default();
    TopologyGrant::apply_spawn(&mut parent, &mut child, "root", "c1");
    assert!(parent.message_peers.contains(&"c1".to_owned()));
    assert_eq!(child.message_peers, vec!["root"]);
    assert!(!child.may_spawn);
    assert!(!child.may_adopt);
    let root_tools = parent.compiled_tool_names(true, false);
    assert_eq!(
        root_tools,
        [
            "spawn_agent",
            "message_agent",
            "wait_agents",
            "list_agents",
            "stop_agent",
            "apply_agent_changes",
        ]
    );
    // No depth left: the node can still talk to and list its peers and land
    // what its children already sealed, but not spawn, wait or stop.
    assert_eq!(
        parent.compiled_tool_names(false, false),
        ["message_agent", "list_agents", "apply_agent_changes"]
    );
    // A leaf child spawned with an output schema is the only submitter; one
    // spawned without settles on its final text.
    assert_eq!(
        child.compiled_tool_names(false, true),
        ["message_agent", "list_agents", "submit_result"]
    );
    assert_eq!(
        child.compiled_tool_names(false, false),
        ["message_agent", "list_agents"]
    );
}

#[test]
fn writer_mode_parse_is_closed_to_single_lease() {
    assert_eq!(
        WriterMode::parse("single_lease"),
        Ok(WriterMode::SingleLease)
    );
    assert!(WriterMode::parse("shared_cwd_mutate").is_err());
    assert!(WriterMode::parse("yolo").is_err());
    assert_eq!(WriterMode::SingleLease.as_str(), "single_lease");
}

#[test]
fn wait_defaults_to_five_minutes_and_clamps_to_one_hour() {
    let ok = WaitAgentsRequest {
        agent_ids: Some(vec!["a".into()]),
        timeout_ms: Some(7_200_000),
    };
    assert_eq!(ok.validate(), Ok(MAX_WAIT_TIMEOUT_MS));
    let defaulted = WaitAgentsRequest {
        agent_ids: None,
        timeout_ms: None,
    };
    assert_eq!(defaulted.validate(), Ok(DEFAULT_WAIT_TIMEOUT_MS));
    let from_float: WaitAgentsRequest = serde_json::from_value(serde_json::json!({
        "agent_ids": ["c1"],
        "timeout_ms": 60000.0
    }))
    .expect("whole JSON numbers decode as wait timeout");
    assert_eq!(from_float.timeout_ms, Some(60_000));
    for bad in [serde_json::json!(60000.5), serde_json::json!(-1)] {
        assert!(
            serde_json::from_value::<WaitAgentsRequest>(serde_json::json!({
                "agent_ids": ["c1"],
                "timeout_ms": bad
            }))
            .is_err()
        );
    }
    let dup = WaitAgentsRequest {
        agent_ids: Some(vec!["a".into(), "a".into()]),
        timeout_ms: None,
    };
    assert_eq!(dup.validate(), Err(TopologyErrorCode::SchemaMismatch));
    let empty = WaitAgentsRequest {
        agent_ids: Some(Vec::new()),
        timeout_ms: None,
    };
    assert_eq!(empty.validate(), Err(TopologyErrorCode::SchemaMismatch));
}

/// `submit_result` takes the result object itself: no token, no string
/// wrapper; the root never submits.
#[test]
fn submit_result_is_the_bare_result_object() {
    let request: SubmitResultRequest =
        serde_json::from_value(serde_json::json!({"ok": true})).unwrap();
    assert_eq!(request.output_json(), r#"{"ok":true}"#);
    assert_eq!(request.validate(false), Ok(()));
    assert_eq!(
        request.validate(true),
        Err(TopologyErrorCode::SubmitRootForbidden)
    );
    let huge = SubmitResultRequest {
        output: serde_json::json!({"text": "x".repeat(MAX_OUTPUT_JSON_BYTES)}),
    };
    assert_eq!(huge.validate(false), Err(TopologyErrorCode::BoundExceeded));
}

#[test]
fn attempt_id_is_a_portable_agent_id() {
    let id = AttemptId::new("c1", 2);
    assert_eq!(id.as_str(), "c1-a2");
    assert!(
        id.as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    );
    assert_eq!(
        serde_json::to_value(&id).unwrap(),
        serde_json::json!("c1-a2")
    );
    let scoped: AttemptScopedRequest =
        serde_json::from_str(r#"{"agent_id":"c1","expected_attempt_id":"c1-a1"}"#).unwrap();
    assert_eq!(scoped.expected_attempt_id, Some(AttemptId::new("c1", 1)));
}

/// Every variant is pinned: terminal is "can never run again",
/// finished is "no turn running and none without a re-task".
#[test]
fn node_status_classification_is_explicit_per_variant() {
    let table = [
        // (status, is_terminal, is_finished, settles_a_wait)
        (NodeStatus::Pending, false, false, false),
        (NodeStatus::Running, false, false, false),
        (NodeStatus::Paused, false, false, false),
        (NodeStatus::Sealing, false, false, false),
        (NodeStatus::Completed, false, true, true),
        (NodeStatus::Interrupted, false, false, true),
        (NodeStatus::Failed, false, true, true),
        (NodeStatus::Closed, true, true, true),
        (NodeStatus::RecoveryRequired, true, true, true),
    ];
    for (status, terminal, finished, settles) in table {
        assert_eq!(status.is_terminal(), terminal, "{status:?} terminal");
        assert_eq!(status.is_finished(), finished, "{status:?} finished");
        assert_eq!(status.settles_a_wait(), settles, "{status:?} settles");
    }
}

#[test]
fn attempt_status_classification_is_explicit_per_variant() {
    let table = [
        (AttemptStatus::Running, false),
        (AttemptStatus::Submitted, false),
        (AttemptStatus::Completed, true),
        (AttemptStatus::CompletedWithoutSubmission, true),
        (AttemptStatus::Failed, true),
        (AttemptStatus::Cancelled, true),
        (AttemptStatus::RecoveryRequired, true),
        (AttemptStatus::Closed, true),
        (AttemptStatus::Blocked, true),
        (AttemptStatus::Adopted, true),
    ];
    for (status, stopped) in table {
        assert_eq!(status.is_stopped(), stopped, "{status:?}");
    }
    assert!(WorkspaceStatus::Adopting.is_in_flight());
    assert!(!WorkspaceStatus::Adopted.is_in_flight());
}

/// the three node predicates are three readings of one
/// disposition, and this is the table that says which. A status added
/// without a disposition does not compile; a disposition read differently
/// by one predicate fails here.
#[test]
fn every_node_status_has_one_disposition_and_the_predicates_read_it() {
    let table = [
        (NodeStatus::Pending, NodeDisposition::Live),
        (NodeStatus::Running, NodeDisposition::Live),
        (NodeStatus::Paused, NodeDisposition::Live),
        (NodeStatus::Sealing, NodeDisposition::Sealing),
        (NodeStatus::Completed, NodeDisposition::Idle),
        (NodeStatus::Failed, NodeDisposition::Idle),
        (NodeStatus::Interrupted, NodeDisposition::Interrupted),
        (NodeStatus::Closed, NodeDisposition::Dead),
        (NodeStatus::RecoveryRequired, NodeDisposition::Dead),
    ];
    for (status, disposition) in table {
        assert_eq!(status.disposition(), disposition, "{status:?}");
        assert_eq!(
            status.is_terminal(),
            disposition == NodeDisposition::Dead,
            "{status:?} terminal"
        );
        assert_eq!(
            status.is_finished(),
            matches!(disposition, NodeDisposition::Idle | NodeDisposition::Dead),
            "{status:?} finished"
        );
        assert_eq!(
            status.settles_a_wait(),
            matches!(
                disposition,
                NodeDisposition::Idle | NodeDisposition::Dead | NodeDisposition::Interrupted
            ),
            "{status:?} settles a wait"
        );
    }
}

/// The disposition's spellings are its serde names, like every other
/// status vocabulary on this wire.
#[test]
fn node_disposition_spellings_round_trip() {
    for disposition in [
        NodeDisposition::Live,
        NodeDisposition::Sealing,
        NodeDisposition::Idle,
        NodeDisposition::Interrupted,
        NodeDisposition::Dead,
    ] {
        let encoded = serde_json::to_value(disposition).unwrap();
        assert_eq!(encoded, serde_json::Value::from(disposition.as_str()));
        assert_eq!(
            serde_json::from_value::<NodeDisposition>(encoded).unwrap(),
            disposition
        );
    }
}

#[test]
fn working_set_excludes_the_caller_and_bounds_its_size() {
    let set = WorkingSet::parse(["a", "b", "c"]).unwrap();
    assert_eq!(
        set.iter_excluding(Some("b"))
            .map(TemplateName::as_str)
            .collect::<Vec<_>>(),
        ["a", "c"]
    );
    assert_eq!(set.iter_excluding(None).count(), 3);
    assert!(WorkingSet::parse(["a", "a"]).is_err());
    assert!(WorkingSet::parse(["a", "b", "c", "d", "e", "f"]).is_err());
    assert!(WorkingSet::parse(["roster"]).is_err());
    assert!(WorkingSet::parse(Vec::<&str>::new()).unwrap().is_empty());
}

/// The operator `u` gate: only a non-root failed or recovery-required child
/// that still has an attempt, on a live, interrupted, or terminal-cleanup tree.
/// A paused or closed tree is not eligible. Removing the tree-state guard
/// accepts `restored_paused` and `closed`.
#[test]
fn operator_child_recover_eligible_matches_tree_state_and_node_status() {
    let trees = [
        TreeAdmissionState::Live,
        TreeAdmissionState::Interrupted,
        TreeAdmissionState::TreeTerminal,
        TreeAdmissionState::RestoredPaused,
        TreeAdmissionState::Closed,
    ];
    let statuses = [
        NodeStatus::Pending,
        NodeStatus::Running,
        NodeStatus::Paused,
        NodeStatus::Sealing,
        NodeStatus::Completed,
        NodeStatus::Interrupted,
        NodeStatus::Failed,
        NodeStatus::Closed,
        NodeStatus::RecoveryRequired,
    ];
    for tree in trees {
        for status in statuses {
            let eligible =
                operator_child_recover_eligible(tree.as_str(), status.as_str(), false, true);
            let expect = matches!(
                tree,
                TreeAdmissionState::Live
                    | TreeAdmissionState::Interrupted
                    | TreeAdmissionState::TreeTerminal
            ) && matches!(status, NodeStatus::Failed | NodeStatus::RecoveryRequired);
            assert_eq!(eligible, expect, "{} / {}", tree.as_str(), status.as_str());
        }
    }
    assert!(!operator_child_recover_eligible(
        "live", "failed", true, true
    ));
    assert!(!operator_child_recover_eligible(
        "live",
        "recovery_required",
        false,
        false
    ));
}
