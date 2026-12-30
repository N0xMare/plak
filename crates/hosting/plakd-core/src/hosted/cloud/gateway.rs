//! Home's bounded gateway readiness reads. Only the projected rows and
//! validated refusal codes may leave this module.

use std::{pin::pin, time::Duration};

use futures_util::{
    StreamExt,
    future::{Either, join_all, select},
};
use plakd_wire_types::valid_account;
#[cfg(target_arch = "wasm32")]
pub(super) use plakous::runtime::sleep;
use plakous::runtime::{HttpRequest, HttpTransport};
use serde::Serialize;
use serde_json::{Value, json};

mod projection;
pub(super) mod sign_in;
use projection::{Allowance, Row, code, integer};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) use tests::Script;

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn sleep(duration: Duration) -> plakous::runtime::RuntimeSleep {
    plakous::runtime::TokioRuntime::shared().sleep(duration)
}

const BODY_BYTES: usize = 64 * 1024;
const ADMIN: &str = "/v3/admin";
const REFRESH: &str = "/v3/refresh";

struct Gateway<'a> {
    transport: &'a dyn HttpTransport,
    key: &'a str,
}

fn refusal(reply: &Value) -> &str {
    code(&reply["gateway_error"]["code"], false).unwrap_or("refused")
}

enum StatusError {
    Unreachable,
    Refused(String),
}

#[derive(Serialize)]
#[serde(tag = "request", rename_all = "snake_case")]
enum Admin<'a> {
    Status { accounts: &'a [&'a str] },
    Allowance { account: &'a str },
}

impl Gateway<'_> {
    async fn post(&self, path: &str, body: impl Serialize) -> Option<(u16, Value)> {
        self.call(path, Some(serde_json::to_vec(&body).ok()?)).await
    }

    // The same deadline covers the head and all body chunks. Dropping the
    // exchange on timeout or overflow cancels the remaining response.
    async fn call(&self, path: &str, body: Option<Vec<u8>>) -> Option<(u16, Value)> {
        let url = format!("http://gateway.invalid{path}");
        let request = match body {
            Some(body) => HttpRequest::new("POST", url)
                .header("content-type", "application/json")
                .body(body),
            None => HttpRequest::new("GET", url),
        }
        .header(plakous::gateway::protocol::KEY_HEADER, self.key);
        let exchange = async {
            let response = self.transport.send(request).await.ok()?;
            let status = response.status();
            let mut stream = response.into_body();
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.ok()?;
                if chunk.len() > BODY_BYTES - bytes.len() {
                    return Some((status, Value::Null));
                }
                bytes.extend_from_slice(&chunk);
            }
            Some((status, serde_json::from_slice(&bytes).unwrap_or_default()))
        };
        // The gateway waits up to 28 seconds for the provider of a login.
        let timeout = sleep(Duration::from_secs(match path {
            REFRESH => 15,
            sign_in::ADMIN => 35,
            _ => 5,
        }));
        match select(pin!(exchange), pin!(timeout)).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => None,
        }
    }

    async fn rows(&self, accounts: &[&str]) -> Result<Vec<Row>, StatusError> {
        let (status, reply) = self
            .post(ADMIN, Admin::Status { accounts })
            .await
            .ok_or(StatusError::Unreachable)?;
        let error = if status != 200 {
            refusal(&reply)
        } else if reply["response"] == "status"
            && let Some(rows) = reply["rows"].as_array()
        {
            return Ok(rows
                .iter()
                .take(64)
                .filter_map(|row| Row::from_facts(&row["facts"]))
                .collect());
        } else if reply["response"] == "refused" {
            code(&reply["refusal"]["reason"], false).unwrap_or("invalid_reply")
        } else {
            "invalid_reply"
        };
        Err(StatusError::Refused(error.to_owned()))
    }

    async fn refresh(&self, account: &str) -> Option<Row> {
        let (200, reply) = self
            .post("/v3/facts", json!({"accounts": [account]}))
            .await?
        else {
            return None;
        };
        let facts = reply["facts"]
            .as_array()?
            .iter()
            .find(|f| f["account"] == account)?;
        let binding = facts["identity"]["account_binding"]
            .as_str()
            .filter(|s| !s.is_empty())?;
        let generation = integer(&facts["credential"]["generation"]).filter(|n| *n >= 0)?;
        let request = json!({
            "account": account,
            "mode": {
                "mode": "if_due",
                "expected": {"account_binding": binding, "generation": generation},
            },
        });
        let (200, reply) = self.post(REFRESH, request).await? else {
            return None;
        };
        Row::from_facts(&reply["facts"]).filter(|row| row.account == account)
    }

    async fn read_allowance(&self, row: &Row) -> Allowance {
        let request = Admin::Allowance {
            account: &row.account,
        };
        match self.post(ADMIN, request).await {
            None => Allowance::failed(row, "unreachable"),
            Some((200, reply)) if reply["response"] == "allowance" => {
                Allowance::project(row, &reply)
            }
            Some((_, reply)) if reply["response"] == "refused" => {
                let reason = code(&reply["refusal"]["reason"], true).unwrap_or("refused");
                Allowance::failed(row, reason)
            }
            Some((_, reply)) => Allowance::failed(row, refusal(&reply)),
        }
    }

    async fn settled_allowance(&self, row: &Row) -> Allowance {
        let read = self.read_allowance(row).await;
        if read.unavailable() != Some("busy") {
            return read;
        }
        sleep(Duration::from_millis(250)).await;
        self.read_allowance(row).await
    }

    async fn live(&self, row: &mut Row, refresh_due: bool) {
        let initial = if row.ready {
            Some(self.read_allowance(row).await)
        } else {
            None
        };
        let due = !row.ready
            || matches!(
                initial.as_ref().and_then(Allowance::unavailable),
                Some("refresh-required" | "refresh_required")
            );
        let refreshed = if refresh_due && row.current_subscription() && due {
            self.refresh(&row.account).await
        } else {
            None
        };
        let Some(mut refreshed) = refreshed else {
            if let Some(read) = initial {
                read.apply(row);
            }
            return;
        };
        refreshed.email = refreshed.email.or(row.email.take());
        refreshed.plan = refreshed.plan.or(row.plan.take());
        *row = refreshed;
        if row.has_live_view(false) {
            self.settled_allowance(row).await.apply(row);
        }
    }
}

