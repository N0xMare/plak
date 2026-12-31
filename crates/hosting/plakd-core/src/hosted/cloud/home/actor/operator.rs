use std::collections::BTreeSet;

use futures_util::future::{Either, join, select};
use plakd_wire_types::HostedSettings;
use plakd_wire_types::machines::Machines;
use serde::Serialize;
use serde_json::{Value, json};

use super::super::{SettingsUpdate, wire};
use super::{HomeActor, HomePlatform, IngressIdentity, Result};
use crate::hosted::cloud::{Error, gateway};

/// Maximum UTF-8 input size, enforced while streaming and on direct calls.
#[must_use]
pub fn body_limit(kind: &str) -> usize {
    match kind {
        "putSettings" => 1_000_000,
        "pair" | "testRunnerPin" => 4096,
        "importSession" => 32 * 1024 * 1024,
        "runnerDirectories" | "runnerFolder" => 16 * 1024,
        // Every folder path at its longest.
        "putProject" => 512 * 1024,
        "sessionRead" => 64 * 1024,
        "signIn" => plakd_wire_types::sign_in::BODY_BYTES,
        _ => 0,
    }
}

/// Only metadata is serialized. Pass body text separately for large exports, stored settings
/// (which may predate this decoder), and numbers above the JS safe range.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HomeResponse {
    /// The identity is not admitted.
    Refused,
    /// The deployment lacks the requested capability.
    Unsupported,
    /// An HTTP response for the ingress adapter.
    Http {
        /// HTTP status.
        status: u16,
        /// Serialized body, if any.
        #[serde(skip_serializing)]
        body: Option<String>,
        /// Exact decimal settings ETag.
        revision: Option<String>,
        /// Plain text rather than JSON.
        plain: bool,
    },
}

impl HomeResponse {
    pub(super) fn encoded(status: u16, value: &impl Serialize) -> Result<Self> {
        Ok(Self::Http {
            status,
            body: Some(serde_json::to_string(value)?),
            revision: None,
            plain: false,
        })
    }

    pub(super) fn empty(status: u16) -> Self {
        Self::Http {
            status,
            body: None,
            revision: None,
            plain: false,
        }
    }
    pub(super) fn json(status: u16, value: Value) -> Self {
        Self::Http {
            status,
            body: Some(value.to_string()),
            revision: None,
            plain: false,
        }
    }
    pub(super) fn document(text: String) -> Self {
        Self::Http {
            status: 200,
            body: Some(text),
            revision: None,
            plain: false,
        }
    }
    fn settings(rev: u64, body: Option<String>) -> Self {
        Self::Http {
            status: if body.is_some() { 200 } else { 204 },
            body,
            revision: Some(rev.to_string()),
            plain: false,
        }
    }
    fn invalid(reason: String) -> Self {
        Self::Http {
            status: 400,
            body: Some(reason),
            revision: None,
            plain: true,
        }
    }
}

/// The canonical decimal revision an operation's `If-Match` named.
fn expected_revision(operation: &Value) -> Option<u64> {
    let raw = operation["expectedRevision"].as_str().unwrap_or_default();
    raw.parse::<u64>().ok().filter(|n| n.to_string() == raw)
}

fn same_principals(stored: &[String], proposed: &[String]) -> bool {
    let principals = proposed.iter().collect::<BTreeSet<_>>();
    principals.len() == proposed.len() && principals == stored.iter().collect()
}

impl<P: HomePlatform> HomeActor<P> {
    /// Check before reading a streamed body, then check again on dispatch.
    pub fn authorizes(&self, identity: &IngressIdentity, admin: bool) -> Result<bool> {
        if admin {
            Ok(self.owner(identity))
        } else {
            self.allowed(identity)
        }
    }

    /// Dispatch an owner operation after rechecking the deployment identity.
    pub async fn admin(
        &self,
        identity: &IngressIdentity,
        operation: &Value,
        body: Option<String>,
    ) -> Result<HomeResponse> {
        if !self.owner(identity) {
            return Ok(HomeResponse::Refused);
        }
        let body =
            body.filter(|s| s.len() <= body_limit(operation["kind"].as_str().unwrap_or_default()));
        let name = operation["runner"].as_str().unwrap_or_default();
        match operation["kind"].as_str().unwrap_or_default() {
            "getSettings" => self.get_settings(true),
            "putSettings" => self.put_settings(true, operation, body.as_deref()),
            "gatewayStatus" => self.gateway_status(Some(false)).await,
            "refreshGatewayStatus" => self.gateway_status(Some(true)).await,
            "pair" => self.pair_runner(identity, name, body.as_deref()).await,
            "unpair" => self.unpair_runner(name),
            "testRunnerPin" => self.stage_runner_pin(name, body.as_deref()),
            "diagnostics" => self.diagnostics().await,
            "exportSession" => {
                self.export_session(operation["session"].as_str().unwrap_or_default())
                    .await
            }
            "importSession" => {
                self.import_session(identity, operation["adopt"] == true, body)
                    .await
            }
            _ => Ok(HomeResponse::empty(404)),
        }
    }

