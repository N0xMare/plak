use super::phases::{call_report, call_unobserved};
use super::*;
use crate::DurableOperationTransition;
use crate::manifest::{ProcessSessionId, ProcessSessionOwnerGeneration};
use crate::runtime::OperationId;
use crate::runtime::compaction::residency::{
    ImageSelection, ImageSelectionKind, ImageTotals, POLICY_REVISION, ResidencyPlan,
    ResidencyTrigger,
};
use crate::runtime::continuation::AwaitEffectDecisionV1;
use crate::runtime::operation_record::{
    FailTurnShape, ProviderAttemptResult, RoundDecision, provider_outcome,
};
use crate::runtime::terminal::{DurableTerminalOutcome, TERMINAL_RESULT_RECORD_VERSION};
use crate::{CheckpointId, EffectDecisionRef, TurnUsage};
use plakous_model::{
    Actor, BranchId, ContentBlock, ConversationItem, DigestDomain, EventId, FinishDetails,
    FinishReason, ModelRequest, Provenance, RequestMetadata, RunId, SessionId, TextBlock,
    Timestamp, ToolCallState, ToolCorrelation, ToolExecutionOwner, ToolName, ToolResultBlock,
    ToolResultKind, ToolResultPart, Usage,
};
use plakous_model::{AttemptId, CallId};
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn uuid(value: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(value)
}

fn digest(label: &[u8]) -> TestResult<Digest> {
    Ok(Digest::sha256(DigestDomain::Blob, 1, &[label])?)
}

fn checkpoint(value: u128) -> TestResult<CheckpointId> {
    Ok(CheckpointId::try_from(uuid(value))?)
}

fn component(bytes: &[u8]) -> TestResult<ReconstructiveComponent> {
    Ok(runtime_component(
        RuntimeComponentKind::Operation,
        bytes.to_vec(),
    )?)
}

/// One record of `kind` over `request` with `states` at one checkpoint.
fn record(
    kind: DurableOperationKind,
    request: ReconstructiveComponent,
    states: Vec<DurableOperationState>,
) -> TestResult<DurableOperationRecord> {
    let transitions = (0x10..)
        .zip(states)
        .map(|(at, state)| Ok(DurableOperationTransition::new(checkpoint(at)?, state)))
        .collect::<TestResult<Vec<_>>>()?;
    Ok(DurableOperationRecord::new(7, kind, request, transitions)?)
}

fn response() -> TestResult<ModelResponse> {
    Ok(ModelResponse::new(
        vec![ConversationItem::new(
            EntryId::try_from(uuid(0x20))?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new("done", None)?)],
            Provenance::ModelOutput,
        )?],
        FinishDetails::new(FinishReason::Stop, None),
        Some(Usage::new(11, 3, 0, 0, 0)),
        Some("resp-typed".into()),
        digest(b"typed-plan")?,
    ))
}

fn failure() -> TestResult<DurableAgentError> {
    Ok(DurableAgentError::from_error(&AgentError::new(
        AgentErrorKind::Internal,
        "the attempt failed",
    ))?)
}

fn call() -> TestResult<ToolCallBlock> {
    Ok(ToolCallBlock::new(
        CallId::try_from(uuid(0x30))?,
        ToolName::new("probe")?,
        ToolExecutionOwner::Local,
        ToolCallState::Requested,
        ToolCorrelation::default(),
        "{}".to_owned(),
    )?)
}

fn execution() -> TestResult<ToolExecutionResult> {
    Ok(ToolExecutionResult::new(
        ToolResultBlock::new(
            CallId::try_from(uuid(0x30))?,
            ToolExecutionOwner::Local,
            ToolResultKind::Success,
            vec![ToolResultPart::Text(TextBlock::new("ok", None)?)],
            ToolCorrelation::default(),
        )?,
        true,
    ))
}

fn workflow() -> TestResult<SessionWorkflowId> {
    Ok(SessionWorkflowId::new([7; 32])?)
}

/// Checks one variant: `encode` writes bytes that `decode` reads back to the
/// same variant `name`, whose own encoding is byte-identical.
fn round_trip<T>(
    value: &T,
    name: fn(&T) -> &'static str,
    encode: impl Fn(&T) -> Result<ReconstructiveComponent, AgentError>,
    decode: impl Fn(&ReconstructiveComponent) -> Result<T, AgentError>,
) -> TestResult {
    let encoded = encode(value)?;
    let decoded =
        decode(&encoded).map_err(|error| format!("{} does not decode: {error}", name(value)))?;
    assert_eq!(
        name(&decoded),
        name(value),
        "variant changed in the round trip"
    );
    assert_eq!(
        encode(&decoded)?.bytes(),
        encoded.bytes(),
        "{} re-encodes to other bytes",
        name(value)
    );
    Ok(())
}

