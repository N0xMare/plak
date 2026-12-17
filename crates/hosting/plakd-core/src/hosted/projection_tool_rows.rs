//! Canonical tool rows; callers supply their authoritative text and lineage.

use crate::hosted::activity::{tool_activity_kind, tool_detail_text_for};
use crate::hosted::projection_text::{
    completed_tool_state, projected_tool_subject, redact_text_preview,
};
use crate::hosted::projection_wait::{wait_settled, wait_started};
use crate::hosted::sessions::ToolItem;

pub(crate) fn projected_tool_row(
    call_id: &str,
    canonical: &str,
    exposed: &str,
    arguments: Option<&str>,
) -> ToolItem {
    ToolItem {
        wire_operation: None,
        call_id: call_id.to_owned(),
        name: canonical.to_owned(),
        exposed_name: (exposed != canonical).then(|| exposed.to_owned()),
        kind: tool_activity_kind(canonical),
        state: "running".to_owned(),
        subject: projected_tool_subject(canonical, arguments),
        detail: tool_detail_text_for(canonical, Some(exposed), arguments, None),
        started_at_ms: None,
        finished_at_ms: None,
        parent_call_id: None,
        cell_id: None,
        wait: wait_started(canonical, arguments),
    }
}

pub(crate) fn settle_tool_row(tool: &mut ToolItem, succeeded: bool, preview: &str) {
    tool.state = completed_tool_state(&tool.name, Some((succeeded, preview)));
    if let Some(detail) = tool_detail_text_for(
        &tool.name,
        tool.exposed_name.as_deref(),
        tool.detail.as_deref(),
        Some(&redact_text_preview(preview)),
    ) {
        tool.detail = Some(detail);
    }
    wait_settled(tool, succeeded, preview);
}
