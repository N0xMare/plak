//! A root turn its host lost holds its continuation for the one Resume, and
//! the open finds that loss again after a crash at any step (spec 03 §14.1).

#![allow(clippy::unwrap_used, reason = "test-owned hosts and stores")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous_offline_crash_harness::evidence::{EvidenceKind, read_evidence};
use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};

use crate::hosted::runtime::fault_store::{FaultStore, StoreCall, StoreFaults};
use crate::hosted::runtime::recover_tests::{script, scripted_host_with, turn_completed, wait_for};
use crate::hosted::runtime::root_loss::{
    ROOT_LOSS_RESUME_TEXT, RootLossState, is_root_loss_command, record_preparation_refusal,
    record_root_consent, root_loss_state,
};
use crate::hosted::runtime::spawn_host_worker;
use crate::hosted::runtime::test_kit::TestExtension;
use crate::hosted::runtime::test_support::send_attached_action;
use crate::hosted::session_store::SessionRecordStore;
use crate::hosted::sessions::projector::{RootInterruptCause, RootStopAnchor};

type HostEvent = crate::hosted::surface_protocol::HostEvent<TestExtension>;
type UserAction = crate::hosted::surface_protocol::UserAction<TestExtension>;

pub(super) struct Lost {
    pub(super) release_error: Option<crate::hosted::CliFailure>,
    pub(super) store: Arc<dyn SessionRecordStore>,
    pub(super) state_roots: crate::hosted::agent::ProductStateRoots,
    pub(super) id: String,
    pub(super) evidence: PathBuf,
    /// What the releasing host emitted.
    pub(super) seen: Vec<HostEvent>,
}

pub(super) fn dispatches(evidence: &Path) -> usize {
    read_evidence(evidence)
        .unwrap()
        .iter()
        .filter(|record| record.kind == EvidenceKind::ProviderDispatched)
        .count()
}

/// A root turn whose host exits by lease alone while its provider request
/// stalls past cancellation: the next exact open closes it as lost.
fn lose_a_root_turn(root: &Path) -> Lost {
    release_a_running_root_turn(root, Release::Lost, Cancel::Deaf, |config| config)
}

fn recorded_lease_fence(root: &Path) -> Lost {
    use crate::hosted::runtime::test_kit::BlockOn as _;
    let (config, evidence) = scripted_host_with(
        root,
        script(&serde_json::json!([
            {"output": {"text": "the earlier turn"}}
        ])),
    );
    let store = Arc::clone(&config.store);
    let id = config.session.id.clone();
    let state_roots = config.state_roots.clone();
    let (actions, events, worker) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    send_attached_action(&actions, UserAction::Prompt("earlier turn".into()));
    wait_for(&events, &mut seen, "the earlier turn", turn_completed);
    send_attached_action(&actions, UserAction::Quit);
    worker.join().unwrap().unwrap();
    let source = store.load(&id).unwrap().plakous_locator.unwrap();
    let (locator, turn) =
        plakous_offline_crash_harness::seed_lease_fence(state_roots.runtime_database(), source)
            .block()
            .unwrap();
    assert_eq!(
        crate::hosted::runtime::root_loss::child_fence(
            &state_roots.runtime_sessions().unwrap(),
            locator,
            &turn.to_string()
        )
        .block(),
        Ok(Some(
            crate::hosted::runtime::root_loss::RecoveryFence::LeaseLoss
        )),
    );
    Lost {
        release_error: None,
        store,
        state_roots,
        id,
        evidence,
        seen,
    }
}

#[test]
fn lease_fence_continues_once_under_continue_and_rearms_wakes() {
    let root = tempfile::tempdir().unwrap();
    let lost = recorded_lease_fence(root.path());
    let mut config = next_host(
        root.path(),
        &lost,
        &serde_json::json!([
            {"output": {"text": "continued after the lease loss"}}
        ]),
        Arc::clone(&lost.store),
    );
    config.resume_after_loss = crate::hosted::runtime::ResumeAfterLoss::Continue;
    let (actions, events, worker) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    wait_for(
        &events,
        &mut seen,
        "the lease-loss continuation",
        turn_completed,
    );
    send_attached_action(&actions, UserAction::Quit);
    worker.join().unwrap().unwrap();
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(intents.root_interrupts.len(), 1);
    assert_eq!(
        intents.root_interrupts[0].value.cause,
        RootInterruptCause::OwnerLost
    );
    assert_eq!(intents.root_continuations.len(), 1);
    assert!(intents.submissions.iter().any(|submission| {
        is_root_loss_command(&submission.command_id)
            && submission
                .canonical_command
                .contains("Some tool effects may be uncertain")
    }));
    assert!(!lost.store.load_wake_controls(&lost.id).unwrap().paused);
    open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    assert_eq!(
        dispatches(&lost.evidence),
        2,
        "one new instruction, no replay"
    );
}

