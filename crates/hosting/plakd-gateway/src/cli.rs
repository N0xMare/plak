//! The gateway's service verbs that read more than one admin call: `init`,
//! `status`, `check` and `doctor`. The binary runs the rest straight from
//! the crate root against [`local_address`].

use std::io::Write;
use std::path::Path;

use plakd_accounts::home::SecretHome;

use crate::address::GatewayAddress;
use crate::link::{GatewayUnavailable, local_address, verify_holder};
use crate::server_config::ServerConfig;
use crate::{Failure, Result};

/// `gateway check --json`: the holder, served versions and instance, and
/// each enrolled account's credential status and generation. It reads facts
/// only; it never refreshes, dispatches or changes a flag.
#[derive(serde::Serialize)]
struct CheckReport {
    address: String,
    instance: String,
    versions: Vec<u16>,
    holder: bool,
    accounts: Vec<CheckAccount>,
}

#[derive(serde::Serialize)]
struct CheckAccount {
    account: String,
    status: plakous::gateway::protocol::facts::CredentialStatus,
    generation: Option<u64>,
}

/// `init`: writes a fresh `gateway.toml`, listening on `tcp` too when given.
///
/// # Errors
/// The address is refused or the file cannot be written.
pub fn init(home: &dyn SecretHome, tcp: Option<&str>, stdout: &mut dyn Write) -> Result<()> {
    let config = crate::init(home, tcp)?;
    writeln!(stdout, "wrote {}", ServerConfig::path(home).display()).map_err(write_failed)?;
    writeln!(stdout, "state_root {}", config.state_root.display()).map_err(write_failed)
}

/// `status`: the service's versions, listeners and flags, or with
/// `dry_run` only the paths it would use.
///
/// # Errors
/// The configuration does not read, or the service does not answer.
pub fn status(home: &dyn SecretHome, dry_run: bool, stdout: &mut dyn Write) -> Result<()> {
    if dry_run {
        let config = ServerConfig::load(home)?;
        ServerConfig::require_host_state_root(&config.state_root)?;
        return writeln!(
            stdout,
            "gateway.toml {}\nstate_root {}\nsocket {}",
            ServerConfig::path(home).display(),
            config.state_root.display(),
            config.socket.display()
        )
        .map_err(write_failed);
    }
    let address = local_address(home)?;
    let text = crate::status_text(home, &address)?;
    writeln!(stdout, "via gateway {}\n{text}", address.label()).map_err(write_failed)
}

/// `check`: the negotiated versions and the enrolled accounts, as text or
/// with `json` as one [`CheckReport`].
///
/// # Errors
/// The gateway is unreachable or holds another store.
pub fn check(
    home: &dyn SecretHome,
    state_home: &Path,
    json: bool,
    stdout: &mut dyn Write,
) -> Result<()> {
    let address = checked_address(home, state_home)?;
    if json {
        return json_check(&address, stdout);
    }
    let mut checked = Vec::new();
    crate::check(&address, &mut checked)?;
    writeln!(stdout, "via gateway {}", address.label()).map_err(write_failed)?;
    stdout.write_all(&checked).map_err(write_failed)
}

/// The gateway's address and instance, for a doctor. A gateway that does
/// not answer, or that does not hold this host's store, is an error.
///
/// # Errors
/// The gateway is unreachable or holds another store.
pub fn doctor_line(home: &dyn SecretHome, state_home: &Path) -> Result<String> {
    let address = checked_address(home, state_home)?;
    let versions = crate::client::versions(&address)?;
    Ok(format!(
        "gateway: {} {}",
        address.label(),
        versions.instance.as_str()
    ))
}

fn json_check(address: &GatewayAddress, stdout: &mut dyn Write) -> Result<()> {
    use plakous::gateway::protocol::Endpoint;
    use plakous::gateway::protocol::facts::{FactsReply, FactsRequest};

    let versions = crate::client::versions(address)?;
    let accounts = crate::admin::listed_accounts(address)?;
    let mut rows = Vec::with_capacity(accounts.len());
    for chunk in accounts.chunks(plakous::gateway::protocol::call::MAX_FACTS_ACCOUNTS) {
        let facts = crate::client::request::<FactsReply>(
            address,
            Endpoint::Facts,
            &FactsRequest {
                accounts: chunk.to_vec(),
            },
        )?
        .facts;
        for account in chunk {
            let row = facts
                .iter()
                .find(|row| &row.account == account)
                .ok_or_else(|| Failure::new("gateway facts omitted an enrolled account"))?;
            rows.push(CheckAccount {
                account: account.to_string(),
                status: row.credential.status,
                generation: row.credential.generation,
            });
        }
    }
    let report = CheckReport {
        address: address.label(),
        instance: versions.instance.as_str().to_owned(),
        versions: versions.versions,
        holder: true,
        accounts: rows,
    };
    serde_json::to_writer(&mut *stdout, &report)
        .map_err(|error| Failure::new(error.to_string()))?;
    writeln!(stdout).map_err(write_failed)
}

/// This home's service, which a Unix gateway must serve from this host's
/// store.
fn checked_address(home: &dyn SecretHome, state_home: &Path) -> Result<GatewayAddress> {
    let address = local_address(home)?;
    if !verify_holder(&address, state_home)? {
        return Err(GatewayUnavailable::Unreachable(&address).failure());
    }
    Ok(address)
}

fn write_failed(error: std::io::Error) -> Failure {
    Failure::new(error.to_string())
}
