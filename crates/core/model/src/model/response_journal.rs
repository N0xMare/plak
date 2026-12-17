use std::{fmt, future::Future, pin::Pin, sync::Arc};

use crate::{ModelError, ModelResponse, Usage};

/// Decoder-owned exact non-secret recovery reference and its wall deadline.
#[derive(Clone, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelJournalLocator {
    /// Original absolute deadline in Unix milliseconds.
    pub deadline_unix_ms: u64,
    /// Canonical provider binding; never carries request or credential bytes.
    pub reference: String,
    /// Dialect decoder configuration, excluding request bytes.
    pub decoder: String,
}

/// Maximum encoded relay reference accepted by the journal ledger.
pub const MAX_JOURNAL_REFERENCE_BYTES: usize = 4_096;

/// Maximum encoded response-decoder configuration accepted by the journal ledger.
pub const MAX_JOURNAL_DECODER_BYTES: usize = 128 * 1024;

type DispatchAcknowledgement = Pin<Box<dyn Future<Output = bool> + Send>>;
type DispatchCallback = dyn Fn(Option<ModelJournalLocator>, Option<ModelDispatchRetry>) -> DispatchAcknowledgement
    + Send
    + Sync;

/// Authority established by the existing retry policy for the next physical request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum ModelDispatchRetry {
    /// The previous request is proven not to have reached upstream.
    ProvenUnsent,
    /// The previous request was definitively refused before acceptance.
    Refused,
    /// The existing cost-only retry policy permits another request despite uncertainty.
    PolicyReplay,
}

/// A callback the transport must await before any possible physical send.
#[derive(Clone)]
pub struct ModelDispatchFence(
    Arc<DispatchCallback>,
    Arc<std::sync::Mutex<Option<ModelDispatchRetry>>>,
);

impl ModelDispatchFence {
    /// Adds the original dialect's non-secret decoding inputs to the locator.
    #[must_use]
    pub fn with_decoder(&self, decoder: String) -> Self {
        let acknowledge = self.0.clone();
        Self(
            Arc::new(move |mut locator, retry| {
                if let Some(locator) = &mut locator {
                    locator.decoder.clone_from(&decoder);
                }
                acknowledge(locator, retry)
            }),
            self.1.clone(),
        )
    }

    /// Constructs the acknowledgement callback.
    #[must_use]
    pub fn new(
        acknowledge: impl Fn(
            Option<ModelJournalLocator>,
            Option<ModelDispatchRetry>,
        ) -> DispatchAcknowledgement
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(acknowledge), Arc::new(std::sync::Mutex::new(None)))
    }

    /// Records the policy decision that permits the next dispatch.
    pub fn permit_retry(&self, retry: ModelDispatchRetry) {
        let mut pending = self
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *pending = Some(match (*pending, retry) {
            (Some(ModelDispatchRetry::PolicyReplay), _) => ModelDispatchRetry::PolicyReplay,
            (Some(ModelDispatchRetry::Refused), ModelDispatchRetry::ProvenUnsent) => {
                ModelDispatchRetry::Refused
            }
            _ => retry,
        });
    }

    /// Requests durable dispatch admission for this exact transmission.
    pub async fn acknowledge(&self, locator: Option<ModelJournalLocator>) -> bool {
        let retry = self
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        (self.0)(locator, retry).await
    }
}

impl fmt::Debug for ModelDispatchFence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ModelDispatchFence(..)")
    }
}

/// Outcome of response-only recovery; ambiguity never authorizes dispatch.
pub enum ModelJournalRecovery {
    /// An independently validated complete response.
    Response(Box<ModelResponse>, Option<Usage>),
    /// A definite typed failure, with exact observed usage if available.
    Failure(Box<ModelError>, Option<Usage>),
    /// An authorized cancellation consumed an unclaimed reservation.
    Unclaimed,
    /// The journal did not establish a complete outcome.
    Unknown,
}

/// Bounded, evidence-only work on a recorded response journal.
pub type ModelJournalRecoveryOperation = Pin<Box<dyn Future<Output = ModelJournalRecovery> + Send>>;