fn command_name(report: &CommandReport) -> &'static str {
    match report {
        CommandReport::PendingTerminal(_) => "PendingTerminal",
        CommandReport::Terminal(_) => "Terminal",
        CommandReport::Control(_) => "Control",
        CommandReport::SteeringApplied => "SteeringApplied",
        CommandReport::NotApplied(NotApplied::TurnEnded) => "NotApplied::TurnEnded",
        CommandReport::NotApplied(NotApplied::SteerUnapplied) => "NotApplied::SteerUnapplied",
        CommandReport::NotApplied(NotApplied::ClosedByTerminal) => "NotApplied::ClosedByTerminal",
    }
}

fn call_request_name(request: &CallRequest) -> &'static str {
    match request {
        CallRequest::Read { .. } => "Read",
        CallRequest::Mutating(_) => "Mutating",
        CallRequest::Undispatched { .. } => "Undispatched",
        CallRequest::Decision(_) => "Decision",
        CallRequest::Process(_) => "Process",
    }
}

fn call_report_name(report: &CallReport) -> &'static str {
    match report {
        CallReport::Effect { result: Ok(_), .. } => "Effect::Ok",
        CallReport::Effect { result: Err(_), .. } => "Effect::Err",
        CallReport::Decision { .. } => "Decision",
        CallReport::ProcessJoined { .. } => "ProcessJoined",
        CallReport::NotStarted => "NotStarted",
    }
}

fn call_unobserved_name(unobserved: &CallUnobserved) -> &'static str {
    match unobserved {
        CallUnobserved::Reported { result: Ok(_), .. } => "Reported::Ok",
        CallUnobserved::Reported { result: Err(_), .. } => "Reported::Err",
        CallUnobserved::Abandoned => "Abandoned",
    }
}

fn attempt_request_name(request: &AttemptRequest) -> &'static str {
    match request {
        AttemptRequest::Prepared(_) => "Prepared",
        AttemptRequest::Projection(_) => "Projection",
    }
}

fn relay_name(relay: &Relay) -> &'static str {
    match relay {
        Relay::Direct => "Direct",
        Relay::Unlocated => "Unlocated",
        Relay::Located { .. } => "Located",
    }
}

fn evidence_name(evidence: &AttemptEvidence) -> &'static str {
    match evidence {
        AttemptEvidence::Round(_) => "Round",
        AttemptEvidence::Summary(_) => "Summary",
        AttemptEvidence::Failure(_) => "Failure",
        AttemptEvidence::RelayUnclaimed => "RelayUnclaimed",
    }
}

fn attempt_unobserved_name(unobserved: &AttemptUnobserved) -> &'static str {
    match unobserved {
        AttemptUnobserved::Reported(evidence) => match evidence {
            AttemptEvidence::Round(_) => "Reported::Round",
            AttemptEvidence::Summary(_) => "Reported::Summary",
            AttemptEvidence::Failure(_) => "Reported::Failure",
            AttemptEvidence::RelayUnclaimed => "Reported::RelayUnclaimed",
        },
        AttemptUnobserved::Abandoned => "Abandoned",
    }
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "every variant namer has the shape `round_trip` takes"
)]
fn fold_name(fold: &Fold) -> &'static str {
    match fold {
        Fold::Kept => "Kept",
        Fold::Abandoned => "Abandoned",
    }
}

fn compaction_request_name(request: &CompactionRequest) -> &'static str {
    match request {
        CompactionRequest::Paid(_) => "Paid",
        CompactionRequest::Placeholders(_) => "Placeholders",
        CompactionRequest::Residency(_) => "Residency",
    }
}

fn settled_name(result: &Result<Box<ModelResponse>, DurableAgentError>) -> &'static str {
    match result {
        Ok(_) => "Summary",
        Err(_) => "Failure",
    }
}

fn workflow_unobserved_name(unobserved: &WorkflowUnobserved) -> &'static str {
    match unobserved {
        WorkflowUnobserved::Reported(_) => "Reported",
        WorkflowUnobserved::Abandoned => "Abandoned",
    }
}

fn close_name(close: &CompactionClose) -> &'static str {
    match close {
        CompactionClose::Published(Publication::Summary(_)) => "Published::Summary",
        CompactionClose::Published(Publication::Placeholders(_)) => "Published::Placeholders",
        CompactionClose::Published(Publication::Residency(_)) => "Published::Residency",
        CompactionClose::Summary(_) => "Summary",
        CompactionClose::Failed(_) => "Failed",
        CompactionClose::Abandoned => "Abandoned",
    }
}