#[test]
fn lease_fence_holds_then_reuses_consent_after_a_crash_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let lost = recorded_lease_fence(root.path());
    let seen = open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    assert!(seen.iter().any(held_notice));
    let record = lost.store.load(&lost.id).unwrap();
    assert_eq!(
        root_loss_state(lost.store.as_ref(), &record).unwrap(),
        Some(RootLossState::Held)
    );
    assert_eq!(dispatches(&lost.evidence), 1);
    let command = record_root_consent(lost.store.as_ref(), &record)
        .unwrap()
        .unwrap();
    assert_preparation_refusal(&lost, &record);
    run_pending_continuation(root.path(), &lost, &command);
    assert!(!lost.store.load_wake_controls(&lost.id).unwrap().paused);
    assert_eq!(attention_reason(&lost), None);
}

#[test]
fn a_handoff_preparation_refusal_clears_on_admission() {
    let root = tempfile::tempdir().unwrap();
    let lost =
        release_a_running_root_turn(root.path(), Release::Handoff, Cancel::Prompt, |config| {
            config
        });
    let record = lost.store.load(&lost.id).unwrap();
    let command = record_root_consent(lost.store.as_ref(), &record)
        .unwrap()
        .unwrap();
    assert!(!lost.store.load_wake_controls(&lost.id).unwrap().paused);
    assert_preparation_refusal(&lost, &record);
    run_pending_continuation(root.path(), &lost, &command);
    assert!(!lost.store.load_wake_controls(&lost.id).unwrap().paused);
    assert_eq!(attention_reason(&lost), None);
}

fn assert_preparation_refusal(lost: &Lost, record: &crate::hosted::sessions::SessionRecord) {
    record_preparation_refusal(lost.store.as_ref(), record).unwrap();
    assert!(lost.store.load_wake_controls(&lost.id).unwrap().paused);
    assert_eq!(
        attention_reason(lost),
        Some(
            crate::hosted::runtime::operator_attention::AttentionReason::RootContinuationPreparationFailed
        )
    );
}

fn attention_reason(
    lost: &Lost,
) -> Option<crate::hosted::runtime::operator_attention::AttentionReason> {
    lost.store
        .load_attention_reason(&lost.id, crate::hosted::runtime::ResumeAfterLoss::Hold)
        .unwrap()
}