/// Serializable readiness envelope. Serialize directly to preserve the
/// browser projection's field order.
#[derive(Serialize)]
pub struct GatewayStatus {
    /// True for a reachable gateway that serves v3, even if it refused the status read.
    pub ok: bool,
    body: StatusBody,
}

impl GatewayStatus {
    pub(crate) fn unavailable(gateway: &'static str) -> Self {
        Self {
            ok: false,
            body: StatusBody::Down { gateway },
        }
    }

    pub(crate) fn body(&self) -> &impl Serialize {
        &self.body
    }

    pub(crate) fn readiness(self) -> Option<impl Iterator<Item = (String, bool)>> {
        match self.body {
            StatusBody::Discovered {
                accounts: Some(rows),
                ..
            } if self.ok => Some(rows.into_iter().map(|r| (r.account, r.ready))),
            _ => None,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum StatusBody {
    Down {
        gateway: &'static str,
    },
    Refused {
        gateway: &'static str,
        latency_ms: i64,
        error: String,
    },
    Incompatible {
        gateway: &'static str,
        latency_ms: i64,
        versions: Vec<i64>,
    },
    Discovered {
        gateway: &'static str,
        latency_ms: i64,
        versions: Vec<i64>,
        accounts: Option<Vec<Row>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        accounts_error: Option<String>,
    },
}

/// Discovery and status only. No provider call can delay the account list.
pub async fn read_gateway_accounts(
    transport: &dyn HttpTransport,
    key: &str,
    now_ms: impl Fn() -> i64,
) -> GatewayStatus {
    read(transport, key, now_ms, None).await
}

/// Discovery, status and up to sixteen concurrent live allowance reads.
pub async fn read_gateway_status(
    transport: &dyn HttpTransport,
    key: &str,
    now_ms: impl Fn() -> i64,
    refresh_due: bool,
) -> GatewayStatus {
    read(transport, key, now_ms, Some(refresh_due)).await
}

async fn read(
    transport: &dyn HttpTransport,
    key: &str,
    now_ms: impl Fn() -> i64,
    live: Option<bool>,
) -> GatewayStatus {
    let failed = |body| GatewayStatus { ok: false, body };
    if key.is_empty() {
        return failed(StatusBody::Down {
            gateway: "unconfigured",
        });
    }
    let gateway = Gateway { transport, key };
    let start = now_ms();
    let Some((status, reply)) = gateway.call("/versions", None).await else {
        return failed(StatusBody::Down {
            gateway: "unreachable",
        });
    };
    let latency_ms = now_ms().saturating_sub(start).max(0);
    if status != 200 {
        return failed(StatusBody::Refused {
            gateway: "refused",
            latency_ms,
            error: refusal(&reply).to_owned(),
        });
    }
    let versions: Vec<_> = reply["versions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(integer)
        .take(8)
        .collect();
    if !versions.contains(&3) {
        return failed(StatusBody::Incompatible {
            gateway: "incompatible",
            latency_ms,
            versions,
        });
    }
    let (ok, accounts, accounts_error) = match gateway.rows(&[]).await {
        Err(StatusError::Unreachable) => (false, None, None),
        Err(StatusError::Refused(error)) => (true, None, Some(error)),
        Ok(mut rows) => {
            if let Some(refresh) = live {
                let eligible = rows
                    .iter_mut()
                    .filter(|row| row.has_live_view(refresh))
                    .take(16);
                join_all(eligible.map(|row| gateway.live(row, refresh))).await;
            }
            (true, Some(rows), None)
        }
    };
    GatewayStatus {
        ok,
        body: StatusBody::Discovered {
            gateway: if ok { "reachable" } else { "unreachable" },
            latency_ms,
            versions,
            accounts,
            accounts_error,
        },
    }
}

/// Serializable single-account reply.
#[derive(Serialize)]
pub struct GatewayAccount {
    /// Browser HTTP status: 200, 404 or 503.
    pub status: u16,
    body: AccountBody,
}

impl GatewayAccount {
    pub(crate) fn body(&self) -> &impl Serialize {
        &self.body
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum AccountBody {
    Unknown {
        error: &'static str,
    },
    Failure {
        gateway: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Found {
        account: Box<Row>,
    },
}

/// One account only, without discovery. Scope denial and absence are indistinguishable.
pub async fn read_gateway_account(
    transport: &dyn HttpTransport,
    key: &str,
    account: &str,
    refresh_due: bool,
) -> GatewayAccount {
    let failed = |gateway, error| GatewayAccount {
        status: 503,
        body: AccountBody::Failure { gateway, error },
    };
    if key.is_empty() {
        return failed("unconfigured", None);
    }
    let unknown = GatewayAccount {
        status: 404,
        body: AccountBody::Unknown {
            error: "unknown_account",
        },
    };
    if !valid_account(account) {
        return unknown;
    }
    let gateway = Gateway { transport, key };
    let rows = match gateway.rows(&[account]).await {
        Ok(rows) => rows,
        Err(StatusError::Unreachable) => return failed("unreachable", None),
        Err(StatusError::Refused(error))
            if matches!(error.as_str(), "wrong_account_class" | "scope_denied") =>
        {
            return unknown;
        }
        Err(StatusError::Refused(error)) => return failed("reachable", Some(error)),
    };
    let Some(mut row) = rows.into_iter().find(|row| row.account == account) else {
        return unknown;
    };
    if row.has_live_view(refresh_due) {
        gateway.live(&mut row, refresh_due).await;
    }
    GatewayAccount {
        status: 200,
        body: AccountBody::Found {
            account: Box::new(row),
        },
    }
}
