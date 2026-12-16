//! One retry history shared by the request driver and its event sink.

use std::sync::{Arc, Mutex, MutexGuard};

use super::{
    AttemptPhase, AttemptRetryDecline, AttemptSummary, FailurePoint, PhysicalRequestOutcome,
    ProviderAcceptance, ProviderRefusal, ReplaySafety, TerminalFacts,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum FamilyCoreError {
    #[error("invalid request admission")]
    InvalidAdmission,
    #[error("no active physical request")]
    NotAdmitted,
    #[error("response contradicts provider acceptance")]
    InvalidTerminalState,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Prepared,
    Ready,
    Sending,
    Accepted,
    Closed,
}

#[derive(Default)]
struct State {
    phase: Phase,
    summary: AttemptSummary,
    acceptance: ProviderAcceptance,
    safety: ReplaySafety,
    visible: bool,
    success: bool,
}

impl State {
    fn acceptance(&self) -> ProviderAcceptance {
        // Until a refusal proves otherwise, dropping an in-flight request
        // cannot prove the provider did not accept it.
        if self.phase == Phase::Sending {
            self.acceptance.join(ProviderAcceptance::PossiblyAccepted)
        } else {
            self.acceptance
        }
    }
}

#[derive(Clone, Default)]
pub struct FamilyAttemptCore(Arc<Mutex<State>>);

impl FamilyAttemptCore {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn admit(&self, safety: ReplaySafety) -> Result<(), FamilyCoreError> {
        let mut state = self.state();
        if state.phase != Phase::Prepared {
            return Err(FamilyCoreError::InvalidAdmission);
        }
        state.safety = safety;
        state.phase = Phase::Ready;
        Ok(())
    }

    pub(crate) fn is_service_admitted(&self) -> bool {
        !matches!(self.state().phase, Phase::Prepared | Phase::Closed)
    }

    pub fn physical_request_started(&self) -> Result<(), FamilyCoreError> {
        let mut state = self.state();
        if state.phase != Phase::Ready {
            return Err(FamilyCoreError::InvalidAdmission);
        }
        state.summary = AttemptSummary {
            physical: state
                .summary
                .physical
                .checked_add(1)
                .ok_or(FamilyCoreError::InvalidAdmission)?,
            ride_out_physical: state.summary.ride_out_physical,
            ..AttemptSummary::default()
        };
        state.phase = Phase::Sending;
        Ok(())
    }

    pub fn physical_request_finished(
        &self,
        outcome: PhysicalRequestOutcome,
    ) -> Result<(), FamilyCoreError> {
        let mut state = self.state();
        state.acceptance = match (state.phase, outcome) {
            (Phase::Sending, PhysicalRequestOutcome::DefiniteRejection) => state.acceptance,
            (Phase::Sending, PhysicalRequestOutcome::AmbiguousPostSend) => state.acceptance(),
            (Phase::Sending | Phase::Accepted, PhysicalRequestOutcome::AcceptedDisconnect) => {
                ProviderAcceptance::Accepted
            }
            (Phase::Accepted, _) => return Err(FamilyCoreError::InvalidTerminalState),
            _ => return Err(FamilyCoreError::NotAdmitted),
        };
        state.phase = Phase::Ready;
        Ok(())
    }

    pub(crate) fn observe_received_event(&self, hosted: bool) -> Result<(), FamilyCoreError> {
        let mut state = self.state();
        if !matches!(state.phase, Phase::Sending | Phase::Accepted) {
            return Err(FamilyCoreError::NotAdmitted);
        }
        state.phase = Phase::Accepted;
        state.acceptance = ProviderAcceptance::Accepted;
        if hosted {
            state.safety = ReplaySafety::ServerEffect;
        }
        Ok(())
    }

    pub(crate) fn observe_after_emit(&self, visible: bool) {
        if visible {
            self.state().visible = true;
        }
    }

    pub(crate) fn terminal_success(&self) -> Result<(), FamilyCoreError> {
        let mut state = self.state();
        if state.phase != Phase::Accepted {
            return Err(FamilyCoreError::InvalidTerminalState);
        }
        state.phase = Phase::Closed;
        state.success = true;
        Ok(())
    }

    pub(crate) fn close(&self) {
        let mut state = self.state();
        state.acceptance = state.acceptance();
        state.phase = Phase::Closed;
    }

    pub(crate) fn record_failure(
        &self,
        point: FailurePoint,
        phase: Option<&'static str>,
        refusal: Option<ProviderRefusal>,
        proven_unsent: bool,
        decline: Option<&'static str>,
    ) {
        let summary = &mut self.state().summary;
        if matches!(
            point,
            FailurePoint::Unreachable | FailurePoint::RequestIncomplete
        ) {
            summary.ride_out_physical = summary.ride_out_physical.saturating_add(1);
        }
        summary.last_point = Some(point);
        summary.last_phase = phase.and_then(AttemptPhase::from_label);
        summary.last_refusal = refusal;
        summary.proven_unsent = proven_unsent;
        summary.decline = decline.and_then(AttemptRetryDecline::from_label);
    }

    #[must_use]
    pub fn terminal_facts(&self) -> TerminalFacts {
        let state = self.state();
        TerminalFacts::from_snapshot(ObservationSnapshot {
            physical_attempts: state.summary.physical,
            provider_acceptance: state.acceptance(),
            visible_output: state.visible,
            replay_safety: state.safety,
            hosted_effects_possible: state.safety == ReplaySafety::ServerEffect
                && state.acceptance() != ProviderAcceptance::NotAccepted,
            logical_success: state.success,
        })
        .with_summary(state.summary)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ObservationSnapshot {
    pub physical_attempts: u32,
    pub provider_acceptance: ProviderAcceptance,
    pub visible_output: bool,
    pub replay_safety: ReplaySafety,
    pub hosted_effects_possible: bool,
    pub logical_success: bool,
}