#[test]
fn live_root_lease_fence_continues_once_then_holds_if_its_continuation_fences() {
    use crate::hosted::runtime::test_kit::BlockOn as _;
    use plakous_offline_crash_harness::gate::GateHandle;
    let root = tempfile::tempdir().unwrap();
    let first = GateHandle::new();
    let continued = GateHandle::new();
    let (mut config, evidence) = scripted_host_with(
        root.path(),
        script(&serde_json::json!([
            {"gate": first.script(), "output": {"text": "first"}},
            {"gate": continued.script(), "output": {"text": "continuation"}},
        ])),
    );
    config.resume_after_loss = crate::hosted::runtime::ResumeAfterLoss::Continue;
    let store = Arc::clone(&config.store);
    let id = config.session.id.clone();
    let roots = config.state_roots.clone();
    let (actions, events, worker) = spawn_host_worker(config).unwrap();
    send_attached_action(&actions, UserAction::Prompt("start".into()));
    async { tokio::time::timeout(std::time::Duration::from_secs(30), first.entered()).await }
        .block()
        .unwrap();
    let session = store
        .load(&id)
        .unwrap()
        .plakous_locator
        .unwrap()
        .session_id();
    plakous::test_session_lease::expire_next_publication_renewal(session);
    first.release();
    async { tokio::time::timeout(std::time::Duration::from_secs(30), continued.entered()).await }
        .block()
        .expect("eager recovery must start the one continuation with no operator input");
    plakous::test_session_lease::expire_next_publication_renewal(session);
    continued.release();
    let mut seen = Vec::new();
    wait_for(
        &events,
        &mut seen,
        "the second lease loss holds",
        held_notice,
    );
    assert_eq!(
        crate::hosted::runtime::root_standing(store.as_ref(), &id).unwrap(),
        crate::hosted::runtime::RootStanding::ContinuationNeedsResume
    );
    assert!(store.load_wake_controls(&id).unwrap().paused);
    send_attached_action(&actions, UserAction::Quit);
    worker.join().unwrap().unwrap();
    let intents = store.load_intents(&id).unwrap();
    assert_eq!(intents.root_interrupts.len(), 2);
    assert_ne!(
        intents.root_interrupts[0].value.anchor,
        intents.root_interrupts[1].value.anchor
    );
    assert_eq!(intents.root_continuations.len(), 1);
    let lost = Lost {
        release_error: None,
        store,
        state_roots: roots,
        id,
        evidence,
        seen,
    };
    let mut reopen = next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        lost.store.clone(),
    );
    reopen.resume_after_loss = crate::hosted::runtime::ResumeAfterLoss::Continue;
    assert!(open_and_quit(reopen).iter().any(held_notice));
    assert_eq!(dispatches(&lost.evidence), 2, "no third provider dispatch");
}

/// How the host running the turn lets go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Release {
    /// Lease alone, as a crash leaves it.
    Lost,
    /// A planned handoff.
    Handoff,
    /// The operator's stop, then lease alone before the cancel settled.
    StopThenLost,
    /// A host's `stop_session`, then lease alone before the cancel
    /// settled.
    HostStopThenLost,
}

/// How the turn's provider answers the release's cancel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Cancel {
    /// At once.
    Prompt,
    /// After a second: past an interactive quit's 300 ms grace, well inside
    /// a planned handoff's.
    Slow,
    /// Never: the stall outlasts every grace.
    Deaf,
}

/// A root turn whose host lets go mid-request. A deaf stall outlasts the
/// cancel, so the release abandons the turn by lease; otherwise the cancel
/// settles first, unless the release's grace runs out before it.
pub(super) fn release_a_running_root_turn(
    root: &Path,
    release: Release,
    cancel: Cancel,
    configure: impl FnOnce(
        crate::hosted::runtime::HostConfig<TestExtension>,
    ) -> crate::hosted::runtime::HostConfig<TestExtension>,
) -> Lost {
    let plan: Arc<ScriptPlan> = Arc::new(
        serde_json::from_value(serde_json::json!({
            "version": SCRIPT_VERSION,
            "stall_ignores_cancellation": cancel == Cancel::Deaf,
            "cancel_settle_ms": if cancel == Cancel::Slow { 1000 } else { 0 },
            "steps": [{"stream": [{"text": "lost prefix"}, {"stall": 30000}]}]
        }))
        .unwrap(),
    );
    let (config, evidence) = scripted_host_with(root, plan);
    let id = config.session.id.clone();
    let store = Arc::clone(&config.store);
    let state_roots = config.state_roots.clone();
    let (actions, events, host) = spawn_host_worker(configure(config)).unwrap();
    let mut seen = Vec::new();
    send_attached_action(&actions, UserAction::Prompt("first".into()));
    wait_for(
        &events,
        &mut seen,
        "the lost turn's prefix",
        |event| matches!(event, HostEvent::AssistantDelta(text) if text.contains("lost prefix")),
    );
    match release {
        Release::Lost => actions.request_abandon_and_release(),
        Release::Handoff => actions.request_handoff_and_release(),
        Release::StopThenLost | Release::HostStopThenLost => {
            if release == Release::StopThenLost {
                send_attached_action(&actions, UserAction::Interrupt);
            } else {
                let _ = actions.request_stop().unwrap();
            }
            wait_for(&events, &mut seen, "the stop", |event| {
                matches!(event, HostEvent::Status { phase, .. }
                    if matches!(phase, plakous_host_protocol::status::HostPhase::Interrupting))
            });
            actions.request_abandon_and_release();
        }
    }
    let release_error = host.join().unwrap().err();
    seen.extend(events.try_iter());
    Lost {
        release_error,
        store,
        state_roots,
        id,
        evidence,
        seen,
    }
}

