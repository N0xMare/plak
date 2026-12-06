mod profile;

use plakous_host_protocol::wire::RunnerLabel;
use serde::{Deserialize, Serialize};

use super::super::sql::Bind::{Text, U64};
use super::super::sql::Sql;
use super::super::tree::{
    ControlReply, CreateTree, CreateTreeReceipt, TopologyReply, TreeProfile, TreeRequest,
};
use super::super::{Acknowledgement, Error, Expectations, Receipt, Result, Settlement};
use super::{HomeTransaction, IngressIdentity};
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
}

impl NewSession {
    /// Check the request identity and placement without opening the store.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.placement().is_some()
    }

    fn placement(&self) -> Option<RunnerDisplay> {
        let runner = RunnerDisplay {
            name: self.runner.name.clone(),
            runner_id: self.runner.runner_id.clone(),
            workspace_root: self.workspace.clone().into(),
            workspace_cwd: self.workspace.clone().into(),
        };
        (request_uuid(&self.request_id) && runner.name != "local" && runner.validate().is_ok())
            .then_some(runner)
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
    const REFUSED: Self = Self::Refused {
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
    /// Home or the stream fence refused the request.
    Refused,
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
    Topology(TopologyReply),
}

fn request_uuid(request_id: &str) -> bool {
    uuid::Uuid::parse_str(request_id).is_ok_and(|id| !id.is_nil() && id.to_string() == request_id)
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Reserve IDs and enqueue Tree creation atomically. Replays return the
    /// same pending or settled result; differing inputs cannot reuse an ID.
    pub fn new_session(
        &self,
        identity: &IngressIdentity,
        request: &NewSession,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        let Some(runner) = request.placement() else {
            return Ok(SessionCreation::REFUSED);
        };
        let settings = self.settings()?;
        if !settings.allows(identity, now) {
            return Ok(SessionCreation::REFUSED);
        }
        let tx = self.object.sql();
        let input = serde_json::to_string(&(&identity.principal, request))?;
        let recorded = tx.optional(
            "SELECT request,tree_id,result FROM home_new_session WHERE request_id=?1",
            &[Text(&request.request_id)],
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
                return Ok(SessionCreation::REFUSED);
            }
            return if let Some(result) = result {
                Ok(serde_json::from_str(&result)?)
            } else {
                Ok(SessionCreation::Pending { tree_id })
            };
        }
        if tx
            .optional(
                "SELECT 1 FROM home_stop_session WHERE request_id=?1",
                &[Text(&request.request_id)],
                |_| Ok(()),
            )?
            .is_some()
        {
            return Ok(SessionCreation::REFUSED);
        }

        if self
            .runner_pin(&runner.name)?
            .is_none_or(|pin| runner.runner_id != pin.machine)
        {
            return Ok(SessionCreation::REFUSED);
        }
        let Some(document) = settings.document else {
            return Ok(SessionCreation::REFUSED);
        };
        let Ok((epoch, composition)) =
            profile::freeze_profile(&document, request.profile.as_deref(), &runner.name)
        else {
            return Ok(SessionCreation::REFUSED);
        };
        let tree_id = candidate_tree_id.to_owned();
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
                            name: request.profile.clone(),
                            epoch,
                            composition,
                        },
                        seed: None,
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
        if !request.valid() || !self.allows(identity, now)? {
            return Ok(SessionStop::Refused);
        }
        let tx = self.object.sql();
        let msg_id = &request.request_id;
        let input = serde_json::to_string(&(&identity.principal, request))?;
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
            if previous != input {
                return Ok(SessionStop::Refused);
            }
            return match result {
                Some(result) => Ok(serde_json::from_str(&result)?),
                None => Ok(SessionStop::Pending),
            };
        }
        if tx
            .optional(
                "SELECT 1 FROM home_new_session WHERE request_id=?1",
                &[Text(msg_id)],
                |_| Ok(()),
            )?
            .is_some()
        {
            return Ok(SessionStop::Refused);
        }
        let known = tx.optional(
            "SELECT result FROM home_new_session WHERE tree_id=?1 AND result IS NOT NULL",
            &[Text(&request.tree_id)],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        let Some(known) = known else {
            return Ok(SessionStop::Refused);
        };
        if !matches!(
            serde_json::from_str(&known)?,
            SessionCreation::Created { .. }
        ) {
            return Ok(SessionStop::Refused);
        }
        tx.run(
            "INSERT INTO home_stop_session(request_id,request) VALUES(?1,?2)",
            &[Text(msg_id), Text(&input)],
        )?;
        self.object.enqueue(
            &format!("tree:{}", request.tree_id),
            msg_id,
            Expectations::default(),
            now,
            |_| {
                Ok(serde_json::to_value(TreeRequest::InterruptRoot {
                    turn: request.turn.clone(),
                })?)
            },
        )?;
        Ok(SessionStop::Pending)
    }

    /// Commit a typed Tree receipt and remove its outbox row atomically.
    /// Also reports whether an invalid applied reply was settled as a refusal.
    pub fn settle_delivery(&self, receipt: &Receipt, now: i64) -> Result<(Acknowledgement, bool)> {
        let mut invalid_applied = false;
        let acknowledgement = self.object
            .acknowledge(receipt, now, |operation, envelope, receipt| {
                let (statement, result) = match serde_json::from_value(envelope.body.clone())? {
                    TreeRequest::CreateTree(seed) => {
                        let result = match &receipt.settlement {
                            Settlement::Applied(body) => match CreateReply::deserialize(body) {
                                Ok(CreateReply::Created(CreateTreeReceipt::Created)) => {
                                    SessionCreation::Created {
                                        tree_id: seed.tree_id,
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
                        (
                            "UPDATE home_new_session SET result=?1 WHERE request_id=?2 AND result IS NULL",
                            serde_json::to_string(&result)?,
                        )
                    }
                    TreeRequest::InterruptRoot { .. } => {
                        let result = match &receipt.settlement {
                            Settlement::Applied(body) => match InterruptReply::deserialize(body) {
                                Ok(InterruptReply::Control(outcome)) => SessionStop::Settled { outcome },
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
                            "UPDATE home_stop_session SET result=?1 WHERE request_id=?2 AND result IS NULL",
                            serde_json::to_string(&result)?,
                        )
                    }
                    _ => return Err(Error::Protocol("unexpected Home delivery")),
                };
                let changed = operation.sql().run(
                    statement,
                    &[Text(&result), Text(&envelope.msg_id)],
                )?;
                if changed != 1 {
                    return Err(Error::Protocol("missing pending Home delivery"));
                }
                Ok(())
            })?;
        Ok((acknowledgement, invalid_applied))
    }
}