fn continuation_name(continuation: &RuntimeContinuation) -> &'static str {
    match continuation {
        RuntimeContinuation::AwaitEffectDecisionV1(_) => "AwaitEffectDecisionV1",
        RuntimeContinuation::AwaitServerPauseV1(_) => "AwaitServerPauseV1",
    }
}

fn command_reports() -> TestResult {
    let turn = TurnId::try_from(uuid(0x40))?;
    let request = component(b"command request")?;
    let command = record(
        DurableOperationKind::Command {
            turn_id: Some(turn),
        },
        request.clone(),
        vec![DurableOperationState::Prepared],
    )?;
    let pending = PendingTerminalResultRecord {
        remedy: None,
        version: TERMINAL_RESULT_RECORD_VERSION,
        command_id: "root:typed".to_owned(),
        turn_id: turn,
        operation_id: OperationId(7),
        outcome: DurableTerminalOutcome::Completed(response()?),
        usage: TurnUsage::default(),
    };
    let terminal = DurableTerminalResultRecord {
        version: TERMINAL_RESULT_RECORD_VERSION,
        command_id: "root:typed".to_owned(),
        turn_id: turn,
        operation_id: OperationId(7),
        checkpoint_id: checkpoint(0x41)?,
        conversation_identity: digest(b"conversation")?,
        outcome: DurableTerminalOutcome::Failed(failure()?),
        usage: TurnUsage::default(),
        abandonment: None,
        remedy: None,
    };
    for report in [
        CommandReport::PendingTerminal(Box::new(pending)),
        CommandReport::Terminal(Box::new(terminal)),
        CommandReport::Control(DurableActorCommandEffect::CancelRequested),
        CommandReport::SteeringApplied,
        CommandReport::NotApplied(NotApplied::TurnEnded),
        CommandReport::NotApplied(NotApplied::SteerUnapplied),
        CommandReport::NotApplied(NotApplied::ClosedByTerminal),
    ] {
        round_trip(
            &report,
            command_name,
            |report| report.to_component(Some((7, &request))),
            |encoded| command_report(&command, encoded.bytes()),
        )?;
    }
    Ok(())
}

/// The request of a single prepared call operation of `kind`.
fn prepared_call(
    kind: &DurableOperationKind,
    request: &ReconstructiveComponent,
) -> Result<CallRequest, AgentError> {
    let prepared = DurableOperationRecord::new(
        7,
        kind.clone(),
        request.clone(),
        vec![DurableOperationTransition::new(
            CheckpointId::try_from(uuid(0x10)).map_err(|_| corrupt())?,
            DurableOperationState::Prepared,
        )],
    )
    .map_err(|_| corrupt())?;
    match Operation::from_record(&prepared)? {
        Operation::Call(CallOp { mut phases, .. }) => match phases.pop() {
            Some(CallPhase::Prepared { request, .. }) => Ok(request),
            _ => Err(corrupt()),
        },
        _ => Err(corrupt()),
    }
}