/// The next host process for the lost session, answering with `steps`.
pub(super) fn next_host(
    root: &Path,
    lost: &Lost,
    steps: &serde_json::Value,
    store: Arc<dyn SessionRecordStore>,
) -> crate::hosted::runtime::HostConfig<TestExtension> {
    let (mut config, _) = scripted_host_with(root, script(steps));
    config.state_roots = lost.state_roots.clone();
    config.store = store;
    config.session = lost.store.load(&lost.id).unwrap();
    config
}

pub(super) fn held_notice(event: &HostEvent) -> bool {
    matches!(event, HostEvent::Row(plakous_host_protocol::views::transcript::TranscriptRow::Notice(notice))
        if notice.text.contains("the interrupted turn is held"))
}

pub(super) fn idle(event: &HostEvent) -> bool {
    matches!(event, HostEvent::Status { phase, .. }
        if matches!(phase, plakous_host_protocol::status::HostPhase::Idle))
}

/// Opens the next host, waits for it to settle idle, and quits it.
pub(super) fn open_and_quit(
    config: crate::hosted::runtime::HostConfig<TestExtension>,
) -> Vec<HostEvent> {
    let (actions, events, host) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, "the open", idle);
    send_attached_action(&actions, UserAction::Quit);
    host.join().unwrap().unwrap();
    seen.extend(events.try_iter());
    seen
}

/// The open after a lost host records one owner-lost interrupt anchored on
/// the lost turn and continues nothing by itself; the one Resume records
/// consent and runs one continuation; a later open holds nothing and
/// records nothing again.
#[test]
fn a_lost_root_turn_holds_until_the_one_resume_continues_it_once() {
    let root = tempfile::tempdir().unwrap();
    let lost = lose_a_root_turn(root.path());
    assert_eq!(dispatches(&lost.evidence), 1);
    let config = next_host(
        root.path(),
        &lost,
        &serde_json::json!([{"output": {"text": "continued after the loss"}}]),
        Arc::clone(&lost.store),
    );
    let (actions, events, host) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, "the held notice", held_notice);
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(intents.root_interrupts.len(), 1, "{intents:#?}");
    assert_eq!(
        intents.root_interrupts[0].value.cause,
        RootInterruptCause::OwnerLost
    );
    assert!(matches!(
        intents.root_interrupts[0].value.anchor,
        RootStopAnchor::Turn { .. }
    ));
    assert!(
        intents.root_continuations.is_empty(),
        "nothing continues by itself"
    );
    assert_eq!(dispatches(&lost.evidence), 1);

    send_attached_action(
        &actions,
        UserAction::ResumeLossContinuation { agent_id: None },
    );
    wait_for(&events, &mut seen, "the continuation", turn_completed);
    send_attached_action(&actions, UserAction::Quit);
    host.join().unwrap().unwrap();
    assert_eq!(dispatches(&lost.evidence), 2, "one continuation, no replay");
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(intents.root_continuations.len(), 1);
    assert_eq!(
        intents
            .submissions
            .iter()
            .filter(|submission| is_root_loss_command(&submission.command_id))
            .count(),
        1
    );

    let seen = open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    assert!(!seen.iter().any(held_notice), "{seen:#?}");
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(intents.root_interrupts.len(), 1, "recorded once");
    assert_eq!(intents.root_continuations.len(), 1);
    assert_eq!(dispatches(&lost.evidence), 2);
    let views = lost.store.load_views(&lost.id).unwrap().unwrap();
    assert!(
        !views.rows.values().any(|row| row
            .text()
            .is_some_and(|text| text.contains("the interrupted turn is held"))),
        "the held notice is live only"
    );
    assert!(
        !intents.notices.iter().any(|notice| notice
            .row
            .text()
            .is_some_and(|text| text.contains("the interrupted turn is held"))),
        "the held notice is never stored"
    );
}

struct RefuseRootLoss;
impl StoreFaults for RefuseRootLoss {
    fn before(
        &self,
        call: StoreCall,
        _session: Option<&crate::hosted::sessions::SessionRecord>,
    ) -> Result<(), String> {
        if call == StoreCall::WriteRootLoss {
            return Err("injected root loss refusal".to_owned());
        }
        Ok(())
    }
}

