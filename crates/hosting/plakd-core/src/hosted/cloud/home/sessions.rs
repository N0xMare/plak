mod profile;

use plakd_wire_types::wire::{AccountChoice, CreationModel, RunnerLabel};
use serde::{Deserialize, Serialize};

use super::super::runner::workspace::WorkspaceVerdict;
use super::super::sql::Bind::{I64, Text, U64};
use super::super::sql::Sql;
use super::super::tree::{
    ControlReply, CreateTree, CreateTreeReceipt, ForkSource, HistorySeed, RootAccountRefused,
    RootAccountRequest, TopologyReply, TreeProfile, TreeRequest,
};
use super::super::{Acknowledgement, Error, Expectations, Receipt, Result, Settlement};
use super::{HomeTransaction, IngressIdentity, SessionPlace};
use crate::hosted::line_settings::default_profile_name;
use crate::{hosted::sessions::RunnerDisplay, orchestration::protocol::TopologyErrorCode};

/// Placement selected for a new hosted session. W15 translates wire requests
/// into this input after checking unsupported options.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewSession {
    /// Unique UUID drawn by the client once for this action.
    pub request_id: String,
    /// Explicit runner name and paired machine identity.
    pub runner: RunnerLabel,
    /// Absolute workspace path on the runner.
    pub workspace: String,
    /// Exact profile name, or the default.
    pub profile: Option<String>,
    /// Root template in place of the default profile's root; the default
    /// profile's working set still applies. Not combined with `profile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Root-only account and model. Not combined with `profile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<CreationModel>,
    /// One account per provider kind, for every template of that kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountChoice>,
    /// The project to start in. Home then finds the workspace, so
    /// `workspace` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl NewSession {
    /// Check the request identity and placement without opening the store.
    #[must_use]
    pub fn valid(&self) -> bool {
        let workspace = match &self.project {
            Some(project) if request_uuid(project) && self.workspace.is_empty() => "/",
            Some(_) => return false,
            None => &self.workspace,
        };
        self.placement(workspace).is_some()
            && (self.profile.is_none() || (self.template.is_none() && self.model.is_none()))
    }

    fn placement(&self, workspace: &str) -> Option<RunnerDisplay> {
        let runner = RunnerDisplay {
            name: self.runner.name.clone(),
            runner_id: self.runner.runner_id.clone(),
            workspace_root: workspace.into(),
            workspace_cwd: workspace.into(),
        };
        (request_uuid(&self.request_id) && runner.name != "local" && runner.validate().is_ok())
            .then_some(runner)
    }
}

/// A fork of an idle session into a new one. The host reads `source` from
/// the source Tree and `history_digest` from its root line's export; a
/// client supplies only the ids and the optional account.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForkSession {
    /// Client UUID for this fork action; it decides the new session.
    pub request_id: String,
    /// The source session's tree.
    pub tree_id: String,
    /// The account the client expects the fork to keep, if it named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The source root's head and frozen binding.
    pub source: ForkSource,
    /// The source line's seed commitment for that head.
    pub history_digest: String,
}