    /// Dispatch a browser operation under the current settings allowlist.
    pub async fn browser(
        &self,
        identity: &IngressIdentity,
        operation: &Value,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        if !self.allowed(identity)? {
            return Ok(HomeResponse::Refused);
        }
        let field = |name: &str| operation[name].as_str().unwrap_or_default();
        let body = body.filter(|s| s.len() <= body_limit(field("kind")));
        match field("kind") {
            "getSettings" => self.get_settings(false),
            "putSettings" => self.put_settings(false, operation, body),
            "gatewayStatus" => self.gateway_status(Some(false)).await,
            "refreshGatewayStatus" => self.gateway_status(Some(true)).await,
            "gatewayAccounts" => self.gateway_status(None).await,
            "gatewayAccount" => {
                self.gateway_account(field("account"), operation["refresh"] == true)
                    .await
            }
            "signIn" => self.sign_in(identity, field("step"), body).await,
            "runnersStatus" => {
                #[derive(Serialize)]
                struct Status {
                    checked_at: i64,
                    runners: Vec<super::runners::RunnerRow>,
                }
                let runners = self.runner_rows().await?;
                HomeResponse::encoded(
                    200,
                    &Status {
                        checked_at: self.now(),
                        runners,
                    },
                )
            }
            "machines" => HomeResponse::encoded(
                200,
                &Machines {
                    checked_at: u64::try_from(self.now()).unwrap_or_default(),
                    machines: self.machine_rows(true).await?,
                },
            ),
            "machine" => match self.machine(field("runner")).await? {
                Some(machine) => HomeResponse::encoded(200, &machine),
                None => Ok(HomeResponse::empty(404)),
            },
            "runnerDirectories" => self.runner_directories(field("runner"), body).await,
            "runnerClones" => self.runner_clones(field("runner")).await,
            "runnerFolder" => self.runner_folder(field("runner"), body).await,
            "runnerRepositories" => self.runner_repositories(field("runner")).await,
            "listProjects" => self.list_projects(),
            "putProject" => {
                self.put_project(field("project"), expected_revision(operation), body)
                    .await
            }
            "deleteProject" => self.delete_project(field("project"), expected_revision(operation)),
            "sessionRead" => Ok(self
                .session_read(field("session"), field("route"), body)
                .await),
            _ => Ok(HomeResponse::empty(404)),
        }
    }

    fn get_settings(&self, owner: bool) -> Result<HomeResponse> {
        if owner {
            let (revision, text) = self.run(|tx| tx.stored_settings())?;
            return Ok(HomeResponse::settings(
                revision,
                Some(text.unwrap_or_else(|| "null".into())),
            ));
        }
        let snapshot = self.run(|tx| tx.settings())?;
        Ok(HomeResponse::settings(
            snapshot.revision,
            Some(
                json!({"revision":snapshot.revision.to_string(),"document":snapshot.document})
                    .to_string(),
            ),
        ))
    }

    fn put_settings(
        &self,
        owner: bool,
        operation: &Value,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        let Some(expected) = expected_revision(operation) else {
            return Ok(HomeResponse::empty(428));
        };
        let Some(text) = body else {
            return Ok(HomeResponse::empty(400));
        };
        // Browser syntax errors precede CAS. Typed edits follow CAS.
        if !owner && serde_json::from_str::<serde::de::IgnoredAny>(text).is_err() {
            return Ok(HomeResponse::empty(400));
        }
        let document = serde_json::from_str::<HostedSettings>(text);
        let update = self.run(|tx| {
            let current = if owner { None } else { Some(tx.settings()?) };
            if current.as_ref().is_some_and(|s| s.revision != expected) {
                return Ok(SettingsUpdate::Stale);
            }
            let document = document.map_err(|e| Error::Operation(Box::new(e)))?;
            if let Some(snapshot) = current {
                let stored = snapshot
                    .document
                    .ok_or_else(|| Error::Operation("no settings".into()))?;
                if !same_principals(&stored.principals, &document.principals) {
                    return Err(Error::Operation(
                        "only the owner may change principals".into(),
                    ));
                }
                if stored.line_tools != document.line_tools {
                    return Err(Error::Operation(
                        "only the owner may change line_tools".into(),
                    ));
                }
            }
            tx.put_settings(expected, &document)
        });
        match update {
            Ok(SettingsUpdate::Updated { revision, removed }) => {
                self.settings_changed();
                for principal in removed {
                    self.host().close_principal_sockets(&principal);
                }
                if owner {
                    Ok(HomeResponse::settings(revision, None))
                } else {
                    self.get_settings(false)
                }
            }
            Ok(SettingsUpdate::Stale) => Ok(HomeResponse::empty(412)),
            Err(Error::Operation(e)) => Ok(HomeResponse::invalid(e.to_string())),
            Err(e) => Err(e),
        }
    }

