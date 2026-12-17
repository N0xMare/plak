//! Progress of a call's streams: the semantic stall bound.

use std::time::Duration;

use plakous_model::{ModelError, ModelErrorKind};

use super::Instant;
use crate::codec::Progress;

/// Progress of the current physical stream.
#[derive(Default)]
pub(super) struct Activity {
    started: Option<Instant>,
    last_semantic: Option<Instant>,
    /// What the bound watches; `None` while it is paused.
    streaming: Option<Progress>,
    events: u64,
}

impl Activity {
    /// Starts a physical request at `now`.
    pub(super) fn restart(&mut self, now: Instant) {
        *self = Self {
            started: Some(now),
            ..Self::default()
        };
    }

    /// Observes one decoded frame.
    pub(super) fn observe(&mut self, progress: Progress, now: Instant) {
        match progress {
            Progress::Keepalive => return,
            Progress::Answer | Progress::ToolInput => self.streaming = Some(progress),
            Progress::OtherItem => self.streaming = None,
            Progress::Event => {}
        }
        self.events = self.events.saturating_add(1);
        self.last_semantic = Some(now);
    }

    /// When a stream streaming answer output stalls: `stall` after its last
    /// semantic event. Keepalives do not move it.
    pub(super) fn deadline(&self, stall: Duration) -> Option<Instant> {
        self.streaming?;
        Some(self.last_semantic? + stall)
    }

    /// The error for a stream the bound ended at `now`.
    pub(super) fn stalled(&self, now: Instant) -> ModelError {
        let what = if self.streaming == Some(Progress::ToolInput) {
            "tool input"
        } else {
            "the answer"
        };
        let since = |at: Option<Instant>| at.map_or(0, |at| ms(now, at));
        ModelError::new(
            ModelErrorKind::Timeout,
            format!(
                "the provider stream stalled in {what}: no event for {} ms, {} ms after dispatch \
                 and {} events; the request may have been sent",
                since(self.last_semantic),
                since(self.started),
                self.events,
            ),
        )
    }
}

fn ms(now: Instant, since: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(since).as_millis()).unwrap_or(u64::MAX)
}
