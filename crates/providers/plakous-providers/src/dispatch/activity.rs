//! Content-free progress of a call's streams: the semantic stall bound and
//! the [`ModelStreamActivity`] events it reports.

use std::time::Duration;

use plakous_model::{ModelError, ModelErrorKind, ModelStreamActivity};

use super::Instant;
use crate::codec::Progress;

/// Progress of the current physical stream. The keepalive count and the
/// largest gap carry over to the call's next physical request.
#[derive(Default)]
pub(super) struct Activity {
    /// The decoder reports progress, so the bound and the events apply.
    tracked: bool,
    started: Option<Instant>,
    last_semantic: Option<Instant>,
    /// What the bound watches; `None` while it is paused.
    streaming: Option<Progress>,
    events: u64,
    facts: ModelStreamActivity,
    line_open: bool,
    emitted: Option<(Instant, ModelStreamActivity)>,
}

impl Activity {
    /// Starts a physical request at `now`.
    pub(super) fn restart(&mut self, now: Instant) {
        *self = Self {
            started: Some(now),
            facts: ModelStreamActivity {
                keepalive_count: self.facts.keepalive_count,
                max_semantic_gap_ms: self.facts.max_semantic_gap_ms,
                ..ModelStreamActivity::default()
            },
            emitted: self.emitted,
            ..Self::default()
        };
    }

    /// Counts SSE comment lines, which never reach the decoder, as keepalives.
    pub(super) fn observe_bytes(&mut self, bytes: &[u8]) {
        if !self.tracked {
            return;
        }
        for &byte in bytes {
            if !self.line_open && byte == b':' {
                self.facts.keepalive_count = self.facts.keepalive_count.saturating_add(1);
            }
            self.line_open = byte != b'\n';
        }
    }

    /// Observes one decoded frame.
    pub(super) fn observe(&mut self, progress: Progress, now: Instant) {
        self.tracked = true;
        self.observe_gap(now);
        match progress {
            Progress::Keepalive => {
                self.facts.keepalive_count = self.facts.keepalive_count.saturating_add(1);
                return;
            }
            Progress::Answer | Progress::ToolInput => {
                self.facts.output_started = true;
                self.streaming = Some(progress);
            }
            Progress::OtherItem => self.streaming = None,
            Progress::Event => {}
        }
        self.events = self.events.saturating_add(1);
        self.last_semantic = Some(now);
        self.facts.semantic_gap_ms = 0;
        self.facts.last_semantic_event_elapsed_ms = self.started.map(|started| ms(now, started));
    }

    fn observe_gap(&mut self, now: Instant) {
        if let Some(last) = self.last_semantic {
            self.facts.semantic_gap_ms = ms(now, last);
            if self.streaming.is_some() {
                self.facts.max_semantic_gap_ms = self
                    .facts
                    .max_semantic_gap_ms
                    .max(self.facts.semantic_gap_ms);
            }
        }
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

    /// The activity to report: once output starts, then at most each second
    /// while keepalives arrive; `force` reports a stream's end.
    pub(super) fn emit(&mut self, now: Instant, force: bool) -> Option<ModelStreamActivity> {
        if !self.tracked {
            return None;
        }
        if force {
            self.observe_gap(now);
        } else if !self.facts.output_started && self.facts.keepalive_count == 0 {
            return None;
        } else if let Some((last, facts)) = self.emitted
            && facts.output_started == self.facts.output_started
            && (now.saturating_duration_since(last) < Duration::from_secs(1)
                || facts.keepalive_count == self.facts.keepalive_count)
        {
            return None;
        }
        self.emitted = Some((now, self.facts));
        Some(self.facts)
    }
}

fn ms(now: Instant, since: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(since).as_millis()).unwrap_or(u64::MAX)
}