/// The window between the open's projection and the loss's write: an open
/// whose loss write fails has already applied the lost turn's terminal to
/// the views, and the next open still finds the loss in the feed.
#[test]
fn a_loss_left_unrecorded_after_the_projection_is_found_by_the_next_open() {
    let root = tempfile::tempdir().unwrap();
    let lost = lose_a_root_turn(root.path());
    let refusing: Arc<dyn SessionRecordStore> =
        Arc::new(FaultStore::new(Arc::clone(&lost.store), RefuseRootLoss));
    let seen = open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        refusing,
    ));
    assert!(!seen.iter().any(held_notice), "{seen:#?}");
    assert_eq!(
        lost.store
            .load_intents(&lost.id)
            .unwrap()
            .root_interrupts
            .len(),
        0,
        "the refused write recorded nothing"
    );
    let views = lost.store.load_views(&lost.id).unwrap().unwrap();
    assert!(
        views.state.open_turns.is_empty(),
        "the projection applied the lost turn's terminal"
    );

    let seen = open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    assert!(seen.iter().any(held_notice), "{seen:#?}");
    let record = lost.store.load(&lost.id).unwrap();
    assert_eq!(
        root_loss_state(lost.store.as_ref(), &record).unwrap(),
        Some(RootLossState::Held)
    );
    assert_eq!(dispatches(&lost.evidence), 1);
}

/// Consent recorded, then a crash before its turn was prepared: the next
/// open runs the pending continuation once by itself, whatever the policy.
#[test]
fn a_consent_a_crash_left_unprepared_runs_once_at_the_next_open() {
    let root = tempfile::tempdir().unwrap();
    let lost = lose_a_root_turn(root.path());
    open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    let record = lost.store.load(&lost.id).unwrap();
    let command = record_root_consent(lost.store.as_ref(), &record)
        .unwrap()
        .unwrap();
    assert_eq!(
        root_loss_state(lost.store.as_ref(), &record).unwrap(),
        Some(RootLossState::Pending(command.clone()))
    );
    run_pending_continuation(root.path(), &lost, &command);
}

/// Consent and the prepared host-wake submission, then a crash before
/// dispatch: the next open keeps that queued item instead of discarding it
/// like an unadmitted wake, and runs it once under the same command id.
#[test]
fn a_continuation_a_crash_left_prepared_runs_once_at_the_next_open() {
    use crate::hosted::runtime::test_kit::BlockOn as _;
    let root = tempfile::tempdir().unwrap();
    let lost = lose_a_root_turn(root.path());
    open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    let record = lost.store.load(&lost.id).unwrap();
    let command = record_root_consent(lost.store.as_ref(), &record)
        .unwrap()
        .unwrap();
    let mut candidate = record.clone();
    let item = candidate.enqueue_live(ROOT_LOSS_RESUME_TEXT).unwrap();
    let rows = crate::hosted::runtime::HostRows::new(&lost.state_roots, lost.store.as_ref());
    crate::hosted::runtime::result_mail::prepare_with_command(
        &rows,
        lost.store.as_ref(),
        &candidate,
        &item,
        ROOT_LOSS_RESUME_TEXT,
        None,
        &command,
        crate::hosted::driver::ledger::CommandKind::HostWake,
    )
    .block()
    .unwrap();
    assert!(
        lost.store
            .load_intents(&lost.id)
            .unwrap()
            .submission(&command)
            .is_some()
    );
    run_pending_continuation(root.path(), &lost, &command);
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(
        intents.submission(&command).unwrap().queue_item_id,
        item.id,
        "the queued item a crash left prepared ran, not a second one"
    );
}