    async fn gateway_read(&self, refresh: Option<bool>) -> gateway::GatewayStatus {
        let Some((transport, key)) = self.host().gateway_transport() else {
            return gateway::GatewayStatus::unavailable("unconfigured");
        };
        match refresh {
            Some(refresh) => {
                gateway::read_gateway_status(transport, key, || self.now(), refresh).await
            }
            None => gateway::read_gateway_accounts(transport, key, || self.now()).await,
        }
    }

    // Serialize the typed projections directly: materializing a Value would
    // reorder account fields in the browser's readiness projection.
    async fn gateway_status(&self, refresh: Option<bool>) -> Result<HomeResponse> {
        #[derive(Serialize)]
        struct Status<T> {
            #[serde(flatten)]
            body: T,
            #[serde(skip_serializing_if = "Option::is_none")]
            usage: Option<super::super::lifecycle::UsageRollups>,
            checked_at: i64,
        }
        let status = self.gateway_read(refresh).await;
        let usage = self
            .run(|tx| tx.usage_rollups(self.now()))
            .ok()
            .filter(|u| status.ok || !u.d30.is_empty());
        HomeResponse::encoded(
            if status.ok { 200 } else { 503 },
            &Status {
                body: status.body(),
                usage,
                checked_at: self.now(),
            },
        )
    }

    async fn gateway_account(&self, account: &str, refresh: bool) -> Result<HomeResponse> {
        #[derive(Serialize)]
        struct Account<T> {
            #[serde(flatten)]
            body: T,
            checked_at: i64,
        }
        let Some((transport, key)) = self.host().gateway_transport() else {
            return Ok(HomeResponse::json(
                503,
                json!({"gateway":"unconfigured","checked_at":self.now()}),
            ));
        };
        let reply = gateway::read_gateway_account(transport, key, account, refresh).await;
        HomeResponse::encoded(
            reply.status,
            &Account {
                body: reply.body(),
                checked_at: self.now(),
            },
        )
    }

    async fn bounded_accounts(&self, timeout: u32) -> gateway::GatewayStatus {
        match select(
            Box::pin(self.gateway_read(None)),
            self.host().sleep(timeout),
        )
        .await
        {
            Either::Left((answer, _)) => answer,
            Either::Right(_) => gateway::GatewayStatus::unavailable("unreachable"),
        }
    }

    /// Bound the account read for session options; a timeout is not an empty list.
    pub async fn accounts_with_timeout(
        &self,
        timeout: u32,
    ) -> Result<Option<Vec<wire::GatewayAccount>>> {
        Ok(self
            .bounded_accounts(timeout)
            .await
            .readiness()
            .map(|rows| {
                rows.map(|(account, ready)| wire::GatewayAccount { account, ready })
                    .collect()
            }))
    }

    async fn diagnostics(&self) -> Result<HomeResponse> {
        let (own, failures) =
            self.run(|tx| Ok((tx.diagnostics()?, tx.redelivery_failure_counts()?)))?;
        let (runners, status) = join(self.runner_rows(), self.bounded_accounts(2_000)).await;
        let mut gateway = serde_json::to_value(status.body())?;
        gateway["reachable"] = json!(status.ok);
        let sessions: Vec<_> = own
            .sessions
            .into_iter()
            .map(|row| {
                let count = failures
                    .get(&format!("tree:{}", row.tree_id))
                    .copied()
                    .unwrap_or_default();
                let mut value = json!(row);
                value["redelivery_failures"] = json!(count);
                value
            })
            .collect();
        Ok(HomeResponse::json(
            200,
            json!({
                "checked_at":self.now(),"binary_id":self.host().binary_id(),"gateway":gateway,"runners":runners?,"sessions":sessions,
                "home": {"home_id":self.home.id(),"generation":self.home.generation().to_string(),"schema_revision":self.home.schema_revision(),
                    "wire_proto":plakd_wire_types::v14::WIRE_VERSION,"runner_protocol":plakous::runner::protocol::PROTOCOL_VERSION,
                    "export_version":plakd_wire_types::session_export::VERSION,"settings_revision":own.settings_revision.to_string()}
            }),
        ))
    }
}
