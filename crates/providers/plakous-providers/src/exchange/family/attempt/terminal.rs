//! Shared terminal facts, retry class, and provider failure for Responses attempts.

use super::core::ObservationSnapshot;
use super::facts::ProviderAcceptance;
use super::retry::ReplaySafety;

/// Conservative retry classification for one logical Responses-family operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RetryClass {
    /// Retrying is forbidden because acceptance, visibility, or effects are possible.
    Never,
    /// The request was definitely rejected before acceptance, so retry is safe.
    BeforeAcceptance,
    /// Retrying may duplicate provider inference or billing.
    OperationOwnedDuplicateRisk,
}

/// A refusal the provider itself named, as against a failure the client had to
/// infer.
///
/// Naming the refusal is what lets a caller tell a transient provider condition
/// from an outcome it cannot determine. Each of these is something the provider
/// reports instead of doing the work, so an exchange carrying one and nothing
/// else produced nothing at all.
///
/// It lives here, beside [`TerminalFacts`], because every wire needs the same
/// vocabulary: one classifier per protocol reading its own spelling is how the
/// same condition ends up definite on one route and unknown on another.
// Deliberately exhaustive: every consumer classifies on this, so a new refusal
// must break each classifier rather than fall into a wildcard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderRefusal {
    /// The provider refused because a rate limit applied.
    RateLimit,
    /// The provider refused because it was overloaded, unavailable, or its edge
    /// could not reach the upstream it fronts.
    Overloaded,
    /// The exchange did not complete inside its own deadline.
    Deadline,
}

impl ProviderRefusal {
    /// Classifies one provider HTTP status, when it names a refusal.
    ///
    /// `429` is a rate limit. Every `5xx` is an overload, which includes the
    /// edge-origin statuses a gateway invents for an upstream it could not
    /// reach — Cloudflare's `520` through `527` — because those say exactly the
    /// same thing: the provider did not do the work and said why.
    #[must_use]
    pub const fn from_http_status(status: u16) -> Option<Self> {
        match status {
            429 => Some(Self::RateLimit),
            408 | 504 => Some(Self::Deadline),
            500..=599 => Some(Self::Overloaded),
            _ => None,
        }
    }

    /// The closed class this refusal names in operator text.
    ///
    /// These are the classes a terminal failure is typed as (`RateLimited`,
    /// `Unavailable`, `Timeout`), so a diagnostic and its typed kind agree.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RateLimit => "rate limited",
            Self::Overloaded => "unavailable",
            Self::Deadline => "timeout",
        }
    }
}

/// How an exchange broke when the provider named no refusal.
///
/// The kernel that owns the exchange stamps this; a classifier reads it
/// instead of parsing diagnostic text. It names the break, not its outcome:
/// whether a break is definite is decided by [`TerminalFacts::failure_risk`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExchangeBreak {
    /// The connection failed, reset, stalled, or ended before the terminal.
    Transport,
    /// A frame, event, or header violated the protocol.
    #[default]
    Protocol,
}

/// The strongest risk a failed logical operation leaves behind.
///
/// This is the one rule every dialect applies to a failure it had to infer:
/// only a possible provider-hosted effect leaves an outcome nobody can
/// determine. A break after acceptance with no such effect is a definite
/// failure; nothing may replay it automatically because the provider may have
/// run and billed the inference, but there is nothing to reconcile either.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureRisk {
    /// The provider never accepted the request.
    None,
    /// The provider may have run (and billed) the inference; no hosted effect.
    DuplicateInferenceOrBilling,
    /// A provider-hosted effect may have started.
    HostedEffect,
}

/// Retry- and effect-relevant terminal facts for one Responses-family operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalFacts {
    summary: super::summary::AttemptSummary,
    observation: ObservationSnapshot,
}

impl TerminalFacts {
    /// Attaches transient diagnostic accounting without changing retry authority.
    #[must_use]
    pub const fn with_summary(mut self, summary: super::summary::AttemptSummary) -> Self {
        self.summary = summary;
        self
    }

    /// Returns transient accounting for terminal diagnostic presentation.
    #[must_use]
    pub const fn summary(self) -> super::summary::AttemptSummary {
        self.summary
    }

    /// Builds facts from a request observation snapshot.
    #[must_use]
    pub fn from_snapshot(snapshot: ObservationSnapshot) -> Self {
        Self {
            summary: super::summary::AttemptSummary {
                physical: snapshot.physical_attempts,
                ..Default::default()
            },
            observation: snapshot,
        }
    }

    /// Zeroed pre-acceptance facts for deterministic tests.
    #[must_use]
    pub fn preacceptance_test() -> Self {
        Self::from_snapshot(ObservationSnapshot::default())
    }

    /// Returns the number of physical requests owned by this logical call.
    #[must_use]
    pub const fn physical_attempts(self) -> u32 {
        self.observation.physical_attempts
    }

    /// Returns the conservative provider-acceptance state.
    #[must_use]
    pub const fn provider_acceptance(self) -> ProviderAcceptance {
        self.observation.provider_acceptance
    }

    /// Reports whether any physical request was accepted by the provider.
    #[must_use]
    pub const fn provider_accepted(self) -> bool {
        matches!(
            self.observation.provider_acceptance,
            ProviderAcceptance::Accepted
        )
    }

    /// Reports whether provider output became visible to the caller.
    #[must_use]
    pub const fn visible_output(self) -> bool {
        self.observation.visible_output
    }

    /// Returns what replaying the immutable request can cost.
    #[must_use]
    pub const fn replay_safety(self) -> ReplaySafety {
        self.observation.replay_safety
    }

    /// Reports whether an opaque provider-hosted effect may have started.
    #[must_use]
    pub const fn hosted_effects_possible(self) -> bool {
        self.observation.hosted_effects_possible
    }

    /// Returns the risk a failure with these facts leaves behind.
    #[must_use]
    pub const fn failure_risk(self) -> FailureRisk {
        if self.observation.hosted_effects_possible {
            FailureRisk::HostedEffect
        } else if matches!(
            self.observation.provider_acceptance,
            ProviderAcceptance::NotAccepted
        ) {
            FailureRisk::None
        } else {
            FailureRisk::DuplicateInferenceOrBilling
        }
    }

    /// Returns the safest retry classification supported by these facts.
    #[must_use]
    pub const fn retry_class(self) -> RetryClass {
        if self.observation.logical_success {
            return RetryClass::Never;
        }
        match self.observation.provider_acceptance {
            ProviderAcceptance::NotAccepted => RetryClass::BeforeAcceptance,
            ProviderAcceptance::PossiblyAccepted | ProviderAcceptance::Accepted
                if self.observation.visible_output
                    || matches!(self.observation.replay_safety, ReplaySafety::ServerEffect)
                    || self.observation.hosted_effects_possible =>
            {
                RetryClass::Never
            }
            ProviderAcceptance::PossiblyAccepted | ProviderAcceptance::Accepted => {
                RetryClass::OperationOwnedDuplicateRisk
            }
        }
    }
}