/// Opens the next host on a pending continuation: it runs once, under
/// `command`, with no Resume; a later open runs nothing more.
fn run_pending_continuation(root: &Path, lost: &Lost, command: &str) {
    let config = next_host(
        root,
        lost,
        &serde_json::json!([{"output": {"text": "continued after the crash"}}]),
        Arc::clone(&lost.store),
    );
    let (actions, events, host) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, "the continuation", turn_completed);
    send_attached_action(&actions, UserAction::Quit);
    host.join().unwrap().unwrap();
    assert_eq!(dispatches(&lost.evidence), 2, "one continuation");
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(intents.root_continuations.len(), 1);
    let continuations = intents
        .submissions
        .iter()
        .filter(|submission| is_root_loss_command(&submission.command_id))
        .map(|submission| submission.command_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(continuations, [command]);
    let record = lost.store.load(&lost.id).unwrap();
    assert_eq!(root_loss_state(lost.store.as_ref(), &record).unwrap(), None);

    open_and_quit(next_host(
        root,
        lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    assert_eq!(dispatches(&lost.evidence), 2, "nothing more runs");
}

/// A turn a live owner fenced is not a loss of its owner: it ends
/// recovery-required, its in-place recovery and the session's next open
/// record no root interrupt, and nothing is held.
#[test]
fn a_fenced_root_turn_records_no_loss_and_holds_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (config, evidence) = scripted_host_with(
        root.path(),
        script(&serde_json::json!([
            {"fault": {"at": "in_band", "kind": "outcome_unknown", "after_events": 2}},
            {"output": {"text": "the answer after recovery"}}
        ])),
    );
    let lost = Lost {
        release_error: None,
        store: Arc::clone(&config.store),
        state_roots: config.state_roots.clone(),
        id: config.session.id.clone(),
        evidence,
        seen: Vec::new(),
    };
    let (actions, events, host) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    send_attached_action(&actions, UserAction::Prompt("first".into()));
    wait_for(&events, &mut seen, "the fenced terminal", |event| {
        matches!(event, HostEvent::TurnLifecycle(lifecycle)
            if format!("{lifecycle:?}").contains("RecoveryRequired"))
    });
    wait_for(&events, &mut seen, "the in-place recovery", |event| {
        matches!(event, HostEvent::Recovered { .. })
    });
    send_attached_action(&actions, UserAction::Quit);
    host.join().unwrap().unwrap();
    seen.extend(events.try_iter());
    assert!(!seen.iter().any(held_notice), "{seen:#?}");

    let reopened = open_and_quit(next_host(
        root.path(),
        &lost,
        &serde_json::json!([]),
        Arc::clone(&lost.store),
    ));
    assert!(!reopened.iter().any(held_notice), "{reopened:#?}");
    let intents = lost.store.load_intents(&lost.id).unwrap();
    assert_eq!(intents.root_interrupts.len(), 0, "{intents:#?}");
    let record = lost.store.load(&lost.id).unwrap();
    assert_eq!(root_loss_state(lost.store.as_ref(), &record).unwrap(), None);
    assert_eq!(dispatches(&lost.evidence), 1, "nothing continued");
}

/// A host's open takes its tree for the root and finishes the
/// custody-attach scan, so no later open of the tree in this custody runs
/// it again. Every take path runs it (the profile switch's is pinned in the
/// rebind tests).
#[test]
fn a_hosts_open_runs_the_custody_attach_scan() {
    use crate::hosted::agent_tree::ProductAgentTree;
    use crate::hosted::agent_tree_protocol::WriterMode;
    use crate::hosted::runtime::test_kit::BlockOn as _;

    let root = tempfile::tempdir().unwrap();
    let (config, _) = scripted_host_with(root.path(), script(&serde_json::json!([])));
    let tree_id = super::rebind::durable_tree_id(&config.topology_rows(), &config.session);
    // The scripted runtime attaches no tree of its own; the hub stands in
    // for the one a product open attaches.
    let tree = ProductAgentTree::bootstrap_root_for_test(
        tree_id.clone(),
        "root",
        "owner",
        root.path().to_path_buf(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let hub = crate::hosted::topology_runtime::insert_root(tree_id.clone(), tree, None)
        .block()
        .unwrap();
    let (actions, events, host) = spawn_host_worker(config).unwrap();
    let mut seen = Vec::new();
    wait_for(&events, &mut seen, "the open", idle);
    send_attached_action(&actions, UserAction::Quit);
    host.join().unwrap().unwrap();
    // Idle is published before the open's last steps; the join orders them.
    assert!(!hub.finish_attach_scan(), "the open finished the scan");
    crate::hosted::topology_runtime::force_release(&tree_id).block();
}
