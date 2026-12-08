//! `request_call_detail` on the hosted Home. The Tree names the Line whose
//! session holds the call (the attached root's, or one child node's) and,
//! for the root, its retained transcript tool row. That Line reads the call
//! from its own committed canonical history. The Home resolves both into one
//! `call_detail` observation: the canonical call when the history holds it,
//! else the root's preview row, else `unavailable`. No other session's
//! history is ever consulted.

use std::str::FromStr as _;

use plakous::model::CallId;
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, MAX_CALL_DETAIL_SIDE_BYTES, SessionCallDetailOutcome,
    SessionLocator,
};
use plakous_host_protocol::views::presentation::ActivityState;
use plakous_host_protocol::views::transcript::ToolItem;
use plakous_host_protocol::views::{
    CallDetail, CallDetailOutcome, CallDetailSource, parse_source_links,
};
use serde::{Deserialize, Serialize};

const NOT_IN_SESSION: &str = "this call is not part of the attached session";
const NOT_IN_CHILD: &str = "this call is not in that agent's session history";
const NOT_A_CHILD: &str = "that agent is not part of the attached session's tree";
const NO_SESSION_YET: &str = "that agent has no session yet";

/// Most bytes of a preview side: a retained row holds a subject and an
/// argument or result preview of about 2 KiB each.
const MAX_PREVIEW_SIDE_BYTES: usize = 8 * 1024;
/// Most bytes of an unavailable reason.
const MAX_REASON_BYTES: usize = 512;

/// What one Line's committed canonical history holds for a call.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CanonicalRead {
    /// The call and its result, redacted and bounded by the facade.
    Found {
        /// The call's arguments.
        input: String,
        /// The call's result text.
        output: String,
        /// Whether the facade cut `input`.
        input_truncated: bool,
        /// Whether the facade cut `output`.
        output_truncated: bool,
    },
    /// No call with that id is in the history.
    Absent,
    /// The history could not be read.
    Failed {
        /// Bounded operator-facing reason.
        reason: String,
    },
}

impl CanonicalRead {
    /// The answer of a Line that has not created its session.
    #[must_use]
    pub fn no_session() -> Self {
        Self::Failed {
            reason: NO_SESSION_YET.to_owned(),
        }
    }
}

/// Reads `call_id` from the session at `head`, following the head once if it
/// moved on the same branch.
pub async fn read(sessions: &AgentSessions, head: SessionLocator, call_id: &str) -> CanonicalRead {
    let Ok(call) = CallId::from_str(call_id) else {
        return CanonicalRead::Absent;
    };
    let mut locator = head;
    for _ in 0..2 {
        match sessions.call_detail(locator, call).await {
            Ok(SessionCallDetailOutcome::Found(detail)) => {
                return CanonicalRead::Found {
                    input: detail.input().text().to_owned(),
                    output: detail.output().text().to_owned(),
                    input_truncated: detail.input().truncated(),
                    output_truncated: detail.output().truncated(),
                };
            }
            Ok(SessionCallDetailOutcome::NotInCanonicalHistory) => return CanonicalRead::Absent,
            Err(error) if error.kind() == AgentSessionsErrorKind::StaleLocator => {
                match error.current_locator() {
                    Some(current)
                        if current.session_id() == locator.session_id()
                            && current.branch_id() == locator.branch_id() =>
                    {
                        locator = current;
                    }
                    _ => return failed(&error),
                }
            }
            Err(error) => return failed(&error),
        }
    }
    CanonicalRead::Failed {
        reason: "call detail unavailable: the session head kept moving".to_owned(),
    }
}

fn failed(error: &impl std::fmt::Display) -> CanonicalRead {
    CanonicalRead::Failed {
        reason: format!("call detail unavailable: {error}"),
    }
}

/// Where the Tree says a call's history is.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CallTarget {
    /// The Line object holding the session, and for the root its retained
    /// transcript row for the call, if any.
    Line {
        /// The Line object key.
        line: String,
        /// The root's retained transcript row for the call.
        preview: Option<Box<ToolItem>>,
    },
    /// Nothing to read.
    Unavailable {
        /// Bounded operator-facing reason.
        reason: String,
    },
}

impl CallTarget {
    pub(in crate::hosted::cloud) fn not_a_child() -> Self {
        Self::Unavailable {
            reason: NOT_A_CHILD.to_owned(),
        }
    }

