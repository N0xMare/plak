//! Feed record codec tests.

use plakous_model::{
    Digest, DigestDomain, FinishReason, HistorySegmentKind, LineId, ModelErrorKind, NamespaceId,
    TurnOrigin,
};
use uuid::Uuid;

use super::*;

#[test]
fn residency_request_budget_refusal_round_trips_through_the_feed_codec()
-> Result<(), Box<dyn std::error::Error>> {
    let outcome = FeedTurnOutcome::Failed {
        kind: AgentErrorKind::RequestBudget,
        model_kind: None,
        context: None,
    };
    let encoded = serde_json::to_string(&outcome)?;
    assert!(encoded.contains("request_budget"));
    assert_eq!(serde_json::from_str::<FeedTurnOutcome>(&encoded)?, outcome);
    Ok(())
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn id<T: TryFrom<Uuid>>(value: u128) -> TestResult<T>
where
    T::Error: std::error::Error + 'static,
{
    Ok(T::try_from(Uuid::from_u128(value))?)
}

fn locator(checkpoint: u128) -> TestResult<FeedLocator> {
    Ok(FeedLocator {
        session_id: id(1)?,
        branch_id: id(2)?,
        checkpoint_id: id(checkpoint)?,
    })
}

/// One record of every change and one fact of every kind and summary shape.
fn every_shape() -> TestResult<Vec<FeedRecord>> {
    let workflow_id = SessionWorkflowId::new([7; 32])?;
    let compact = FeedWorkflowKind::Compact {
        reason: FeedCompactReason::Endpoint,
    };
    let facts = vec![
        FeedFact::SessionCreated {
            operation_id: "create:one".to_owned(),
            seeded: true,
        },
        FeedFact::CommandAccepted {
            command_id: CommandId::new("cmd-1")?,
            kind: FeedCommandKind::Root {
                origin: TurnOrigin::HostWake,
            },
            turn_id: Some(id(10)?),
            sequence: 3,
            operation_id: None,
        },
        FeedFact::CommandAccepted {
            command_id: CommandId::new("cmd-5")?,
            kind: FeedCommandKind::Steer,
            turn_id: Some(id(10)?),
            sequence: 4,
            operation_id: Some(12),
        },
        FeedFact::CommandRejected {
            command_id: CommandId::new("cmd-2")?,
            kind: FeedCommandKind::Steer,
            error: ControlErrorKind::Stale,
        },
        FeedFact::HistoryAppended {
            turn_id: None,
            segment: HistorySegmentKind::ToolExchange,
            first_ordinal: 4,
            count: 2,
            first_entry: id(11)?,
            last_entry: id(12)?,
            tool_results: vec![id(13)?],
        },
        FeedFact::HistoryRewritten {
            turn_id: Some(id(10)?),
            first_ordinal: 0,
            count: 4,
        },
        FeedFact::OperationAdvanced {
            operation_id: 9,
            turn_id: Some(id(10)?),
            kind: FeedOperationKind::Effect {
                call_id: id(13)?,
                exposed_name: ToolName::new("read")?,
                lineage: FeedCallerLineage::LocalProgrammatic {
                    evaluation_operation_id: 8,
                    parent_call_id: Some(id(16)?),
                    cell_id: "cell-1".to_owned(),
                    request_sequence: 1,
                    depth: 1,
                },
                subject: Some("src/lib.rs".to_owned()),
            },
            state: FeedOperationState::Dispatched,
        },
        FeedFact::OperationAdvanced {
            operation_id: 11,
            turn_id: Some(id(10)?),
            kind: FeedOperationKind::Effect {
                call_id: id(17)?,
                exposed_name: ToolName::new("read")?,
                lineage: FeedCallerLineage::ProviderProgrammatic {
                    kind: NamespaceId::new("code_execution")?,
                    execution_id: "exec-1".to_owned(),
                },
                subject: None,
            },
            state: FeedOperationState::Completed,
        },
        FeedFact::OperationAdvanced {
            operation_id: 8,
            turn_id: Some(id(10)?),
            kind: FeedOperationKind::CodeCell {
                call_id: id(16)?,
                exposed_name: ToolName::new("exec")?,
                subject: Some("print(1)".to_owned()),
            },
            state: FeedOperationState::Finalized,
        },
        FeedFact::OperationAdvanced {
            operation_id: 10,
            turn_id: None,
            kind: FeedOperationKind::ProcessSession {
                job_number: Some(2),
            },
            state: FeedOperationState::OutcomeUnknown,
        },
        FeedFact::OperationAdvanced {
            operation_id: 7,
            turn_id: None,
            kind: FeedOperationKind::Compaction { workflow_id },
            state: FeedOperationState::ProvenNotDispatched,
        },
        FeedFact::OperationAdvanced {
            operation_id: 6,
            turn_id: Some(id(10)?),
            kind: FeedOperationKind::ProviderAttempt {
                attempt_id: id(18)?,
            },
            state: FeedOperationState::Dispatched,
        },
        FeedFact::TurnTerminal {
            turn_id: id(10)?,
            command_id: CommandId::new("cmd-1")?,
            outcome: FeedTurnOutcome::Failed {
                kind: AgentErrorKind::Model,
                model_kind: Some(ModelErrorKind::ContextLimit),
                context: Some(FeedContextLimit {
                    withheld: true,
                    remedy: ContextOverflowRemedy::ResendShorter,
                }),
            },
            closed_exchange: true,
            steering_settled_unapplied: false,
            usage: TurnUsage::default(),
        },
        FeedFact::TurnTerminal {
            turn_id: id(14)?,
            command_id: CommandId::new("cmd-3")?,
            outcome: FeedTurnOutcome::Cancelled {
                cause: FeedCancelCause::Abandoned {
                    claim: AbandonedTurnClaim::ModelRequest,
                    cause: AbandonmentCause::ProcessLost,
                    model_round_completed: true,
                    tool_round_completed: false,
                },
            },
            closed_exchange: false,
            steering_settled_unapplied: true,
            usage: TurnUsage::default(),
        },
        FeedFact::TurnTerminal {
            turn_id: id(19)?,
            command_id: CommandId::new("cmd-6")?,
            outcome: FeedTurnOutcome::Cancelled {
                cause: FeedCancelCause::Requested,
            },
            closed_exchange: false,
            steering_settled_unapplied: false,
            usage: TurnUsage::default(),
        },
        FeedFact::TurnTerminal {
            turn_id: id(15)?,
            command_id: CommandId::new("cmd-4")?,
            outcome: FeedTurnOutcome::Completed {
                finish: FinishReason::Stop,
            },
            closed_exchange: false,
            steering_settled_unapplied: false,
            usage: TurnUsage::default(),
        },
        FeedFact::TurnTerminal {
            turn_id: id(23)?,
            command_id: CommandId::new("cmd-7")?,
            outcome: FeedTurnOutcome::Refused,
            closed_exchange: false,
            steering_settled_unapplied: false,
            usage: TurnUsage::default(),
        },
        FeedFact::TurnTerminal {
            turn_id: id(24)?,
            command_id: CommandId::new("cmd-8")?,
            outcome: FeedTurnOutcome::RecoveryRequired,
            closed_exchange: false,
            steering_settled_unapplied: false,
            usage: TurnUsage::default(),
        },
        FeedFact::WorkflowAdmitted {
            workflow_id,
            operation_id: Some("compact:one".to_owned()),
            kind: compact,
        },
        FeedFact::WorkflowSettled {
            workflow_id,
            operation_id: Some("compact:one".to_owned()),
            kind: compact,
            outcome: FeedWorkflowOutcome::Compacted {
                source: locator(20)?,
                target: locator(21)?,
                pass: FeedCompactPass::Summary,
                selected_segments: 12,
                tokens_before: 199_700,
                tokens_after: 12_400,
            },
        },
        FeedFact::WorkflowSettled {
            workflow_id,
            operation_id: None,
            kind: FeedWorkflowKind::Compact {
                reason: FeedCompactReason::TurnFence,
            },
            outcome: FeedWorkflowOutcome::Failed {
                summary_sent: true,
                kind: AgentErrorKind::Model,
                model_kind: Some(ModelErrorKind::Timeout),
            },
        },
        FeedFact::WorkflowSettled {
            workflow_id,
            operation_id: Some("compact:two".to_owned()),
            kind: compact,
            outcome: FeedWorkflowOutcome::Abandoned {
                summary_unsent: true,
            },
        },
        FeedFact::WorkflowSettled {
            workflow_id,
            operation_id: Some("compact:three".to_owned()),
            kind: compact,
            outcome: FeedWorkflowOutcome::NoEligibleRange,
        },
        FeedFact::LineJobTerminalRecorded {
            line: LineId::try_from(Uuid::from_u128(30))?,
            generation: 1,
            job: 7,
        },
        FeedFact::LineJobTerminalsConsumed {
            line: LineId::try_from(Uuid::from_u128(30))?,
            generation: 1,
            jobs: vec![7, 9],
        },
    ];
    let changes = [
        FeedChange::Created {
            genesis: id(20)?,
            revision: BranchRevision::INITIAL,
            line: LineId::try_from(Uuid::from_u128(30))?,
            generation: 1,
        },
        FeedChange::Advanced {
            parent: id(20)?,
            checkpoint: id(21)?,
            revision: BranchRevision::from_store(1),
            head: FeedHeadKind::Working,
        },
        FeedChange::LineJobTerminals { head: id(22)? },
        FeedChange::LeaseReleased {
            head: id(21)?,
            fence: 2,
        },
        FeedChange::Pruned {
            head: id(21)?,
            horizon: BranchRevision::from_store(0),
        },
        FeedChange::Archived {
            revision: SessionRevision::from_store(2),
        },
    ];
    // The sequences are part of the pinned bytes.
    changes
        .into_iter()
        .zip([1, 2, 4, 5, 6, 7])
        .map(|(change, seq)| {
            Ok(FeedRecord::from_store(
                FeedHeader {
                    session_id: id(1)?,
                    seq: FeedSeq::new(seq),
                    branch_id: id(2)?,
                    committed_at_ms: 1_700_000_000_000,
                    change,
                },
                if seq == 2 { facts.clone() } else { Vec::new() },
            ))
        })
        .collect()
}

#[test]
fn every_record_shape_round_trips_canonically() -> TestResult {
    for record in every_shape()? {
        let bytes = record.encode()?;
        assert_eq!(FeedRecord::decode(&bytes)?, record);
    }
    Ok(())
}

#[test]
fn decoding_refuses_another_version_and_noncanonical_bytes() -> TestResult {
    let record = every_shape()?.remove(0);
    let bytes = String::from_utf8(record.encode()?)?;
    let other = bytes.replacen("\"version\":1", "\"version\":2", 1);
    assert_eq!(
        FeedRecord::decode(other.as_bytes()),
        Err(FeedCodecError::UnsupportedVersion(2))
    );
    assert_eq!(
        FeedRecord::decode(br#"{"version":2,"record":{"new_grammar":true}}"#),
        Err(FeedCodecError::UnsupportedVersion(2))
    );
    let spaced = bytes.replacen(':', ": ", 1);
    assert_eq!(
        FeedRecord::decode(spaced.as_bytes()),
        Err(FeedCodecError::Noncanonical)
    );
    assert_eq!(FeedRecord::decode(b"{}"), Err(FeedCodecError::Malformed));
    Ok(())
}

#[test]
fn a_record_above_the_page_bound_does_not_encode() -> TestResult {
    let mut record = every_shape()?.remove(0);
    record.facts = vec![FeedFact::SessionCreated {
        operation_id: "x".repeat(MAX_FEED_RECORD_BYTES),
        seeded: false,
    }];
    assert!(matches!(
        record.encode(),
        Err(FeedCodecError::RecordTooLarge { bytes }) if bytes > MAX_FEED_RECORD_BYTES
    ));
    Ok(())
}

const V1_PINS: [&str; 6] = [
    "acf564a9eefd8ba04f8044cc6b0d2b75cd2544d7c2dc38742483ccc16437264f",
    "31bbb7168a2bba9ce80514dae9b2b5f4d01db23f7ae6e8e3643a49c8b7a53361",
    "1a317141c7e1329b080503a271c82d2ed34e41430eb1f044bf029f0dd0781d38",
    "0e87c69a435119875e56da75f35485a7995a9cde0ce348fccd77440ec762d19f",
    "1b1d8526a6f15faee9e7728cade9e2c1cde3098366a7fe9564fabd5b2627cc6a",
    "3677bfb459132679a5bea77a252bfae6de8d55a74df49ca67316fc5fb4a935b1",
];

fn fingerprints(
    encode: impl Fn(&FeedRecord) -> Result<Vec<u8>, FeedCodecError>,
) -> TestResult<Vec<String>> {
    every_shape()?
        .iter()
        .map(|record| Ok(Digest::sha256(DigestDomain::Blob, 1, &[&encode(record)?])?.to_string()))
        .collect()
}

#[test]
fn every_record_shape_has_frozen_v1_bytes() -> TestResult {
    assert_eq!(fingerprints(FeedRecord::encode)?, V1_PINS);
    assert_eq!(fingerprints(|record| record.encode_at(1))?, V1_PINS);
    Ok(())
}

#[test]
fn the_workflow_identity_is_lowercase_hex() -> TestResult {
    let record = &every_shape()?[1];
    let text = String::from_utf8(record.encode()?)?;
    assert!(
        text.contains(&format!("\"workflow_id\":\"{}\"", "07".repeat(32))),
        "{text}"
    );
    let upper = text.replacen(&"07".repeat(32), &"0A".repeat(32), 1);
    assert_eq!(
        FeedRecord::decode(upper.as_bytes()),
        Err(FeedCodecError::Malformed)
    );
    Ok(())
}

#[test]
fn decoding_refuses_fields_no_writer_produces() -> TestResult {
    let record = &every_shape()?[1];
    let text = String::from_utf8(record.encode()?)?;
    for (from, to) in [
        ("\"seq\":2", "\"seq\":0"),
        ("\"src/lib.rs\"", "\"src/\\nlib.rs\""),
        ("\"create:one\"", "\"create one\""),
        ("{\"compact\":{\"reason\":\"endpoint\"}}", "\"fork\""),
        ("{\"compact\":{\"reason\":\"endpoint\"}}", "\"rebind\""),
        (
            "\"no_eligible_range\"",
            "{\"published\":{\"target\":{\"session_id\":\"00000000-0000-0000-0000-000000000001\",\
             \"branch_id\":\"00000000-0000-0000-0000-000000000002\",\
             \"checkpoint_id\":\"00000000-0000-0000-0000-000000000016\"}}}",
        ),
    ] {
        let forged = text.replacen(from, to, 1);
        assert_ne!(forged, text, "{from}");
        assert_eq!(
            FeedRecord::decode(forged.as_bytes()),
            Err(FeedCodecError::Malformed),
            "{to}"
        );
    }
    let long = text.replacen("\"src/lib.rs\"", &format!("\"{}\"", "s".repeat(241)), 1);
    assert_eq!(
        FeedRecord::decode(long.as_bytes()),
        Err(FeedCodecError::Malformed)
    );
    for generation in [0, 2] {
        let created = String::from_utf8(every_shape()?[0].encode()?)?;
        let forged_created = created.replacen(
            "\"generation\":1",
            &format!("\"generation\":{generation}"),
            1,
        );
        assert_ne!(forged_created, created, "created generation {generation}");
        assert_eq!(
            FeedRecord::decode(forged_created.as_bytes()),
            Err(FeedCodecError::Malformed),
            "created generation {generation}"
        );

        let recorded_from = "\"generation\":1,\"job\":7";
        let recorded_to = format!("\"generation\":{generation},\"job\":7");
        let forged_recorded = text.replacen(recorded_from, &recorded_to, 1);
        assert_ne!(forged_recorded, text, "recorded generation {generation}");
        assert_eq!(
            FeedRecord::decode(forged_recorded.as_bytes()),
            Err(FeedCodecError::Malformed),
            "recorded generation {generation}"
        );

        let consumed_from = "\"generation\":1,\"jobs\":[7,9]";
        let consumed_to = format!("\"generation\":{generation},\"jobs\":[7,9]");
        let forged_consumed = text.replacen(consumed_from, &consumed_to, 1);
        assert_ne!(forged_consumed, text, "consumed generation {generation}");
        assert_eq!(
            FeedRecord::decode(forged_consumed.as_bytes()),
            Err(FeedCodecError::Malformed),
            "consumed generation {generation}"
        );
    }
    Ok(())
}
