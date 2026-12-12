//! Typed, redaction-safe agent errors.

use std::fmt;
use std::num::NonZeroU32;

use plakous_model::{
    IdentityError, ModelDispatchRejection, ModelError, ModelErrorContext, ModelErrorKind,
    ModelRetryRisk, ModelRetryability, RuntimeModelAuthorityError, SafeDiagnostic,
};
use plakous_tools::{ToolRuntimeError, ToolRuntimeErrorKind};
use serde::{Deserialize, Serialize};

use crate::SessionStoreError;

pub(crate) const DURABLE_LEASE_AUTHORITY_LOST: &str = "durable branch lease authority was lost";

/// Stable category for an agent-runtime failure.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum AgentErrorKind {
    /// Agent construction or prompt input was invalid.
    InvalidInput,
    /// Protected resident media cannot fit the aggregate request budget.
    RequestBudget,
    /// The bounded prompt queue has no remaining capacity.
    Backpressure,
    /// The agent no longer accepts work.
    Shutdown,
    /// The exact turn was cancelled.
    Cancelled,
    /// Canonical request or response processing failed.
    Model,
    /// Tool validation or execution failed operationally.
    Tool,
    /// A required process-local model, tool, workspace, or policy binding is unavailable.
    ExternalBindingUnavailable,
    /// A mutating dispatch may have occurred and requires reconciliation.
    OutcomeUnknown,
    /// Session ownership, commit, or durability failed.
    Session,
    /// The stored session was written by an incompatible build: it does not
    /// decode, or this build reconstructs different semantics from it.
    IncompatibleSession,
    /// The configured model/tool round budget was exhausted.
    RoundLimit,
    /// An injected identity source failed.
    Identity,
    /// An owned runtime task failed unexpectedly.
    Internal,
}

/// Bounded public agent error which retains no prompt, tool arguments, or credentials.
#[derive(Clone, Eq, PartialEq)]
pub struct AgentError {
    kind: AgentErrorKind,
    tool_kind: Option<ToolRuntimeErrorKind>,
    account_changed: bool,
    binding_mismatch: bool,
    inner: Box<AgentErrorInner>,
}

const _: () = assert!(size_of::<AgentError>() <= 16);

#[derive(Clone, Eq, PartialEq)]
struct AgentErrorInner {
    message: SafeDiagnostic,
    model_error: Option<Box<ModelError>>,
    store_error: Option<SessionStoreError>,
    binding_change: Option<Box<crate::BindingChange>>,
    reresolution_error: Option<Box<crate::runtime::ModelReresolutionError>>,
    runtime_authority: Option<RuntimeModelAuthorityError>,
}

impl AgentError {
    /// Attaches a live re-resolution refusal. Canonical records do not store it;
    /// a rebuild from those records leaves this field empty.
    #[must_use]
    pub fn with_reresolution_error(
        mut self,
        error: Option<crate::runtime::ModelReresolutionError>,
    ) -> Self {
        self.attach_reresolution_error(error);
        self
    }

    /// Keeps a live re-resolution refusal on an error rebuilt from canonical
    /// parts. Canonical records do not store the refusal.
    pub(crate) fn attach_reresolution_error(
        &mut self,
        error: Option<crate::runtime::ModelReresolutionError>,
    ) {
        if self.inner.reresolution_error.is_none() {
            self.inner.reresolution_error = error.map(Box::new);
        }
    }

    /// The typed source of a live host re-resolution refusal, when available.
    #[must_use]
    pub fn reresolution_error(&self) -> Option<&crate::runtime::ModelReresolutionError> {
        self.inner.reresolution_error.as_deref()
    }

    pub(crate) fn with_runtime_diagnostic(mut self, diagnostic: &str) -> Self {
        self.inner.message = SafeDiagnostic::new(format!("{}; {diagnostic}", self.message()));
        self
    }

