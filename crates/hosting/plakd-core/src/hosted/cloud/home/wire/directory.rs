use plakd_wire_types::v14::{self, AttentionReason, Cost, LiveWork, SessionRow, TreeCost};
use plakous_host_protocol::topology::NodeStatus;
use plakous_host_protocol::wire::{
    AttachmentId, NodeAddress, RequestId, RunnerLabel, SessionActivity, SessionEnvironment,
    SessionResidency, WireError,
};
use serde::Deserialize;

use super::{answer, text};
use crate::hosted::cloud::home::DirectoryProjection;
use crate::hosted::sessions::RunnerDisplay;

const ROW_LIMIT: usize = 256;

/// List filters, applied before the directory row bound.
#[derive(Deserialize, serde::Serialize)]
pub struct DirectoryRead {
    pub(super) runner: Option<String>,
    pub(super) workspace: Option<String>,
    pub(super) include_archived: bool,
}

/// Directory publication cursor and, for a delta, the changed Tree.
#[derive(Deserialize)]
pub struct DirectoryWatch {
    attachment: AttachmentId,
    seq: u64,
    include_archived: bool,
    changed: Option<String>,
}

#[derive(Deserialize)]
struct ProjectionRow {
    session: String,
    node: NodeAddress,
    title: Option<String>,
    workspace: String,
    runner: RunnerDisplay,
    profile: Option<String>,
    status: NodeStatus,
    created_at: u64,
    updated_at: u64,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    busy: Option<bool>,
}

fn rows(projections: Vec<DirectoryProjection>, read: &DirectoryRead) -> Vec<SessionRow> {
    let runner = read
        .runner
        .as_deref()
        .or_else(|| read.workspace.as_ref().map(|_| "local"));
    let mut rows: Vec<_> = projections
        .into_iter()
        .filter_map(|entry| {
            let row: ProjectionRow = serde_json::from_value(entry.body?).ok()?;
            if (!read.include_archived && row.archived)
                || runner.is_some_and(|runner| row.runner.runner_id != runner)
                || read
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| row.workspace != *workspace)
            {
                return None;
            }
            let updated_at = row.updated_at / 1000;
            Some(SessionRow {
                session: row.session,
                node: row.node,
                title: row.title,
                workspace: row.workspace,
                runner: RunnerLabel {
                    name: row.runner.name,
                    runner_id: row.runner.runner_id,
                },
                runner_status: v14::RunnerStatus::Unknown,
                attention: if row.status == NodeStatus::RecoveryRequired {
                    vec![AttentionReason::RecoveryRequired { since: updated_at }]
                } else {
                    Vec::new()
                },
                preview: None,
                cost_root: Cost::Unknown,
                cost_tree: TreeCost {
                    cost: Cost::Unknown,
                    complete: false,
                },
                activity_seq: entry.revision,
                archived: row.archived,
                superseded_by: None,
                profile: row.profile,
                differences: Vec::new(),
                created_at: row.created_at / 1000,
                updated_at,
                residency: SessionResidency::Dormant,
                activity: if row.busy.unwrap_or(row.status == NodeStatus::Running) {
                    SessionActivity::Busy
                } else if row.status == NodeStatus::Interrupted {
                    SessionActivity::Stopped
                } else {
                    SessionActivity::Idle
                },
                live_work: LiveWork::default(),
                environment: SessionEnvironment::Host,
                hosted_elsewhere: None,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.session.cmp(&b.session))
    });
    rows
}

/// Answer a one-shot directory read.
pub fn list(
    id: RequestId,
    projections: Vec<DirectoryProjection>,
    read: &DirectoryRead,
) -> Result<String, WireError> {
    let mut rows = rows(projections, read);
    rows.truncate(ROW_LIMIT);
    answer(id, v14::AnswerV14::Sessions { rows })
}

/// On a tombstone, overflow or activation change the binding sends a full
/// snapshot; an ordinary change sends the new row only.
pub fn watch(
    projections: Vec<DirectoryProjection>,
    watch: &DirectoryWatch,
) -> Result<String, WireError> {
    let mut rows = rows(
        projections,
        &DirectoryRead {
            runner: None,
            workspace: None,
            include_archived: watch.include_archived,
        },
    );
    let snapshot = watch.changed.as_ref().is_none_or(|changed| {
        rows.len() > ROW_LIMIT || !rows.iter().any(|row| &row.node.tree_id == changed)
    });
    rows.truncate(ROW_LIMIT);
    if !snapshot {
        rows.retain(|row| Some(&row.node.tree_id) == watch.changed.as_ref());
    }
    text(&v14::HostFrameV14::Directory {
        attachment: watch.attachment,
        seq: watch.seq,
        snapshot,
        rows,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "directory projection fixture")]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn row(session: &str, updated: u64, archived: bool) -> DirectoryProjection {
        serde_json::from_value(
            json!({"proto":1, "stream":{"src":format!("tree:{session}"),"dst":"home"},
            "revision":4, "body":{"session":session, "node":{"tree_id":session,"agent_id":session},
            "workspace":"/work", "runner":{"name":"runner","runner_id":"machine",
            "workspace_root":"/work","workspace_cwd":"/work"},"status":"completed",
            "created_at":1000,"updated_at":updated,"archived":archived}}),
        )
        .unwrap()
    }

    #[test]
    fn watch_uses_a_delta_only_for_a_visible_row() {
        let projection = || vec![row("live", 1000, false), row("archived", 2000, true)];
        let mut input = DirectoryWatch {
            attachment: 1,
            seq: 2,
            include_archived: false,
            changed: Some("live".into()),
        };
        let delta: Value = serde_json::from_str(&watch(projection(), &input).unwrap()).unwrap();
        assert_eq!(delta["snapshot"], false);
        assert_eq!(delta["rows"][0]["environment"], "host");
        assert!(delta["rows"][0].get("hosted_elsewhere").is_none());
        input.changed = Some("archived".into());
        let snapshot: Value = serde_json::from_str(&watch(projection(), &input).unwrap()).unwrap();
        assert_eq!(snapshot["snapshot"], true);
        assert_eq!(snapshot["rows"].as_array().unwrap().len(), 1);
    }
}