fn calls(decision_frame: RuntimeContinuation) -> TestResult {
    let turn = TurnId::try_from(uuid(0x50))?;
    let attempt = AttemptId::try_from(uuid(0x51))?;
    let call = call()?;
    let session = [5; crate::manifest::PROCESS_SESSION_ID_BYTES];
    let effect_kind = DurableOperationKind::Effect {
        turn_id: turn,
        attempt_id: attempt,
        call_id: call.call_id(),
        source_index: 0,
    };
    let decision_kind = DurableOperationKind::EffectDecision {
        turn_id: turn,
        attempt_id: attempt,
        call_id: call.call_id(),
    };
    let process_kind = DurableOperationKind::ProcessSession {
        turn_id: turn,
        session_id: ProcessSessionId::new(session)?,
        owner_generation: ProcessSessionOwnerGeneration::new(1)?,
    };
    let envelope: DurableEffectIntentEnvelope = serde_json::from_value(json!({
        "intent_digest": digest(b"intent")?,
        "call": call,
        "intent": [1, 2, 3],
    }))?;
    for (kind, request) in [
        (
            &effect_kind,
            CallRequest::Read {
                binding: digest(b"binding")?,
                call: Box::new(call.clone()),
            },
        ),
        (&effect_kind, CallRequest::Mutating(Box::new(envelope))),
        (
            &effect_kind,
            CallRequest::Undispatched {
                binding: digest(b"binding")?,
                call: Box::new(call.clone()),
                result_entry: EntryId::try_from(uuid(0x52))?,
                execution: Box::new(execution()?),
            },
        ),
        (
            &decision_kind,
            CallRequest::Decision(Box::new(decision_frame)),
        ),
        (&process_kind, CallRequest::Process(vec![9; 32])),
    ] {
        round_trip(
            &request,
            call_request_name,
            CallRequest::to_component,
            |encoded| prepared_call(kind, encoded),
        )?;
    }

    let effect = CallIntent::Effect {
        attempt,
        call: call.call_id(),
        source_index: 0,
        mutating: false,
    };
    let decision = CallIntent::Decision {
        attempt,
        call: call.call_id(),
    };
    let process = CallIntent::Process {
        session: ProcessSessionId::new(session)?,
        owner_generation: ProcessSessionOwnerGeneration::new(1)?,
    };
    let result_entry = EntryId::try_from(uuid(0x53))?;
    for (intent, report) in [
        (
            &effect,
            CallReport::Effect {
                result_entry,
                result: Ok(Box::new(execution()?)),
            },
        ),
        (
            &effect,
            CallReport::Effect {
                result_entry,
                result: Err(failure()?),
            },
        ),
        (
            &decision,
            CallReport::Decision {
                binding: digest(b"decision")?,
                resolution: EffectDecisionResolution::Shutdown,
            },
        ),
        (
            &process,
            CallReport::ProcessJoined {
                turn,
                session,
                generation: 1,
            },
        ),
        (&decision, CallReport::NotStarted),
    ] {
        round_trip(
            &report,
            call_report_name,
            CallReport::to_component,
            |encoded| call_report(intent, encoded.bytes()),
        )?;
    }
    for (intent, unobserved) in [
        (
            &effect,
            CallUnobserved::Reported {
                result_entry,
                result: Ok(Box::new(execution()?)),
            },
        ),
        (
            &effect,
            CallUnobserved::Reported {
                result_entry,
                result: Err(failure()?),
            },
        ),
        (&effect, CallUnobserved::Abandoned),
        (&process, CallUnobserved::Abandoned),
    ] {
        round_trip(
            &unobserved,
            call_unobserved_name,
            |unobserved| unobserved.to_component(intent),
            |encoded| call_unobserved(intent, encoded.bytes()),
        )?;
    }
    Ok(())
}

fn folds() -> TestResult {
    let at = checkpoint(0x10)?;
    let reported = AttemptEvidence::Failure(failure()?).to_component()?;
    for abandoned in [
        ABANDONED_EFFECT,
        ABANDONED_PROCESS,
        ABANDONED_PROVIDER,
        ABANDONED_COMPACTION,
    ] {
        for fold in [Fold::Kept, Fold::Abandoned] {
            round_trip(
                &fold,
                fold_name,
                |fold| fold.to_component(Some(&reported), abandoned),
                |encoded| {
                    let transitions = [
                        DurableOperationState::OutcomeUnknown(reported.clone()),
                        DurableOperationState::Finalized(encoded.clone()),
                    ]
                    .map(|state| DurableOperationTransition::new(at, state));
                    phases::fold(&transitions, 1, encoded, abandoned)
                },
            )?;
        }
    }
    Ok(())
}

