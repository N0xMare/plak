//! Product session vocabulary: the transcript projection, the submission and
//! workflow intents, and the projector that folds them.
//!
//! Plain data and its rules. The hosted coordinator object persists them in
//! its own SQLite storage; nothing here names a path.

use plakous::model::sha256_hex;

use crate::hosted::binding::{
    CompositionSelection as ProductCompositionSelection, TargetSelection as ProductTargetSelection,
};

mod journal;
mod node;
pub mod projector;
mod transcript;
pub use journal::{
    ProductCompactReason, RebindSelection, ResultMailBatch, SessionWorkflowKind, SwitchSelection,
};
pub use node::{RootProfile, RunnerDisplay, SessionNode};
pub use plakous_host_protocol::views::transcript::{
    AutoContinue, NoticePlacement, NoticeScope, NoticeTone, ThinkingRow, ToolItem, TranscriptRow,
};
pub(crate) use transcript::bound_row;
pub(crate) use transcript::image_chip;
pub use transcript::named_image_chip;
pub use transcript::{ProductTranscript, TRANSCRIPT_TRUNCATION_MARKER};

/// Product transcript is a bounded UI/read-model projection, never canonical
/// conversation or recovery authority.
pub const MAX_TRANSCRIPT_LINES: usize = 10_000;
/// Aggregate byte ceiling for the discardable product transcript, not canonical history.
pub const MAX_TRANSCRIPT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum retained queue items before a new submission is refused.
pub const MAX_PENDING_PROMPTS: usize = 256;
/// UTF-8 byte ceiling for one prompt's text, independent of attached image bytes.
pub const MAX_PROMPT_BYTES: usize = 1024 * 1024;
/// Maximum composer-history entries retained for product recall.
pub const MAX_PROMPT_HISTORY: usize = 500;
/// Keeps the fast product shelf useful without allowing 500 individually
/// valid 1 MiB prompts to retain 500 MiB in every session.
pub const MAX_PROMPT_HISTORY_BYTES: usize = 4 * 1024 * 1024;
/// Aggregate text-byte ceiling across all retained queue items.
pub const MAX_PENDING_QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// Raw image bytes all queued items of one session may hold together.
pub const MAX_PENDING_QUEUE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Redacted tool-detail preview ceiling; this is not a model-output budget.
pub const MAX_TOOL_ACTIVITY_DETAIL_BYTES: usize = 2 * 1024;
/// Same ceiling as the host's pending-reasoning buffer: one operator-visible
/// thought block, never model-facing history.
pub const MAX_THINKING_ACTIVITY_BYTES: usize = 64 * 1024;

/// Derive the stable canonical-create identity for one product workflow.
/// Reusing the workflow id reuses the create id, allowing reconciliation
/// without starting another canonical create after a crash.
///
/// # Errors
/// Refuses an invalid workflow identity or a derived id exceeding its bound.
pub fn new_session_create_operation_id(workflow_operation_id: &str) -> Result<String, String> {
    validate_portable_identity(workflow_operation_id, "new session workflow operation")?;
    let operation = format!("{workflow_operation_id}:create");
    validate_portable_identity(&operation, "new session create operation")?;
    Ok(operation)
}

pub(crate) fn bound_subject(value: &str) -> String {
    bound_subject_to(value, 240)
}

/// Redact a directory preview before the product folds and byte-bounds it.
#[must_use]
pub fn redact_directory_text(text: &str) -> String {
    plakous::tools::preview_redaction::text(text)
}

/// A tool or process subject as the live path stores it: redact, then bound
/// to one line (spec 04 §5). The result is a fixed point of this function, so
/// import runs the same function rather than a second copy.
pub(crate) fn live_tool_subject(value: &str) -> String {
    redaction_fixed_point(
        bound_subject(&super::projection_text::redact_text_preview(value)),
        "…",
    )
}

/// A tool row's detail as stored: redacted, then bounded to
/// [`MAX_TOOL_ACTIVITY_DETAIL_BYTES`], as a fixed point of this function.
pub(crate) fn bound_tool_detail(value: &str) -> String {
    redaction_fixed_point(
        bound_activity(
            plakous::tools::preview_redaction::text(value),
            MAX_TOOL_ACTIVITY_DETAIL_BYTES,
        ),
        TRUNCATED_ACTIVITY_MARKER,
    )
}

/// `bounded` if redaction leaves it unchanged, else the longest cut of it
/// ending in `marker` that redaction leaves unchanged. A cut or a folded line
/// can complete a shape the redactor did not match before (`AKIA` and sixteen
/// characters before the marker, `Cookie: ` before an ellipsis), so without
/// this a second redact-and-bound pass could change a stored row. The cut only
/// shrinks, so the bound still holds, and it ends: the marker alone matches no
/// rule.
fn redaction_fixed_point(bounded: String, marker: &str) -> String {
    let redact = plakous::tools::preview_redaction::text;
    if redact(&bounded) == bounded {
        return bounded;
    }
    let body = bounded.strip_suffix(marker).unwrap_or(&bounded);
    let mut end = body.len();
    loop {
        end = body[..end]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index);
        let candidate = format!("{}{marker}", body[..end].trim_end_matches(marker));
        if end == 0 || redact(&candidate) == candidate {
            return candidate;
        }
    }
}

