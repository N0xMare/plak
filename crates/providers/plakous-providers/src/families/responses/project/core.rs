//! Identity sources and limits shared by observation and terminal projection.

use std::fmt;
use std::sync::Arc;

use plakous_model::{CallId, Clock, EntryId, IdGenerator, SystemClock, SystemIdGenerator};

use super::error::FamilyProjectionError;

type ProjResult<T> = Result<T, FamilyProjectionError>;

/// Injectable canonical identity sources used once per projected item and call.
#[derive(Clone)]
pub struct CanonicalIdSources {
    clock: Arc<dyn Clock>,
    generator: Arc<dyn IdGenerator>,
}

impl CanonicalIdSources {
    /// Creates identity sources with caller-owned clock and UUID generation.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, generator: Arc<dyn IdGenerator>) -> Self {
        Self { clock, generator }
    }

    /// Production `UUIDv7` identity sources (system clock + generator).
    #[must_use]
    pub fn system() -> Self {
        Self::default()
    }

    /// Identity sources with an injected clock and the system UUID generator.
    #[must_use]
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self::new(clock, Arc::new(SystemIdGenerator))
    }

    /// Generates one entry identity.
    pub fn entry_id(&self) -> ProjResult<EntryId> {
        EntryId::generate(self.clock.as_ref(), self.generator.as_ref()).map_err(Into::into)
    }

    /// Generates one tool-call identity.
    pub fn call_id(&self) -> ProjResult<CallId> {
        CallId::generate(self.clock.as_ref(), self.generator.as_ref()).map_err(Into::into)
    }
}

impl Default for CanonicalIdSources {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock), Arc::new(SystemIdGenerator))
    }
}

impl fmt::Debug for CanonicalIdSources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalIdSources")
            .field("clock", &"<injected>")
            .field("generator", &"<injected>")
            .finish()
    }
}

/// Hard bounds for one stateful Responses-family-to-canonical projection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "gateway-client",
    derive(serde::Deserialize, serde::Serialize)
)]
pub struct ProjectorLimits {
    /// Maximum provider events accepted.
    pub max_events: usize,
    /// Maximum canonical output items retained.
    pub max_items: usize,
    /// Maximum canonical blocks retained.
    pub max_blocks: usize,
    /// Maximum accumulated model-visible and opaque bytes.
    pub max_accumulated_bytes: usize,
}

impl Default for ProjectorLimits {
    fn default() -> Self {
        Self {
            max_events: 100_000,
            max_items: 1_024,
            max_blocks: 4_096,
            max_accumulated_bytes: 64 * 1024 * 1024,
        }
    }
}