    pub(in crate::hosted::cloud) fn no_session_yet() -> Self {
        Self::Unavailable {
            reason: NO_SESSION_YET.to_owned(),
        }
    }
}

/// One request's facts, from the Tree and the Line, for the observation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallDetailAnswer {
    session_id: String,
    call_id: String,
    agent_id: Option<String>,
    /// `None` when the session's tree is gone.
    target: Option<CallTarget>,
    /// `None` when no Line was read or it did not answer.
    canonical: Option<CanonicalRead>,
}

impl CallDetailAnswer {
    /// The observation the client keys by session, call and agent.
    #[must_use]
    pub fn detail(self) -> CallDetail {
        let child = self.agent_id.is_some();
        let outcome = match self.target {
            None => unavailable("the session is no longer available"),
            Some(CallTarget::Unavailable { reason }) => unavailable(&reason),
            Some(CallTarget::Line { preview, .. }) => match (self.canonical, preview) {
                (
                    Some(CanonicalRead::Found {
                        input,
                        output,
                        input_truncated,
                        output_truncated,
                    }),
                    _,
                ) => {
                    let (input, input_clipped) = clip(input, MAX_CALL_DETAIL_SIDE_BYTES);
                    let (output, output_clipped) = clip(output, MAX_CALL_DETAIL_SIDE_BYTES);
                    CallDetailOutcome::Detail {
                        sources: parse_source_links(&output),
                        input,
                        output,
                        input_truncated: input_truncated || input_clipped,
                        output_truncated: output_truncated || output_clipped,
                        source: CallDetailSource::Canonical,
                    }
                }
                (_, Some(preview)) if !child => preview_detail(*preview),
                (Some(CanonicalRead::Failed { reason }), _) => unavailable(&reason),
                (None, _) => {
                    unavailable("call detail unavailable: the agent's line did not answer")
                }
                (Some(CanonicalRead::Absent), _) => {
                    unavailable(if child { NOT_IN_CHILD } else { NOT_IN_SESSION })
                }
            },
        };
        CallDetail {
            call_id: self.call_id,
            agent_id: self.agent_id,
            session_id: self.session_id,
            outcome,
        }
    }
}

fn unavailable(reason: &str) -> CallDetailOutcome {
    CallDetailOutcome::Unavailable {
        reason: clip(reason.to_owned(), MAX_REASON_BYTES).0,
    }
}

/// A running row's retained detail is its argument preview; a finished
/// row's is its result preview, with the subject standing in for the input.
/// Never the whole call, so both sides read as truncated.
fn preview_detail(preview: ToolItem) -> CallDetailOutcome {
    let running = preview.activity_state() == ActivityState::Running;
    let subject = preview.subject.unwrap_or(preview.name);
    let detail = preview.detail.unwrap_or_default();
    let (input, output) = if running {
        (
            if detail.is_empty() { subject } else { detail },
            String::new(),
        )
    } else {
        (subject, detail)
    };
    let bounded = |text: &str| {
        clip(
            plakous::tools::preview_redaction::text(text),
            MAX_PREVIEW_SIDE_BYTES,
        )
        .0
    };
    let output = bounded(&output);
    CallDetailOutcome::Detail {
        input: bounded(&input),
        sources: parse_source_links(&output),
        output,
        input_truncated: true,
        output_truncated: true,
        source: CallDetailSource::Preview,
    }
}

/// Cuts a detail's sides to at most `limit` bytes each, marking a cut side
/// truncated, so an answer fits one socket frame.
pub fn clip_detail(detail: &mut CallDetail, limit: usize) {
    if let CallDetailOutcome::Detail {
        input,
        output,
        input_truncated,
        output_truncated,
        ..
    } = &mut detail.outcome
    {
        let (text, cut) = clip(std::mem::take(input), limit);
        *input = text;
        *input_truncated |= cut;
        let (text, cut) = clip(std::mem::take(output), limit);
        *output = text;
        *output_truncated |= cut;
    }
}

/// Replaces a detail's outcome with `unavailable`.
pub fn withdraw(detail: &mut CallDetail, reason: &str) {
    detail.outcome = unavailable(reason);
}

/// `text` cut to at most `limit` bytes at a character boundary, and whether
/// it was cut.
fn clip(mut text: String, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let end = text.floor_char_boundary(limit);
    text.truncate(end);
    (text, true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "call detail fixtures")]
mod tests;