pub(crate) fn bound_subject_to(value: &str, limit: usize) -> String {
    let (value, truncated) = value
        .strip_suffix("\n[preview truncated]")
        .map_or((value, false), |value| (value, true));
    let value = value.replace("\r\n", "↵").replace(['\r', '\n'], "↵");
    if value.len() <= limit && !truncated {
        return value;
    }
    let mut end = value.len().min(limit.saturating_sub("…".len()));
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", value[..end].trim_end_matches('…'))
}

pub(crate) const TRUNCATED_ACTIVITY_MARKER: &str = "\n[preview truncated]";

fn bound_activity(value: String, maximum: usize) -> String {
    if value.len() <= maximum {
        return value;
    }
    let marker = TRUNCATED_ACTIVITY_MARKER;
    let mut end = maximum.saturating_sub(marker.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &value[..end])
}

/// Lineage operation prefix of a session imported from another build's
/// export document. The source session it names lives under the state key
/// that follows the prefix, never in this build's store, so a lineage walk
/// stops at it.
pub const CARRY_FORWARD_OPERATION_PREFIX: &str = "plak:carry-forward:";

/// The session counters the Context projection states beside the meter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextCounters {
    /// Admitted root turns.
    pub turns: u64,
    /// Distinct committed tool activity rows.
    pub tool_calls: u64,
    /// Committed compactions.
    pub compactions: u64,
}

/// Accept only the one lowercase, hyphenated spelling used for durable product
/// identities. Callers may use the returned value in filesystem paths because
/// it contains exactly the canonical UUID alphabet and separators.
///
/// # Errors
/// Refuses invalid UUIDs and valid UUIDs written in any noncanonical spelling.
pub fn canonical_product_session_id(value: &str) -> Result<&str, String> {
    let parsed = uuid::Uuid::parse_str(value)
        .map_err(|_| "session has invalid product identity".to_owned())?;
    if parsed.hyphenated().to_string() != value {
        return Err("session has non-canonical product identity".to_owned());
    }
    Ok(value)
}

/// Validate the product record's identity and its optional source link.
///
/// # Errors
/// Refuses invalid session ids, a self-link, or an incomplete source link.
pub fn validate_product_lineage(
    id: &str,
    source: Option<&str>,
    operation: Option<&str>,
) -> Result<(), String> {
    canonical_product_session_id(id)?;
    match (source, operation) {
        (None, None) => {}
        (Some(source), Some(operation))
            if canonical_product_session_id(source).is_ok() && source != id =>
        {
            validate_portable_identity(operation, "source workflow operation")?;
        }
        _ => return Err("session has incomplete or invalid product lineage".to_owned()),
    }
    Ok(())
}

/// A genesis or cross-build carry owns a tree of its own. Only a successor
/// staying on its source's tree can inherit it.
#[must_use]
pub fn inherited_tree_source<'a>(
    id: &str,
    node_tree_id: &str,
    source: Option<&'a str>,
    operation: Option<&str>,
) -> Option<&'a str> {
    if node_tree_id == id
        || operation.is_some_and(|operation| operation.starts_with(CARRY_FORWARD_OPERATION_PREFIX))
    {
        None
    } else {
        source
    }
}

fn validate_portable_identity(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    {
        return Err(format!("delivery has invalid {label} identity"));
    }
    Ok(())
}

// The identity-binding digests a durable session store commits under. They are
// pure functions over the record vocabulary above, so they live with it rather
// than with any one store implementation; the product's SQLite store and the
// in-memory double must agree on them byte for byte.

/// Length-framed SHA-256 over `parts`, lowercase hex.
///
/// The framing is what makes two adjacent fields un-ambiguous, so every
/// durable identity binding in the product store is this exact preimage.
#[must_use]
pub fn digest_parts(parts: &[&str]) -> String {
    let mut preimage = Vec::new();
    for part in parts {
        preimage.extend_from_slice(&(part.len() as u64).to_be_bytes());
        preimage.extend_from_slice(part.as_bytes());
    }
    sha256_hex(&[&preimage])
}

/// The `(reason, selection)` pair a workflow kind is journalled as.
#[must_use]
pub fn encode_workflow_kind(kind: &SessionWorkflowKind) -> (Option<&str>, Option<String>) {
    match kind {
        SessionWorkflowKind::Compact(reason) => (Some(reason.as_str()), None),
        SessionWorkflowKind::New | SessionWorkflowKind::Fork => (None, None),
        SessionWorkflowKind::Rebind(v) => (None, serde_json::to_string(v).ok()),
        SessionWorkflowKind::Switch(v) => (None, v.encode().ok()),
    }
}

#[cfg(test)]
mod tests;