    /// Creates a sanitized runtime error.
    #[must_use]
    pub fn new(kind: AgentErrorKind, message: impl AsRef<str>) -> Self {
        Self {
            kind,
            tool_kind: None,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: SafeDiagnostic::new(message),
                model_error: None,
                store_error: None,
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    /// Names the frozen binding input this build reconstructs differently,
    /// when an exact reopen refused for that reason.
    #[must_use]
    pub fn binding_change(&self) -> Option<&crate::BindingChange> {
        self.inner.binding_change.as_deref()
    }

    pub(crate) fn with_binding_change(mut self, change: crate::BindingChange) -> Self {
        self.inner.binding_change = Some(Box::new(change));
        self
    }

    /// Why the selected model could not produce fresh runtime authority,
    /// when an admission or reopen refused for that reason.
    #[must_use]
    pub fn runtime_authority_error(&self) -> Option<RuntimeModelAuthorityError> {
        self.inner.runtime_authority
    }

    pub(crate) fn with_runtime_authority_error(
        mut self,
        error: RuntimeModelAuthorityError,
    ) -> Self {
        self.inner.runtime_authority = Some(error);
        self
    }

    /// Whether an exact reopen refused because the current credential's
    /// provider account is not the account the session was recorded under.
    #[must_use]
    pub const fn account_changed(&self) -> bool {
        self.account_changed
    }

    pub(crate) const fn with_account_changed(mut self) -> Self {
        self.account_changed = true;
        self
    }

    /// Whether this refusal is the revalidation or model-binding mismatch of
    /// a reopened checkpoint against the caller's binding.
    pub(crate) const fn binding_mismatch(&self) -> bool {
        self.binding_mismatch
    }

    pub(crate) const fn with_binding_mismatch(mut self) -> Self {
        self.binding_mismatch = true;
        self
    }

    /// Returns the stable category.
    #[must_use]
    pub const fn kind(&self) -> AgentErrorKind {
        self.kind
    }

    /// Returns the redaction-safe diagnostic.
    #[must_use]
    pub fn message(&self) -> &str {
        self.inner.message.as_str()
    }

    /// Returns the originating model category when applicable.
    #[must_use]
    pub fn model_kind(&self) -> Option<ModelErrorKind> {
        self.model_error().map(ModelError::kind)
    }

    /// Returns the originating model-operation context when applicable.
    #[must_use]
    pub fn model_context(&self) -> Option<&ModelErrorContext> {
        self.model_error().and_then(ModelError::context)
    }

    /// Returns the complete sanitized originating model error when applicable.
    #[must_use]
    pub fn model_error(&self) -> Option<&ModelError> {
        self.inner.model_error.as_deref()
    }

    /// Records a prepared wire output maximum on an output-limit failure that
    /// does not already name one.
    pub(crate) fn fill_missing_wire_output_limit(&mut self, tokens: Option<NonZeroU32>) {
        let Some(tokens) = tokens else {
            return;
        };
        if let Some(error) = self.inner.model_error.as_mut() {
            error.fill_missing_wire_output_limit(tokens);
        }
    }

    /// Returns exact provider-family pre-dispatch rejection proof, when the
    /// originating prepared call supplied one.
    #[must_use]
    pub fn model_dispatch_rejection(&self) -> Option<ModelDispatchRejection> {
        self.model_error().and_then(ModelError::dispatch_rejection)
    }

    /// Returns the originating tool category when applicable.
    #[must_use]
    pub const fn tool_kind(&self) -> Option<ToolRuntimeErrorKind> {
        self.tool_kind
    }

    /// Returns whether physical storage, rather than a logical retention bound,
    /// refused the originating store operation.
    #[must_use]
    pub fn is_storage_full(&self) -> bool {
        self.inner.store_error == Some(SessionStoreError::StorageFull)
    }

    /// Returns whether the store refused the originating commit because its
    /// branch is no longer its line's head: a rebind or carry moved the line
    /// on, the branch is read-only and its owner is fenced.
    #[must_use]
    pub fn is_not_line_head(&self) -> bool {
        self.inner.store_error == Some(SessionStoreError::NotLineHead)
    }

    /// Whether this error records loss of the active durable lease or fence.
    /// Only a recovery-required terminal carrying this error is eligible for
    /// owner-loss recovery; this query does not grant custody or prove a reopen.
    #[must_use]
    pub fn is_durable_lease_loss(&self) -> bool {
        self.kind == AgentErrorKind::OutcomeUnknown
            && self.inner.model_error.is_none()
            && self.tool_kind.is_none()
            && matches!(
                self.inner.store_error,
                Some(SessionStoreError::LeaseExpired | SessionStoreError::FenceSuperseded)
            )
    }

    pub(crate) fn store_error(&self) -> Option<SessionStoreError> {
        self.inner.store_error
    }

    pub(crate) fn from_model(error: ModelError) -> Self {
        let kind = if matches!(
            error.context().map(ModelErrorContext::retryability),
            Some(ModelRetryability::Unsafe {
                risk: ModelRetryRisk::ProviderHostedEffect
            })
        ) {
            AgentErrorKind::OutcomeUnknown
        } else {
            match error.kind() {
                ModelErrorKind::OutcomeUnknown => AgentErrorKind::OutcomeUnknown,
                ModelErrorKind::Cancelled => AgentErrorKind::Cancelled,
                _ => AgentErrorKind::Model,
            }
        };
        Self {
            kind,
            tool_kind: None,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: error.diagnostic().clone(),
                model_error: Some(Box::new(error)),
                store_error: None,
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    pub(crate) fn from_cancelled_model(error: ModelError) -> Self {
        let kind =
            if error.kind() == ModelErrorKind::OutcomeUnknown || error.paid_recovery().is_some() {
                AgentErrorKind::OutcomeUnknown
            } else {
                AgentErrorKind::Cancelled
            };
        Self {
            kind,
            tool_kind: None,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: error.diagnostic().clone(),
                model_error: Some(Box::new(error)),
                store_error: None,
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    pub(crate) fn from_outcome_unknown_model(error: ModelError) -> Self {
        Self {
            kind: AgentErrorKind::OutcomeUnknown,
            tool_kind: None,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: error.diagnostic().clone(),
                model_error: Some(Box::new(error)),
                store_error: None,
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    pub(crate) fn from_tool(error: &ToolRuntimeError) -> Self {
        let kind = if error.kind() == ToolRuntimeErrorKind::Cancelled {
            AgentErrorKind::Cancelled
        } else {
            AgentErrorKind::Tool
        };
        Self {
            kind,
            tool_kind: Some(error.kind()),
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: error.message().clone(),
                model_error: None,
                store_error: None,
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    pub(crate) fn from_identity(error: &IdentityError) -> Self {
        Self::new(AgentErrorKind::Identity, error.to_string())
    }

    pub(crate) fn from_store(error: SessionStoreError) -> Self {
        Self {
            kind: AgentErrorKind::Session,
            tool_kind: None,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: SafeDiagnostic::new(error.to_string()),
                model_error: None,
                store_error: Some(error),
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    pub(crate) fn from_ambiguous_store(error: SessionStoreError) -> Self {
        Self {
            kind: AgentErrorKind::OutcomeUnknown,
            tool_kind: None,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: SafeDiagnostic::new(
                    "checkpoint commit acknowledgement requires exact recovery",
                ),
                model_error: None,
                store_error: Some(error),
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }

    pub(crate) fn from_canonical_parts(
        kind: AgentErrorKind,
        message: impl AsRef<str>,
        model_error: Option<ModelError>,
        tool_kind: Option<ToolRuntimeErrorKind>,
        store_error: Option<SessionStoreError>,
    ) -> Self {
        Self {
            kind,
            tool_kind,
            account_changed: false,
            binding_mismatch: false,
            inner: Box::new(AgentErrorInner {
                message: SafeDiagnostic::new(message),
                model_error: model_error.map(Box::new),
                store_error,
                binding_change: None,
                reresolution_error: None,
                runtime_authority: None,
            }),
        }
    }
}

impl fmt::Debug for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentError")
            .field("kind", &self.kind)
            .field("message", &self.inner.message)
            .field("model_kind", &self.model_kind())
            .field("model_error", &self.inner.model_error)
            .field("tool_kind", &self.tool_kind)
            .field("store_error", &self.inner.store_error)
            .field("binding_change", &self.inner.binding_change)
            .field("account_changed", &self.account_changed)
            .field("binding_mismatch", &self.binding_mismatch)
            .field("reresolution_error", &self.inner.reresolution_error)
            .finish()
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.message.fmt(formatter)
    }
}

impl std::error::Error for AgentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.inner
            .model_error
            .as_deref()
            .map(|error| error as &(dyn std::error::Error + 'static))
            .or_else(|| {
                self.inner
                    .store_error
                    .as_ref()
                    .filter(|error| self.message() != error.to_string())
                    .map(|error| error as &dyn std::error::Error)
            })
            .or_else(|| {
                self.inner
                    .reresolution_error
                    .as_deref()
                    .filter(|error| self.message() != error.to_string())
                    .map(|error| error as &dyn std::error::Error)
            })
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
