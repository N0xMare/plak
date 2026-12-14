//! What Home knows about itself for the owner's diagnostics read: its
//! settings revision, paired runners and each listed session's directory
//! state and undelivered tree requests. Reads only Home's own store; no tree,
//! line, runner or gateway is woken.

use serde::Serialize;
use serde_json::Value;

use super::super::Result;
use super::super::sql::Sql;
use super::HomeTransaction;

/// Home's own diagnostics.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HomeDiagnostics {
    /// The current settings revision, 0 before the first push.
    pub settings_revision: u64,
    /// Paired runner names and the machines they are pinned to.
    pub runners: Vec<RunnerDiagnostics>,
    /// Every session the directory lists, archived ones included.
    pub sessions: Vec<SessionDiagnostics>,
}

/// One pairing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RunnerDiagnostics {
    /// The runner name sessions are placed by.
    pub name: String,
    /// The machine the pin binds.
    pub machine: String,
}

/// One session's state as Home's directory row holds it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionDiagnostics {
    /// Session id.
    pub session: String,
    /// Owning tree id.
    pub tree_id: String,
    /// The row's revision in its tree's projection stream.
    pub revision: u64,
    /// The tree's projected row as Home stores it: title, root node status,
    /// whether a turn is running, archived, runner, workspace, profile and
    /// its timestamps in milliseconds.
    pub row: Value,
    /// Home still holds a request for the tree that the tree has not
    /// acknowledged.
    pub undelivered: bool,
}

const ROW_FIELDS: [&str; 9] = [
    "title",
    "status",
    "busy",
    "archived",
    "runner",
    "workspace",
    "profile",
    "created_at",
    "updated_at",
];

impl<S: Sql> HomeTransaction<'_, S> {
    /// Home's diagnostics from its own store.
    pub fn diagnostics(&self) -> Result<HomeDiagnostics> {
        let mut sessions = Vec::new();
        for projection in self.directory()? {
            let Some(body) = projection.body else {
                continue;
            };
            let Some(tree_id) = projection.stream.src.strip_prefix("tree:") else {
                continue;
            };
            let row = ROW_FIELDS
                .iter()
                .filter_map(|field| Some(((*field).to_owned(), body.get(field)?.clone())))
                .collect();
            sessions.push(SessionDiagnostics {
                session: body
                    .get("session")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                tree_id: tree_id.to_owned(),
                revision: projection.revision,
                row: Value::Object(row),
                undelivered: self.has_pending_tree_outbox(tree_id)?,
            });
        }
        Ok(HomeDiagnostics {
            settings_revision: self.settings()?.revision,
            runners: self
                .runner_pins()?
                .into_iter()
                .map(|(name, pin)| RunnerDiagnostics {
                    name,
                    machine: pin.machine,
                })
                .collect(),
            sessions,
        })
    }
}