/// The phase a provider operation of `root` over `request` reaches through
/// `states`.
fn attempt_phase(
    root: ModelOperationRoot,
    request: &ReconstructiveComponent,
    states: Vec<DurableOperationState>,
) -> Result<AttemptPhase, AgentError> {
    let transitions = (0x10..)
        .zip(states)
        .map(|(at, state)| {
            CheckpointId::try_from(uuid(at))
                .map(|checkpoint| DurableOperationTransition::new(checkpoint, state))
                .map_err(|_| corrupt())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let provider = DurableOperationRecord::new(
        7,
        DurableOperationKind::Provider {
            root,
            attempt_id: AttemptId::try_from(uuid(0x60)).map_err(|_| corrupt())?,
        },
        request.clone(),
        transitions,
    )
    .map_err(|_| corrupt())?;
    match Operation::from_record(&provider)? {
        Operation::Attempt(AttemptOp { mut phases, .. }) => phases.pop().ok_or_else(corrupt),
        _ => Err(corrupt()),
    }
}

fn attempts(prepared: &PreparedCallRecord) -> TestResult {
    let turn = ModelOperationRoot::Turn(TurnId::try_from(uuid(0x61))?);
    let session = ModelOperationRoot::SessionWorkflow(workflow()?);
    let request = AttemptRequest::Prepared(Box::new(prepared.clone())).to_component(turn)?;
    for root in [turn, session] {
        for attempt_request in [
            AttemptRequest::Prepared(Box::new(prepared.clone())),
            AttemptRequest::Projection(Box::new(prepared.round_record())),
        ] {
            round_trip(
                &attempt_request,
                attempt_request_name,
                |attempt_request| attempt_request.to_component(root),
                |encoded| match attempt_phase(root, encoded, vec![DurableOperationState::Prepared])?
                {
                    AttemptPhase::Prepared(request) => Ok(request),
                    _ => Err(corrupt()),
                },
            )?;
        }
    }
    for relay_value in [
        Relay::Direct,
        Relay::Unlocated,
        Relay::Located {
            locator: Box::new(ModelJournalLocator {
                deadline_unix_ms: 1,
                reference: "relay-reference".to_owned(),
                decoder: "relay-decoder".to_owned(),
            }),
            budgets: TurnBudgets::default(),
            over_budget: true,
        },
    ] {
        let encoded = relay_value.to_component()?;
        let decoded = relay(encoded.as_ref())?;
        assert_eq!(relay_name(&decoded), relay_name(&relay_value));
        assert_eq!(
            decoded
                .to_component()?
                .map(|component| component.bytes().to_vec()),
            encoded.map(|component| component.bytes().to_vec())
        );
    }
    let round = AttemptEvidence::Round(Box::new(ProviderOutcome {
        usage: response()?.usage(),
        result: ProviderAttemptResult::Response(response()?),
        decision: RoundDecision::Terminal,
        budgets: TurnBudgets::default(),
        steering: Vec::new(),
    }));
    for (root, evidence) in [
        (turn, round.clone()),
        (turn, AttemptEvidence::RelayUnclaimed),
        (session, AttemptEvidence::Summary(Box::new(response()?))),
        (session, AttemptEvidence::Failure(failure()?)),
    ] {
        round_trip(
            &evidence,
            evidence_name,
            AttemptEvidence::to_component,
            |encoded| attempt_evidence(root, encoded),
        )?;
    }
    for (root, unobserved) in [
        (turn, AttemptUnobserved::Reported(round)),
        (turn, AttemptUnobserved::Abandoned),
        (
            session,
            AttemptUnobserved::Reported(AttemptEvidence::Failure(failure()?)),
        ),
        (session, AttemptUnobserved::Abandoned),
    ] {
        round_trip(
            &unobserved,
            attempt_unobserved_name,
            |unobserved| unobserved.to_component(root),
            |encoded| match attempt_phase(
                root,
                &request,
                vec![
                    DurableOperationState::Prepared,
                    DurableOperationState::Dispatched,
                    DurableOperationState::OutcomeUnknown(encoded.clone()),
                ],
            )? {
                AttemptPhase::Unresolved(unobserved) => Ok(unobserved),
                _ => Err(corrupt()),
            },
        )?;
    }
    Ok(())
}

fn paid_request(workflow: SessionWorkflowId) -> TestResult<DurableCompactionRequestRecord> {
    let checkpoint = crate::state_fixture::fixture_with_history(
        plakous_model::CanonicalHistory::new(Vec::new())?,
        10,
        false,
    )?;
    let topology = checkpoint.topology();
    let digest = Digest::sha256(DigestDomain::RequestPlan, 1, &[b"typed-round-trip"])?;
    Ok(DurableCompactionRequestRecord {
        version: 2,
        workflow_id: workflow,
        turn_fence: false,
        operation_id: "typed-round-trip".to_owned(),
        source_session: topology.session_id,
        source_branch: topology.branch_id,
        source_checkpoint: checkpoint.id(),
        source_history: checkpoint.canonical().history().identity(),
        cut: digest,
        request: ModelRequest::from_parts(
            checkpoint.canonical().stable_prefix().clone(),
            checkpoint.canonical().projection(),
            RequestMetadata::for_session_workflow(
                RunId::try_from(uuid(0x70))?,
                workflow,
                AttemptId::try_from(uuid(0x71))?,
                Timestamp::new(1, 0)?,
            ),
        )?,
        provider_configuration: checkpoint.provider_configuration().clone(),
        source_harness_plan: digest,
        before_measurement: digest,
        before_status: digest,
        before_input_tokens: 1,
        target_affinity_entropy: [0; 32],
    })
}

fn workflows() -> TestResult {
    let workflow = workflow()?;
    let session = SessionId::try_from(uuid(0x72))?;
    let branch = BranchId::try_from(uuid(0x73))?;
    let source = checkpoint(0x74)?;
    let image_totals = |count, encoded_bytes| ImageTotals {
        count,
        encoded_bytes,
        unknown_bytes: 0,
    };
    let paid = paid_request(workflow)?;
    let placeholders = DurablePlaceholderRequestRecord {
        version: 1,
        workflow_id: workflow,
        turn_fence: false,
        operation_id: "typed-placeholders".to_owned(),
        source_session: session,
        source_branch: branch,
        source_checkpoint: source,
        source_history: digest(b"history")?,
        source_projection: digest(b"projection")?,
        source_harness_plan: digest(b"harness")?,
        selected_start: 0,
        selected_end: 1,
        replaced_results: 1,
        replaced_bytes: 10,
        before_measurement: digest(b"before")?,
        before_status: digest(b"status")?,
        before_input_tokens: 5,
        target_affinity_entropy: [0; 32],
    };
    let residency = ResidencyRequest {
        version: 3,
        workflow_id: workflow,
        operation_id: "typed-residency".to_owned(),
        source_session: session,
        source_branch: branch,
        source_checkpoint: source,
        source_history: digest(b"history")?,
        source_projection: digest(b"projection")?,
        source_harness_plan: digest(b"harness")?,
        admission: false,
        plan: ResidencyPlan {
            policy_revision: POLICY_REVISION,
            trigger: ResidencyTrigger::ImageBudget,
            max_images: 1,
            max_encoded_bytes: 100,
            incoming: ImageTotals::ZERO,
            before: image_totals(2, 20),
            after: image_totals(1, 10),
            selection: vec![ImageSelection {
                segment: 0,
                item: 0,
                block: 0,
                part: None,
                kind: ImageSelectionKind::UserImage,
                call_id: None,
                raw_bytes: None,
                sha256: None,
                encoded_bytes: Some(10),
            }],
        },
        before_measurement: digest(b"before")?,
        before_status: digest(b"status")?,
        before_input_tokens: 5,
    };
    let requests = [
        CompactionRequest::Paid(Box::new(paid)),
        CompactionRequest::Placeholders(Box::new(placeholders)),
        CompactionRequest::Residency(Box::new(residency)),
    ];
    for request in &requests {
        round_trip(
            request,
            compaction_request_name,
            CompactionRequest::to_component,
            |encoded| compaction_request(encoded.bytes(), workflow),
        )?;
    }
    for result in [Ok(Box::new(response()?)), Err(failure()?)] {
        round_trip(
            &result,
            settled_name,
            settled_workflow_component,
            |encoded| summary_or_failure(encoded.bytes()).ok_or_else(corrupt),
        )?;
    }
    let paid = requests[0].to_component()?;
    let at = [checkpoint(0x10)?, checkpoint(0x11)?, checkpoint(0x12)?];
    for unobserved in [
        WorkflowUnobserved::Reported(failure()?),
        WorkflowUnobserved::Abandoned,
    ] {
        round_trip(
            &unobserved,
            workflow_unobserved_name,
            WorkflowUnobserved::to_component,
            |encoded| {
                let compaction = DurableOperationRecord::new(
                    7,
                    DurableOperationKind::Compaction {
                        workflow_id: workflow,
                    },
                    paid.clone(),
                    at.into_iter()
                        .zip([
                            DurableOperationState::Prepared,
                            DurableOperationState::Dispatched,
                            DurableOperationState::OutcomeUnknown(encoded.clone()),
                        ])
                        .map(|(at, state)| DurableOperationTransition::new(at, state))
                        .collect(),
                )
                .map_err(|_| corrupt())?;
                match Operation::from_record(&compaction)? {
                    Operation::Workflow(WorkflowOp { mut phases, .. }) => match phases.pop() {
                        Some(WorkflowPhase::Unresolved(unobserved)) => Ok(unobserved),
                        _ => Err(corrupt()),
                    },
                    _ => Err(corrupt()),
                }
            },
        )?;
    }
    let summary: DurableCompactionPublicationEvidence = serde_json::from_value(json!({
        "version": 1,
        "workflow_id": workflow,
        "source_checkpoint": source,
        "cut": digest(b"cut")?,
        "operation": digest(b"operation")?,
        "successor_history": digest(b"successor")?,
        "after_measurement": digest(b"after")?,
        "after_status": digest(b"after-status")?,
        "after_input_tokens": 3,
    }))?;
    let placeholders = DurablePlaceholderEvidence {
        version: 1,
        workflow_id: workflow,
        source_checkpoint: source,
        operation: digest(b"operation")?,
        successor_history: digest(b"successor")?,
        notice_segment: digest(b"notice")?,
        replaced_results: 1,
        replaced_bytes: 10,
        after_measurement: digest(b"after")?,
        after_status: digest(b"after-status")?,
        after_input_tokens: 3,
    };
    let residency = ResidencyEvidence {
        version: 3,
        workflow_id: workflow,
        source_checkpoint: source,
        operation: digest(b"operation")?,
        selection: digest(b"selection")?,
        successor_history: digest(b"successor")?,
        notice_segment: digest(b"notice")?,
        replaced_images: 1,
        before: image_totals(2, 20),
        after: image_totals(1, 10),
        after_measurement: digest(b"after")?,
        after_status: digest(b"after-status")?,
        after_input_tokens: 3,
    };
    for close in [
        CompactionClose::Published(Publication::Summary(summary)),
        CompactionClose::Published(Publication::Placeholders(placeholders)),
        CompactionClose::Published(Publication::Residency(Box::new(residency))),
        CompactionClose::Summary(Box::new(response()?)),
        CompactionClose::Failed(failure()?),
        CompactionClose::Abandoned,
    ] {
        round_trip(
            &close,
            close_name,
            CompactionClose::to_component,
            |encoded| compaction_close(encoded.bytes(), workflow),
        )?;
    }
    Ok(())
}

/// The hosted frame's own record, and an effect decision built from its
/// fields.
fn frames(records: &[DurableOperationRecord]) -> TestResult<RuntimeContinuation> {
    let hosted = records
        .iter()
        .find(|record| {
            matches!(
                record.kind(),
                DurableOperationKind::ServerPauseContinuation { .. }
            )
        })
        .ok_or("the paused turn left no hosted frame")?;
    let Operation::Frame(frame) = Operation::from_record(hosted)? else {
        return Err("the hosted frame is not a frame".into());
    };
    round_trip(
        &*frame.continuation,
        continuation_name,
        RuntimeContinuation::to_component,
        |encoded| {
            let reopened = DurableOperationRecord::new(
                hosted.operation_id(),
                hosted.kind().clone(),
                encoded.clone(),
                vec![DurableOperationTransition::new(
                    checkpoint(0x10).map_err(|_| corrupt())?,
                    DurableOperationState::ContinuationRequired(encoded.clone()),
                )],
            )
            .map_err(|_| corrupt())?;
            match Operation::from_record(&reopened)? {
                Operation::Frame(frame) => Ok(*frame.continuation),
                _ => Err(corrupt()),
            }
        },
    )?;
    assert_eq!(&frame.continuation.to_component()?, hosted.request());
    let RuntimeContinuation::AwaitServerPauseV1(pause) = *frame.continuation else {
        return Err("the hosted frame is not a server pause".into());
    };
    let pause = *pause;
    let turn = pause.root.turn_id;
    let call = call()?;
    Ok(RuntimeContinuation::AwaitEffectDecisionV1(Box::new(
        AwaitEffectDecisionV1 {
            root: pause.root,
            config: pause.config,
            budgets: pause.budgets,
            tool_calls: pause.tool_calls,
            usage: pause.usage,
            context_anchor: pause.context_anchor,
            request_anchor: pause.request_anchor,
            attempt_id: pause.attempt_id,
            provider_operation: pause.provider_operation,
            provider_request: pause.provider_request,
            provider_plan_digest: pause.provider_plan_digest,
            provider_response: pause.provider_response,
            working: pause.working,
            steering: pause.steering,
            slots: Vec::new(),
            pending_index: 0,
            decision_operation: OperationId(8),
            decision: EffectDecisionRef::new(
                EventId::try_from(uuid(0x80))?,
                turn,
                pause.attempt_id,
                call.call_id(),
                digest(b"decision")?,
            ),
            decision_prompt: "allow the probe?".to_owned(),
            decision_expires_at: Timestamp::new(30, 0)?,
            dispatch_capability_minted: false,
            hosted_continuation_operation: None,
            observation_budget: pause.observation_budget,
            model_admission_reference: pause.model_admission_reference,
            policy_reference: pause.policy_reference,
        },
    )))
}

/// Every variant of every typed payload encodes with `to_component`
/// and decodes back to the same variant with byte-identical re-encoding, so
/// no two variants share an encoding the decoder would read as the other.
#[tokio::test]
async fn every_typed_variant_round_trips_through_its_exact_bytes() -> TestResult {
    let records = crate::runtime::durable::tests::paused_turn_records()
        .await
        .map_err(|error| error.to_string())?;
    let (prepared, stored) = records
        .iter()
        .find_map(|record| match record.kind() {
            DurableOperationKind::Provider { root, .. } => {
                decode_exact::<PreparedCallRecord>(record.request().bytes())
                    .map(|prepared| (prepared, (*root, record.request())))
            }
            _ => None,
        })
        .ok_or("the paused turn left no prepared call")?;
    assert_eq!(
        &AttemptRequest::Prepared(Box::new(prepared.clone())).to_component(stored.0)?,
        stored.1
    );
    command_reports()?;
    calls(frames(&records)?)?;
    folds()?;
    attempts(&prepared)?;
    workflows()?;
    Ok(())
}

// Round evidence classification: a provider outcome, a closure tag this
// build writes (no outcome), or corrupt.

#[test]
fn a_non_canonical_or_malformed_record_is_corrupt_and_other_evidence_is_none() -> TestResult {
    let outcome = ProviderOutcome {
        result: ProviderAttemptResult::Failure(failure()?),
        usage: None,
        decision: RoundDecision::FailTurn(FailTurnShape {
            failure: failure()?,
            prompt_withheld: false,
            remedy: None,
        }),
        budgets: TurnBudgets::default(),
        steering: Vec::new(),
    };
    let mut padded = outcome.component()?.bytes().to_vec();
    padded.push(b' ');
    for bytes in [
        padded,
        b"[\"provider-outcome-v2\",{}]".to_vec(),
        b"[\"provider-outcome-v2\",{\"result\":1}]".to_vec(),
        b"corrupt".to_vec(),
    ] {
        let evidence = runtime_component(RuntimeComponentKind::Operation, bytes)?;
        assert!(
            ProviderOutcome::decode(&evidence).is_err(),
            "malformed record accepted"
        );
    }
    let other = runtime_component(
        RuntimeComponentKind::Operation,
        b"[\"plakous-agent/abandoned-tool-effect-v1\",{}]".to_vec(),
    )?;
    assert_eq!(ProviderOutcome::decode(&other)?, None);
    Ok(())
}

fn round_provider(states: Vec<DurableOperationState>) -> TestResult<DurableOperationRecord> {
    record(
        DurableOperationKind::Provider {
            root: ModelOperationRoot::Turn(TurnId::try_from(uuid(0xA4_E0))?),
            attempt_id: AttemptId::try_from(uuid(0xA4_E1))?,
        },
        component(b"request")?,
        std::iter::once(DurableOperationState::Prepared)
            .chain(states)
            .collect(),
    )
}

fn tagged(tag: &str) -> Result<ReconstructiveComponent, AgentError> {
    runtime_component(
        RuntimeComponentKind::Operation,
        serde_json::to_vec(&(tag, "closure detail")).map_err(|_| {
            AgentError::new(AgentErrorKind::Internal, "evidence could not be encoded")
        })?,
    )
}

#[test]
fn each_enumerated_closure_tag_reads_as_no_outcome() -> TestResult {
    for tag in CLOSURE_TAGS {
        let evidence = tagged(tag)?;
        assert_eq!(ProviderOutcome::decode(&evidence)?, None, "{tag}");
        for record in provider_states(&evidence, false)? {
            assert_eq!(provider_outcome(&record)?, None, "{tag}");
        }
        for record in provider_states(&evidence, true)? {
            assert!(
                provider_outcome(&record).is_err(),
                "closure stood in for a completed outcome: {tag}"
            );
        }
    }
    Ok(())
}

fn provider_states(
    evidence: &ReconstructiveComponent,
    completed: bool,
) -> Result<Vec<DurableOperationRecord>, Box<dyn std::error::Error>> {
    use DurableOperationState::{
        Completed, Dispatched, Finalized, OutcomeUnknown, ProvenNotDispatched,
    };
    let paths = if completed {
        vec![vec![Dispatched, Completed(evidence.clone())]]
    } else {
        vec![
            vec![Dispatched, OutcomeUnknown(evidence.clone())],
            vec![ProvenNotDispatched(evidence.clone())],
        ]
    };
    let mut records = Vec::new();
    for mut path in paths {
        records.push(round_provider(path.clone())?);
        path.push(Finalized(evidence.clone()));
        records.push(round_provider(path)?);
    }
    Ok(records)
}

#[test]
fn an_unknown_tag_is_corrupt_in_every_state() -> TestResult {
    let evidence = tagged("plakous-agent/unknown-closure-v1")?;
    assert!(ProviderOutcome::decode(&evidence).is_err());
    for completed in [true, false] {
        for record in provider_states(&evidence, completed)? {
            assert!(provider_outcome(&record).is_err());
        }
    }
    Ok(())
}

#[test]
fn completed_and_its_finalization_require_the_outcome_record() -> TestResult {
    let outcome = ProviderOutcome {
        result: ProviderAttemptResult::Response(response()?),
        usage: None,
        decision: RoundDecision::Terminal,
        budgets: TurnBudgets::default(),
        steering: Vec::new(),
    };
    for record in provider_states(&outcome.component()?, true)? {
        assert_eq!(provider_outcome(&record)?, Some(outcome.clone()));
    }
    Ok(())
}
