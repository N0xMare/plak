//! A project's repository cloned at session start (spec 03 §14.4): the
//! first step of the root's transcript. The root line is created once the
//! clone is there, and prompts sent before that wait for it.

use plakd_wire_types::projects::Repository;
use plakd_wire_types::vcs::{VcsCall, VcsError};
use plakd_wire_types::views::presentation::ActivityKind;
use plakd_wire_types::views::transcript::PROMPT_NOT_ADMITTED;

use super::vcs::Ran;
use super::{Database, ProductAgentTree, Result, TreeCoordinator, encode, rows, topology_error};
use crate::hosted::sessions::projector::OperatorNotice;
use crate::hosted::sessions::{NoticeScope, RunnerDisplay, ToolItem, TranscriptRow};
use crate::orchestration::protocol::NodeStatus;
use crate::orchestration::tree::intents::{VcsStageIntent, VcsStageKind};

/// The clone row's call identity, and its notice's while it runs.
const CLONE_ROW: &str = "plak:clone-repository";
/// Its notice's identity once it ended.
const CLONE_ENDED: &str = "plak:clone-repository:ended";

/// Whether the session was closed or deleted.
pub(super) fn ended(tree: &ProductAgentTree) -> Result<bool> {
    let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
    Ok(tree.teardown_since().is_some() || root.status == NodeStatus::Closed)
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Posts the clone as the first transcript row and opens its stage.
    pub(super) fn begin_clone(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        repository: &Repository,
        runner: &RunnerDisplay,
        now: i64,
    ) -> Result<()> {
        let row = ToolItem {
            wire_operation: None,
            call_id: CLONE_ROW.to_owned(),
            name: "clone_repository".to_owned(),
            exposed_name: None,
            kind: ActivityKind::Tool,
            state: "running".to_owned(),
            subject: Some(repository.as_str().to_owned()),
            detail: Some(format!(
                "into {} on {}",
                runner.workspace_root.display(),
                runner.name
            )),
            started_at_ms: Some(now.max(0).unsigned_abs()),
            finished_at_ms: None,
            parent_call_id: None,
            cell_id: None,
            wait: None,
        };
        let session = rows::root_session_id(tx, tree)?;
        let notice = OperatorNotice {
            notice_id: CLONE_ROW.to_owned(),
            anchor: 0,
            ordinal: 0,
            row: TranscriptRow::Tool(row),
            origin: None,
        };
        rows::notice(tx, &session, &notice)?;
        let call = VcsCall::Clone {
            repository: repository.clone(),
            path: runner.workspace_root.clone(),
        };
        let intent = VcsStageIntent::new(
            VcsStageKind::Clone,
            &tree.root_agent_id,
            &runner.name,
            encode(call)?,
        );
        self.begin_stage(tx, tree, &intent, now).map(drop)
    }

    /// Records how the clone ended. Its root line is created in it, unless
    /// the session was closed or deleted meanwhile; a failed one says why
    /// and holds the root, whose waiting prompts are withdrawn.
    pub(super) fn finish_clone(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        stage: &str,
        cloned: std::result::Result<(), VcsError>,
        now: i64,
    ) -> Result<()> {
        let root = tree.root_agent_id.clone();
        let session = rows::root_session_id(tx, tree)?;
        rows::update_notice(tx, &session, CLONE_ROW, CLONE_ENDED, |row| {
            if let TranscriptRow::Tool(row) = row {
                row.finished_at_ms = Some(now.max(0).unsigned_abs());
                match &cloned {
                    Ok(()) => row.state = "done".to_owned(),
                    Err(error) => {
                        row.state = "failed".to_owned();
                        row.detail = Some(error.detail.clone());
                    }
                }
            }
        })?;
        tree.hosted_transcript_changed();
        let ended = ended(tree)?;
        if cloned.is_ok() && !ended {
            return self.enqueue_create(tx, tree, &root, now);
        }
        let waiting: Vec<_> = tree
            .commands()
            .values()
            .filter(|command| command.recipient == root && command.unresolved())
            .map(|command| command.command_id.clone())
            .collect();
        self.refuse_creation(tx, tree, &root, None, stage, now)?;
        if !waiting.is_empty() && !ended {
            rows::refuse_messages(
                tx,
                &session,
                &waiting,
                TranscriptRow::error(
                    NoticeScope::Turn,
                    format!(
                        "{PROMPT_NOT_ADMITTED}: the repository was not cloned; start a new session to try again"
                    ),
                ),
            )?;
        }
        Ok(())
    }

    /// Closes a root whose clone still runs, so the session can be deleted:
    /// no line has its prompts, and none is created for it. A clone that no
    /// runner was sent is taken back with it. Answers whether there was one.
    pub(super) fn close_cloning(&self, now: i64) -> Result<bool> {
        if !self
            .store
            .inspect(|_, tree| Ok(tree.is_some_and(ProductAgentTree::cloning)))?
        {
            return Ok(false);
        }
        self.store.update_with(|tx, tree| {
            let root = tree.root_agent_id.clone();
            let commands: Vec<_> = tree
                .commands()
                .values()
                .filter(|command| command.recipient == root && command.unresolved())
                .map(|command| command.command_id.clone())
                .collect();
            for command in commands {
                tree.withdraw_command(&command);
            }
            tree.hosted_control_settled(&root, true, now.max(0).unsigned_abs());
            for (id, intent) in tree.vcs_stages() {
                if intent.stage == VcsStageKind::Clone && intent.dispatched.is_none() {
                    self.take_back_clone(tx, tree, &id, &intent, now)?;
                }
            }
            Ok(true)
        })
    }

    /// Settles a clone that no runner was sent, or proved it never ran, of a
    /// session closed meanwhile.
    pub(super) fn take_back_clone(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        intent: &VcsStageIntent,
        now: i64,
    ) -> Result<()> {
        let ran = Ran::Refused("the session was closed before its clone started".to_owned());
        self.record(tx, tree, id, intent, ran, now)
    }
}