impl ForkSession {
    /// Check the identities and the commitment's shape.
    #[must_use]
    pub fn valid(&self) -> bool {
        request_uuid(&self.request_id)
            && request_uuid(&self.tree_id)
            && self.history_digest.len() == 64
            && self
                .history_digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

/// The durable result for a client's creation request.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionCreation {
    /// The ID is reserved but the Tree has not acknowledged its genesis.
    Pending {
        /// Stable Tree id reserved for this request.
        tree_id: String,
    },
    /// Tree genesis was acknowledged.
    Created {
        /// Owning Tree id.
        tree_id: String,
        /// Created product session id.
        session_id: String,
    },
    /// Creation was refused by Home or settled with a Tree refusal.
    Refused {
        /// Machine-readable Tree refusal, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<TopologyErrorCode>,
        /// Tree's explanation, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

impl SessionCreation {
    pub(super) const REFUSED: Self = Self::Refused {
        code: None,
        message: None,
    };
}

/// An exact-turn stop request, supplied by the hosted wire dispatcher.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StopSession {
    /// UUID identifying this action across retries.
    pub request_id: String,
    /// Owning Tree id, without the object-name prefix.
    pub tree_id: String,
    /// Exact turn observed by the caller.
    pub turn: String,
}

impl StopSession {
    /// Check the request and target identifiers without opening the store.
    #[must_use]
    pub fn valid(&self) -> bool {
        request_uuid(&self.request_id)
            && request_uuid(&self.tree_id)
            && !self.turn.trim().is_empty()
            && self.turn.len() <= 128
    }
}

/// Durable status of the request to interrupt the root, not the turn outcome.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionStop {
    /// Waiting for the Tree's receipt.
    Pending,
    /// A new draft entered the durable Home outbox on this attempt.
    Reserved,
    /// Receipt from the Tree.
    Settled {
        /// Outcome of the interrupt request.
        outcome: ControlReply,
    },
    /// Tree refused the exact-turn interrupt without sending a Line command.
    Rejected {
        /// Machine-readable Tree refusal.
        code: TopologyErrorCode,
        /// Tree's explanation of the refusal.
        message: String,
    },
    /// Tree did not change the root's account or its continue.
    AccountRefused {
        /// The reason the client is given.
        reason: plakd_wire_types::AccountChoiceRefusal,
    },
    /// Home or the stream fence refused the request.
    Refused,
    /// The same operation ID already binds a different request.
    Conflict,
    /// The registry cannot admit any more identities without forgetting replay fences.
    Full,
}

pub(super) const CONTROL_LIMIT: usize = 100_000;

/// Submission delivery mode from the browser composer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitMode {
    /// Idle submit — start a new root turn.
    #[default]
    Prompt,
    /// Busy submit — queue for FIFO delivery when the active turn ends.
    FollowUp,
    /// Busy send-now — steer the exact running root turn.
    Steer,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde requires a borrowed predicate"
)]
fn is_default_submit_mode(mode: &SubmitMode) -> bool {
    *mode == SubmitMode::Prompt
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde requires a borrowed predicate"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// A prompt, follow-up, or steer submission to the hosted root, keyed by the client's draft UUID.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitSession {
    /// Immutable submission and delivery identity.
    pub request_id: String,
    /// Owning tree.
    pub tree_id: String,
    /// The user's own text; empty for a message with only images, whose chips
    /// the projection adds to its row.
    pub text: String,
    /// Delivery mode: idle prompt, queued follow-up, or mid-turn steer.
    #[serde(default, skip_serializing_if = "is_default_submit_mode")]
    pub mode: SubmitMode,
    /// Active turn observed by the caller when steering or queueing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_turn_id: Option<String>,
    /// True when validated image attachments were staged in Home under `request_id`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_images: bool,
    /// Optional content digest over attached images, folded into the replay fence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images_digest: Option<String>,
    /// Whether mail to the root was urgent, whose `mode` follows from what
    /// the root does as it arrives; none for a submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<bool>,
}

/// Replay-fence projection of `SubmitSession` excluding server-derived `target_turn_id`,
/// keeping pre-deploy prompt digests byte-identical.
#[derive(Serialize)]
struct SubmitFence<'a> {
    request_id: &'a str,
    tree_id: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "is_default_submit_mode")]
    mode: SubmitMode,
    #[serde(skip_serializing_if = "is_false")]
    has_images: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    images_digest: Option<&'a str>,
}

impl SubmitSession {
    /// Validate the identity, target and supported text payload.
    pub fn valid(&self) -> bool {
        let target_ok = match self.mode {
            SubmitMode::Prompt => self.target_turn_id.is_none(),
            SubmitMode::FollowUp => self
                .target_turn_id
                .as_deref()
                .is_none_or(|turn| !turn.trim().is_empty() && turn.len() <= 128),
            SubmitMode::Steer => self
                .target_turn_id
                .as_deref()
                .is_some_and(|turn| !turn.trim().is_empty() && turn.len() <= 128),
        };
        request_uuid(&self.request_id)
            && request_uuid(&self.tree_id)
            && target_ok
            && (self.has_images || !self.text.trim().is_empty())
            && self.text.len() <= 256 * 1024
    }
}

/// An operator's exact topology close, routed from its attachment.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CloseNode {
    /// Connection-bound operation UUID.
    pub request_id: String,
    /// Owning tree.
    pub tree_id: String,
    /// The attached node.
    pub caller: String,
    /// The selected node.
    pub target: String,
}

impl CloseNode {
    /// Validate both node addresses and the request identity.
    pub fn valid(&self) -> bool {
        use crate::hosted::sessions::SessionNode;
        request_uuid(&self.request_id)
            && request_uuid(&self.tree_id)
            && SessionNode::parse(&self.tree_id, &self.caller).is_ok()
            && SessionNode::parse(&self.tree_id, &self.target).is_ok()
    }
}

