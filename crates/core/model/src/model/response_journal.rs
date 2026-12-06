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

/// Maximum encoded response-decoder configuration accepted by the journal ledger.
pub const MAX_JOURNAL_DECODER_BYTES: usize = 128 * 1024;

type DispatchAcknowledgement = Pin<Box<dyn Future<Output = bool> + Send>>;

/// A callback the transport must await before any possible physical send.
#[derive(Clone)]
pub struct ModelDispatchFence(
    Arc<dyn Fn(Option<ModelJournalLocator>) -> DispatchAcknowledgement + Send + Sync>,
);

impl ModelDispatchFence {
    /// Adds the original dialect's non-secret decoding inputs to the locator.
    #[must_use]
    pub fn with_decoder(&self, decoder: String) -> Self {
        let fence = self.clone();
        Self::new(move |mut locator| {
            if let Some(locator) = &mut locator {
                locator.decoder.clone_from(&decoder);
            }
            let fence = fence.clone();
            Box::pin(async move { fence.acknowledge(locator).await })
        })
    }

    /// Constructs the acknowledgement callback.
    #[must_use]
    pub fn new(
        acknowledge: impl Fn(Option<ModelJournalLocator>) -> DispatchAcknowledgement
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(acknowledge))
    }

    /// Requests durable dispatch admission for this exact transmission.
    pub async fn acknowledge(&self, locator: Option<ModelJournalLocator>) -> bool {
        (self.0)(locator).await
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
