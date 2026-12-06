mod profile;

use plakous_host_protocol::wire::RunnerLabel;
use serde::{Deserialize, Serialize};

use super::super::sql::Bind::{Text, U64};
use super::super::sql::Sql;
use super::super::tree::{CreateTree, CreateTreeReceipt, TreeProfile, TreeRequest};
use super::super::{Acknowledgement, Error, Expectations, Receipt, Result, Settlement};
use super::{HomeTransaction, IngressIdentity};
use crate::hosted::sessions::RunnerDisplay;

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
    Refused,
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Reserve IDs and enqueue Tree creation atomically. Replays return the
    /// same pending or settled result; differing inputs cannot reuse an ID.
    pub fn new_session(
        &self,
        identity: &IngressIdentity,
        request: &NewSession,
        candidate_tree_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        let uuid = uuid::Uuid::parse_str(&request.request_id)
            .ok()
            .filter(|id| id.to_string() == request.request_id && !id.is_nil());
        let settings = self.settings()?;
        if uuid.is_none() || !settings.allows(identity, now) {
            return Ok(SessionCreation::Refused);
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
                return Ok(SessionCreation::Refused);
            }
            return if let Some(result) = result {
                Ok(serde_json::from_str(&result)?)
            } else {
                Ok(SessionCreation::Pending { tree_id })
            };
        }

        let runner = RunnerDisplay {
            name: request.runner.name.clone(),
            runner_id: request.runner.runner_id.clone(),
            workspace_root: request.workspace.clone().into(),
            workspace_cwd: request.workspace.clone().into(),
        };
        if runner.validate().is_err()
            || runner.name == "local"
            || !self
                .runner_pin(&runner.name)?
                .is_some_and(|pin| runner.runner_id == pin.machine)
        {
            return Ok(SessionCreation::Refused);
        }
        let Some(document) = settings.document else {
            return Ok(SessionCreation::Refused);
        };
        let Ok((epoch, composition)) =
            profile::freeze_profile(&document, request.profile.as_deref(), &runner.name)
        else {
            return Ok(SessionCreation::Refused);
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
                        session_id: request.request_id.clone(),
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

    /// Commit a creation receipt and remove its outbox row in the same transaction.
    pub fn settle_creation(&self, receipt: &Receipt, now: i64) -> Result<Acknowledgement> {
        self.object
            .acknowledge(receipt, now, |operation, envelope, receipt| {
                let TreeRequest::CreateTree(seed) = serde_json::from_value(envelope.body.clone())?
                else {
                    return Err(Error::Protocol("not a pending create-tree intent"));
                };
                let result = match &receipt.settlement {
                    Settlement::Applied(body)
                        if serde_json::from_value::<CreateTreeReceipt>(body.clone()).is_ok() =>
                    {
                        SessionCreation::Created {
                            tree_id: seed.tree_id,
                            session_id: seed.session_id,
                        }
                    }
                    _ => SessionCreation::Refused,
                };
                let changed = operation.sql().run(
                    "UPDATE home_new_session SET result=?1 WHERE request_id=?2 AND result IS NULL",
                    &[
                        Text(&serde_json::to_string(&result)?),
                        Text(&envelope.msg_id),
                    ],
                )?;
                if changed != 1 {
                    return Err(Error::Protocol("missing pending creation receipt"));
                }
                Ok(())
            })
    }
}