/// The user's message to a sub-agent.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MessageNode {
    /// The client's id of the message, which a device repeats when it sends
    /// the message again.
    pub request_id: String,
    /// Owning tree.
    pub tree_id: String,
    /// The sub-agent.
    pub target: String,
    /// The user's words.
    pub text: String,
}

impl MessageNode {
    /// Validate the identities and the text.
    pub fn valid(&self) -> bool {
        request_uuid(&self.request_id)
            && request_uuid(&self.tree_id)
            && crate::hosted::sessions::SessionNode::parse(&self.tree_id, &self.target).is_ok()
            && !self.text.trim().is_empty()
            && self.text.len() <= 256 * 1024
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CreateReply {
    Created(CreateTreeReceipt),
    Topology(TopologyReply),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum InterruptReply {
    Control(ControlReply),
    Account(RootAccountRefused),
    Topology(TopologyReply),
}

pub(super) fn request_uuid(request_id: &str) -> bool {
    uuid::Uuid::parse_str(request_id).is_ok_and(|id| !id.is_nil() && id.to_string() == request_id)
}

/// The creation refusal for a runner's verdict on a workspace, or `None`
/// when the runner admitted it or was not asked. It names the verdict and
/// the correction the runner link kept, never the submitted path (spec 04 §5).
pub(super) fn workspace_refusal(
    runner: &str,
    verdict: &WorkspaceVerdict,
) -> Result<Option<SessionCreation>> {
    let WorkspaceVerdict::Refused { refusal, canonical } = verdict else {
        return Ok(None);
    };
    let kind = serde_json::to_value(refusal)?;
    let resubmit = canonical
        .as_deref()
        .map(|canonical| format!("; resubmit it as `{canonical}`"))
        .unwrap_or_default();
    Ok(Some(SessionCreation::Refused {
        code: None,
        message: Some(format!(
            "runner `{runner}` refused the workspace: {}{resubmit}",
            kind.as_str().unwrap_or("refused")
        )),
    }))
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Reserve IDs and enqueue Tree creation atomically. Replays return the
    /// same pending or settled result; differing inputs cannot reuse an ID.
    /// A fresh request is refused when the runner refused its workspace:
    /// `place` was read before this transaction.
    pub fn new_session(
        &self,
        identity: &IngressIdentity,
        request: &NewSession,
        place: &SessionPlace,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        if !request.valid() {
            return Ok(SessionCreation::REFUSED);
        }
        let settings = self.settings()?;
        if !settings.allows(identity, now) {
            return Ok(SessionCreation::REFUSED);
        }
        let tx = self.object.sql();
        let input = serde_json::to_string(&(&identity.principal, request))?;
        if let Some(recorded) = self.recorded_creation(&request.request_id, &input)? {
            return Ok(recorded);
        }
        if self
            .runner_pin(&request.runner.name)?
            .is_none_or(|pin| request.runner.runner_id != pin.machine)
        {
            return Ok(SessionCreation::REFUSED);
        }
        let refused = |message: String| {
            Ok(SessionCreation::Refused {
                code: None,
                message: Some(message),
            })
        };
        let (workspace, verdict, main, project, clone) = match place {
            SessionPlace::At {
                workspace,
                verdict,
                main,
                project,
                clone,
            } => (workspace, verdict, main, project.as_deref(), *clone),
            SessionPlace::Refused(reason) => return refused(reason.clone()),
        };
        let Some(runner) = request.placement(workspace) else {
            return Ok(SessionCreation::REFUSED);
        };
        if let Some(refused) = workspace_refusal(&runner.name, verdict)? {
            return Ok(refused);
        }
        if let Some(project) = project
            && self.project(&project.id)?.as_ref() != Some(project)
        {
            return refused("the project changed while the session started; try again".to_owned());
        }
        let profile = request.profile.as_deref().or_else(|| {
            project
                .filter(|_| request.template.is_none() && request.model.is_none())
                .and_then(|project| project.profile.as_deref())
        });
        let Some(document) = settings.document else {
            return Ok(SessionCreation::REFUSED);
        };
        let (epoch, composition) =
            match profile::freeze_profile(&document, request, profile, &runner.name) {
                Ok(frozen) => frozen,
                Err(error) => {
                    return Ok(SessionCreation::Refused {
                        code: Some(TopologyErrorCode::SchemaMismatch),
                        message: Some(error.to_string()),
                    });
                }
            };
        let tree_id = candidate_tree_id.to_owned();
        if let Some(main) = main {
            let cloning = project.filter(|_| clone).map(|project| project.id.as_str());
            self.keep_folder(&tree_id, main, cloning)?;
        }
        tx.run(
            "INSERT INTO home_new_session(request_id,request,tree_id,settings_revision) VALUES(?1,?2,?3,?4)",
            &[Text(&request.request_id), Text(&input), Text(&tree_id), U64(settings.revision)],
        )?;
        self.object.enqueue(
            &format!("tree:{tree_id}"),
            &request.request_id,
            Expectations::default(),
            now,
            |_| {
                Ok(serde_json::to_value(TreeRequest::CreateTree(Box::new(
                    CreateTree {
                        home_id: self.home_id.to_owned(),
                        tree_id: tree_id.clone(),
                        session_id: candidate_session_id.to_owned(),
                        settings_revision: settings.revision,
                        runner,
                        profile: TreeProfile {
                            // The directory row shows what the session was
                            // created from: its profile, its root template,
                            // or else the default's name.
                            name: profile
                                .map(str::to_owned)
                                .or_else(|| request.template.clone())
                                .or_else(|| default_profile_name(&document).map(str::to_owned)),
                            epoch,
                            composition,
                        },
                        seed: None,
                        imported_rows: Vec::new(),
                        clone: project
                            .filter(|_| clone)
                            .map(|project| project.repository.clone()),
                    },
                )))?)
            },
        )?;
        Ok(SessionCreation::Pending { tree_id })
    }

    /// The settled or pending result of an earlier creation under
    /// `request_id`, a refusal when that id binds other input or a control
    /// request, or `None` for a fresh id.
    pub(super) fn recorded_creation(
        &self,
        request_id: &str,
        input: &str,
    ) -> Result<Option<SessionCreation>> {
        let tx = self.object.sql();
        let recorded = tx.optional(
            "SELECT request,tree_id,result FROM home_new_session WHERE request_id=?1",
            &[Text(request_id)],
            |row| {
                Ok((
                    row.text(0)?.to_owned(),
                    row.text(1)?.to_owned(),
                    if row.is_null(2)? {
                        None
                    } else {
                        Some(row.text(2)?.to_owned())
                    },
                ))
            },
        )?;
        if let Some((previous, tree_id, result)) = recorded {
            if previous != input {
                return Ok(Some(SessionCreation::REFUSED));
            }
            return Ok(Some(match result {
                Some(result) => serde_json::from_str(&result)?,
                None => SessionCreation::Pending { tree_id },
            }));
        }
        let control = tx.optional(
            "SELECT request_id FROM home_stop_session WHERE request_id=?1",
            &[Text(request_id)],
            |_| Ok(()),
        )?;
        Ok(control.map(|()| SessionCreation::REFUSED))
    }

    /// Fork an idle session: create a new session on the source's runner,
    /// workspace and frozen binding whose root line starts from the source
    /// root's history. Replays answer by request id alone, so a retry after
    /// the source moved on answers the fork it already made.
    pub fn fork(
        &self,
        identity: &IngressIdentity,
        request: &ForkSession,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        if !request.valid() {
            return Ok(SessionCreation::REFUSED);
        }
        let settings = self.settings()?;
        if !settings.allows(identity, now) {
            return Ok(SessionCreation::REFUSED);
        }
        let input = serde_json::to_string(&(
            &identity.principal,
            "fork",
            &request.request_id,
            &request.tree_id,
            &request.account,
        ))?;
        if let Some(recorded) = self.recorded_creation(&request.request_id, &input)? {
            return Ok(recorded);
        }
        let source = &request.source;
        if !self.owns_tree(&request.tree_id)?
            || self
                .runner_pin(&source.runner.name)?
                .is_none_or(|pin| source.runner.runner_id != pin.machine)
            || self.settings_at(source.settings_revision)?.is_none()
        {
            return Ok(SessionCreation::REFUSED);
        }
        if request
            .account
            .as_deref()
            .is_some_and(|account| account != source.profile.epoch.root_account)
        {
            return Ok(SessionCreation::Refused {
                code: Some(TopologyErrorCode::SchemaMismatch),
                message: Some("a fork keeps its source's account".to_owned()),
            });
        }
        self.copy_folder(&request.tree_id, candidate_tree_id)?;
        self.reserve_seeded(
            &request.request_id,
            &input,
            source,
            &request.history_digest,
            candidate_tree_id,
            candidate_session_id,
            now,
        )
    }

    /// Reserve `request_id` and enqueue a tree on `source`'s runner,
    /// workspace and frozen binding whose root line starts from the history
    /// `source` names, admitted only under `history_digest`.
    pub(super) fn reserve_seeded(
        &self,
        request_id: &str,
        input: &str,
        source: &ForkSource,
        history_digest: &str,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        let tree_id = candidate_tree_id.to_owned();
        self.object.sql().run(
            "INSERT INTO home_new_session(request_id,request,tree_id,settings_revision) VALUES(?1,?2,?3,?4)",
            &[
                Text(request_id),
                Text(input),
                Text(&tree_id),
                U64(source.settings_revision),
            ],
        )?;
        self.object.enqueue(
            &format!("tree:{tree_id}"),
            request_id,
            Expectations::default(),
            now,
            |_| {
                Ok(serde_json::to_value(TreeRequest::CreateTree(Box::new(
                    CreateTree {
                        home_id: self.home_id.to_owned(),
                        tree_id: tree_id.clone(),
                        session_id: candidate_session_id.to_owned(),
                        settings_revision: source.settings_revision,
                        runner: source.runner.clone(),
                        profile: source.profile.clone(),
                        seed: Some(HistorySeed {
                            source_line: source.source_line.clone(),
                            source_head: source.source_head.clone(),
                            history_digest: history_digest.to_owned(),
                            moved: None,
                        }),
                        imported_rows: source.imported_rows.clone(),
                        clone: None,
                    },
                )))?)
            },
        )?;
        Ok(SessionCreation::Pending { tree_id })
    }

    /// Enqueue an exact-turn interrupt for a Tree registered in this Home.
    pub fn stop_session(
        &self,
        identity: &IngressIdentity,
        request: &StopSession,
        now: i64,
    ) -> Result<SessionStop> {
        if !request.valid() {
            return Ok(SessionStop::Refused);
        }
        self.control(
            identity,
            &request.request_id,
            &request.tree_id,
            request,
            now,
            false,
            || TreeRequest::InterruptRoot {
                turn: request.turn.clone(),
            },
        )
    }

    /// Submit a prompt, follow-up, or mid-turn steer with image payloads staged inside the
    /// same reservation transaction (never before replay-fence or ownership checks).
    pub fn submit_session_with_images(
        &self,
        identity: &IngressIdentity,
        request: &SubmitSession,
        images: &[super::StagedImageInput],
        now: i64,
    ) -> Result<SessionStop> {
        use crate::hosted::sessions::projector::{Submission, SubmissionKind};
        if !request.valid() {
            return Ok(SessionStop::Refused);
        }
        let computed_digest = super::lifecycle::images_digest(images);
        let fence_digest = computed_digest
            .as_deref()
            .or(request.images_digest.as_deref());
        // The same mail sent again can find the root at work or idle again.
        let other = request.mail.map(|urgent| match request.mode {
            SubmitMode::Prompt if urgent => SubmitMode::Steer,
            SubmitMode::Prompt => SubmitMode::FollowUp,
            SubmitMode::FollowUp | SubmitMode::Steer => SubmitMode::Prompt,
        });
        let fences: Vec<_> = [Some(request.mode), other]
            .into_iter()
            .flatten()
            .map(|mode| SubmitFence {
                request_id: &request.request_id,
                tree_id: &request.tree_id,
                text: &request.text,
                mode,
                has_images: request.has_images || !images.is_empty(),
                images_digest: fence_digest,
            })
            .collect();
        let (kind, target_turn_id) = match request.mode {
            SubmitMode::Prompt => (SubmissionKind::RootStart, None),
            SubmitMode::FollowUp => (
                SubmissionKind::RootStart,
                Some(
                    request
                        .target_turn_id
                        .clone()
                        .unwrap_or_else(|| "queue".to_owned()),
                ),
            ),
            SubmitMode::Steer => (SubmissionKind::SendNowSteer, request.target_turn_id.clone()),
        };
        self.control_with_images(
            identity,
            &request.request_id,
            &request.tree_id,
            &fences,
            now,
            true,
            if images.is_empty() {
                None
            } else {
                Some(images)
            },
            || TreeRequest::Submit {
                submission: Submission {
                    command_id: request.request_id.clone(),
                    kind,
                    queue_item_id: request.request_id.clone(),
                    queue_item_revision: 1,
                    target_turn_id,
                    canonical_command: request.text.clone(),
                    submitted_at_ms: now.max(0).unsigned_abs(),
                },
            },
        )
    }

    fn control(
        &self,
        identity: &IngressIdentity,
        msg_id: &str,
        tree_id: &str,
        request: &impl Serialize,
        now: i64,
        draft: bool,
        effect: impl FnOnce() -> TreeRequest,
    ) -> Result<SessionStop> {
        let requests = std::slice::from_ref(request);
        self.control_with_images(
            identity, msg_id, tree_id, requests, now, draft, None, effect,
        )
    }

    /// Reserves `msg_id` for the first of `requests`, or answers what became
    /// of it when it was sent before, as any of them. A `draft`, the user's
    /// own words, is known for as long as its session exists.
    fn control_with_images(
        &self,
        identity: &IngressIdentity,
        msg_id: &str,
        tree_id: &str,
        requests: &[impl Serialize],
        now: i64,
        draft: bool,
        images: Option<&[super::StagedImageInput]>,
        effect: impl FnOnce() -> TreeRequest,
    ) -> Result<SessionStop> {
        if !self.allows(identity, now)? {
            return Ok(SessionStop::Refused);
        }
        let tx = self.object.sql();
        let mut inputs = Vec::with_capacity(requests.len());
        for request in requests {
            let input = serde_json::to_string(&(&identity.principal, request))?;
            inputs.push(if draft {
                // The Tree and its outbox own the text; Home only needs the
                // replay fence. It names the tree, which drops it, and its
                // images, when it is deleted.
                let digest = crate::hosted::sessions::digest_parts(&["home-draft", &input]);
                format!("tree:{tree_id}:{digest}")
            } else {
                input
            });
        }
        if let Some((previous, result)) = tx.optional(
            "SELECT request,result FROM home_stop_session WHERE request_id=?1",
            &[Text(msg_id)],
            |row| {
                Ok((
                    row.text(0)?.to_owned(),
                    if row.is_null(1)? {
                        None
                    } else {
                        Some(row.text(1)?.to_owned())
                    },
                ))
            },
        )? {
            // Older fences stored only the digest.
            let owned = format!("tree:{tree_id}:{previous}");
            if inputs.contains(&owned) {
                tx.run(
                    "UPDATE home_stop_session SET request=?2 WHERE request_id=?1",
                    &[Text(msg_id), Text(&owned)],
                )?;
            } else if !inputs.contains(&previous) {
                return Ok(SessionStop::Conflict);
            }
            return match result {
                Some(result) => Ok(serde_json::from_str(&result)?),
                None => Ok(SessionStop::Pending),
            };
        }
        if tx
            .optional(
                "SELECT request_id FROM home_new_session WHERE request_id=?1",
                &[Text(msg_id)],
                |_| Ok(()),
            )?
            .is_some()
        {
            return Ok(SessionStop::Conflict);
        }
        if !self.owns_tree(tree_id)?
            || draft
                && self
                    .session_override(tree_id)?
                    .is_some_and(|session| session.archived)
        {
            return Ok(SessionStop::Refused);
        }
        super::lifecycle::prune_controls(tx, now)?;
        // Those settled within the replay window and those still on their way.
        if tx
            .optional(
                "SELECT 'present' FROM (SELECT settled_at FROM home_stop_session
                 WHERE settled_at IS NOT NULL
                 UNION ALL SELECT seq FROM object_protocol_outbox) LIMIT 1 OFFSET ?1",
                &[I64(
                    i64::try_from(CONTROL_LIMIT - 1).map_err(|_| Error::CounterExhausted)?
                )],
                |_| Ok(()),
            )?
            .is_some()
        {
            return Ok(SessionStop::Full);
        }
        if let Some(images) = images
            && !self.stage_command_images_for_submit(msg_id, images, now)?
        {
            return Ok(SessionStop::Refused);
        }
        tx.run(
            "INSERT INTO home_stop_session(request_id,request) VALUES(?1,?2)",
            &[Text(msg_id), Text(&inputs[0])],
        )?;
        self.object.enqueue(
            &format!("tree:{tree_id}"),
            msg_id,
            Expectations::default(),
            now,
            |_| Ok(serde_json::to_value(effect())?),
        )?;
        Ok(if draft {
            SessionStop::Reserved
        } else {
            SessionStop::Pending
        })
    }

    /// Route topology close through the same durable outbox and Tree grant check.
    pub fn close_node(
        &self,
        identity: &IngressIdentity,
        request: &CloseNode,
        now: i64,
    ) -> Result<SessionStop> {
        if !request.valid() {
            return Ok(SessionStop::Refused);
        }
        self.control(
            identity,
            &request.request_id,
            &request.tree_id,
            request,
            now,
            false,
            || TreeRequest::CloseNode {
                caller: request.caller.clone(),
                target: request.target.clone(),
            },
        )
    }

    /// Route an operator's interrupt of one node through the same outbox and
    /// Tree grant check as a close.
    pub fn interrupt_node(
        &self,
        identity: &IngressIdentity,
        request: &CloseNode,
        now: i64,
    ) -> Result<SessionStop> {
        if !request.valid() {
            return Ok(SessionStop::Refused);
        }
        self.control(
            identity,
            &request.request_id,
            &request.tree_id,
            &("interrupt", request),
            now,
            false,
            || TreeRequest::InterruptNode {
                caller: request.caller.clone(),
                target: request.target.clone(),
            },
        )
    }

    /// Route the user's message to a sub-agent. Like a prompt, its id names it
    /// across connections, and the Tree takes a tree's messages in the order
    /// Home did.
    pub fn message_node(
        &self,
        identity: &IngressIdentity,
        request: &MessageNode,
        now: i64,
    ) -> Result<SessionStop> {
        if !request.valid() {
            return Ok(SessionStop::Refused);
        }
        self.control(
            identity,
            &request.request_id,
            &request.tree_id,
            &("message", request),
            now,
            true,
            || TreeRequest::MessageNode {
                target: request.target.clone(),
                text: request.text.clone(),
                sent_at_ms: now.max(0).unsigned_abs(),
            },
        )
    }

    /// Route host stop-all from the attached root; `target` names the root.
    pub fn stop_all(
        &self,
        identity: &IngressIdentity,
        request: &CloseNode,
        now: i64,
    ) -> Result<SessionStop> {
        if !request.valid() || request.caller != request.target {
            return Ok(SessionStop::Refused);
        }
        self.control(
            identity,
            &request.request_id,
            &request.tree_id,
            &("stop_all", request),
            now,
            false,
            || TreeRequest::StopAll {
                caller: request.caller.clone(),
            },
        )
    }

    /// Route a request about the root's account through the same outbox.
    pub fn root_account(
        &self,
        identity: &IngressIdentity,
        id: &str,
        tree: &str,
        request: &RootAccountRequest,
        now: i64,
    ) -> Result<SessionStop> {
        let sent_before = self
            .object
            .sql()
            .optional(
                "SELECT request_id FROM home_stop_session WHERE request_id=?1",
                &[Text(id)],
                |_| Ok(()),
            )?
            .is_some();
        if !sent_before
            && !matches!(request, RootAccountRequest::CancelContinue { .. })
            && self.session_override(tree)?.is_some_and(|ov| ov.archived)
        {
            return Ok(SessionStop::AccountRefused {
                reason: plakd_wire_types::AccountChoiceRefusal::Failed {
                    reason: "the session is archived".to_owned(),
                },
            });
        }
        self.control(
            identity,
            id,
            tree,
            &("root_account", tree, request),
            now,
            false,
            || TreeRequest::RootAccount(request.clone()),
        )
    }

    /// Only route browser operations to a non-deleted tree already registered in Home.
    pub fn owns_tree(&self, tree_id: &str) -> Result<bool> {
        if self.tree_deleted(tree_id)? {
            return Ok(false);
        }
        let tx = self.object.sql();
        let known = tx.optional(
            "SELECT result FROM home_new_session WHERE tree_id=?1 AND result IS NOT NULL",
            &[Text(tree_id)],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        if let Some(known) = known {
            return Ok(matches!(
                serde_json::from_str(&known)?,
                SessionCreation::Created { .. }
            ));
        }
        Ok(tx
            .optional(
                "SELECT tree FROM home_directory WHERE tree=?1 AND row IS NOT NULL",
                &[Text(&format!("tree:{tree_id}"))],
                |_| Ok(()),
            )?
            .is_some())
    }

    /// Commit a typed Tree receipt and remove its outbox row atomically.
    /// Also reports whether an invalid applied reply was settled as a refusal.
    pub fn settle_delivery(&self, receipt: &Receipt, now: i64) -> Result<(Acknowledgement, bool)> {
        let mut invalid_applied = false;
        let acknowledgement = self.object
            .acknowledge(receipt, now, |operation, envelope, receipt| {
                let (statement, result) = match serde_json::from_value(envelope.body.clone())? {
                    TreeRequest::CreateTree(seed) => {
                        let tree_id = seed.tree_id;
                        let result = match &receipt.settlement {
                            Settlement::Applied(body) => match CreateReply::deserialize(body) {
                                Ok(CreateReply::Created(CreateTreeReceipt::Created)) => {
                                    SessionCreation::Created {
                                        tree_id: tree_id.clone(),
                                        session_id: seed.session_id,
                                    }
                                }
                                Ok(CreateReply::Topology(TopologyReply::Refused { code, message })) => {
                                    SessionCreation::Refused {
                                        code: Some(code),
                                        message: Some(message),
                                    }
                                }
                                _ => {
                                    invalid_applied = true;
                                    SessionCreation::REFUSED
                                }
                            },
                            _ => SessionCreation::REFUSED,
                        };
                        if matches!(result, SessionCreation::Refused { .. }) {
                            self.release_import(&tree_id)?;
                            self.object.sql().run(
                                "DELETE FROM home_session_folder WHERE tree=?1",
                                &[Text(&tree_id)],
                            )?;
                        }
                        (
                            "UPDATE home_new_session SET result=CASE WHEN json_extract(?1,'$.kind')='refused'
                             THEN json_set(?1,'$.settled_at',?3) ELSE ?1 END
                             WHERE request_id=?2 AND result IS NULL",
                            serde_json::to_string(&result)?,
                        )
                    }
                    TreeRequest::Submit { submission } => {
                        let result = match &receipt.settlement {
                            Settlement::Applied(body) if body.as_str() == Some(&submission.command_id) =>
                                SessionStop::Settled { outcome: ControlReply::Accepted },
                            Settlement::Applied(body) => {
                                if let Ok(TopologyReply::Refused { code, message }) = TopologyReply::deserialize(body) {
                                    SessionStop::Rejected { code, message }
                                } else {
                                    invalid_applied = true;
                                    SessionStop::Refused
                                }
                            },
                            _ => SessionStop::Refused,
                        };
                        if !matches!(
                            result,
                            SessionStop::Settled {
                                outcome: ControlReply::Accepted
                            }
                        ) {
                            self.delete_command_images(&submission.command_id)?;
                        }
                        (
                            "UPDATE home_stop_session SET result=?1,settled_at=?3
                             WHERE request_id=?2 AND result IS NULL",
                            serde_json::to_string(&result)?,
                        )
                    }
                    TreeRequest::InterruptRoot { .. }
                    | TreeRequest::CloseNode { .. }
                    | TreeRequest::InterruptNode { .. }
                    | TreeRequest::MessageNode { .. }
                    | TreeRequest::RootAccount(_)
                    | TreeRequest::StopAll { .. } => {
                        let result = match &receipt.settlement {
                            Settlement::Applied(body) => match InterruptReply::deserialize(body) {
                                Ok(InterruptReply::Control(outcome)) => SessionStop::Settled { outcome },
                                Ok(InterruptReply::Account(refused)) => SessionStop::AccountRefused {
                                    reason: refused.account_refused,
                                },
                                Ok(InterruptReply::Topology(TopologyReply::Refused { code, message })) => {
                                    SessionStop::Rejected { code, message }
                                }
                                _ => {
                                    invalid_applied = true;
                                    SessionStop::Refused
                                }
                            },
                            _ => SessionStop::Refused,
                        };
                        (
                            "UPDATE home_stop_session SET result=?1,settled_at=?3
                             WHERE request_id=?2 AND result IS NULL",
                            serde_json::to_string(&result)?,
                        )
                    }
                    _ => return Err(Error::Protocol("unexpected Home delivery")),
                };
                let binds = [Text(&result), Text(&envelope.msg_id), I64(now)];
                let changed = operation.sql().run(statement, &binds)?;
                if changed != 1 {
                    return Err(Error::Protocol("missing pending Home delivery"));
                }
                Ok(())
            })?;
        if acknowledgement == Acknowledgement::Settled {
            self.delivery_settled(&receipt.stream.dst)?;
        }
        Ok((acknowledgement, invalid_applied))
    }
}
