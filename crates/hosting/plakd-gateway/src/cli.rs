//! The gateway's service verbs: `init`, `serve`, `status`, `check`,
//! `caller`, the kill switch, `drain` and `audit`, run against the home a
//! [`Host`] names. `plakd gateway <verb>` and `plak-gateway <verb>` both
//! execute them here.

use std::io::Write;
use std::path::PathBuf;

use plakd_accounts::home::{AccountHome, SecretHome};

use crate::address::GatewayAddress;
use crate::link::{AdminLink, GatewayUnavailable, verify_holder};
use crate::server_config::ServerConfig;
use crate::{Failure, Result};

/// One service verb.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayCommand {
    Init {
        tcp: Option<String>,
    },
    Serve,
    Install {
        dry_run: bool,
    },
    Uninstall,
    Status {
        dry_run: bool,
    },
    CallerAdd {
        id: String,
        sources: Vec<String>,
        relay: Vec<String>,
        admin: Vec<String>,
        key_out: Option<PathBuf>,
    },
    CallerList,
    CallerRemove {
        id: String,
    },
    CallerRotate {
        id: String,
    },
    Disable {
        account: Option<String>,
        caller: Option<String>,
        cut: bool,
    },
    Enable {
        account: Option<String>,
        caller: Option<String>,
    },
    Drain,
    Audit {
        since: Option<String>,
        caller: Option<String>,
    },
    Check {
        json: bool,
    },
}

/// The process the verbs run in: its homes, where a remote admin verb goes,
/// and how it serves and installs the service.
pub trait Host {
    /// The product home holding `gateway.toml` and the API keys.
    ///
    /// # Errors
    /// The home cannot be resolved.
    fn home(&self) -> Result<AccountHome>;

    /// The state home whose credential store the gateway holds.
    ///
    /// # Errors
    /// The state home cannot be resolved.
    fn state_home(&self) -> Result<PathBuf>;

    /// Where `status`, `check` and `disable` go: this home's own service
    /// unless the host names another gateway.
    ///
    /// # Errors
    /// The configuration does not read.
    fn link(&self) -> Result<AdminLink> {
        AdminLink::local(&self.home()?).map_err(Failure::from)
    }

    /// Serves until a signal or an admin drain.
    ///
    /// # Errors
    /// The service could not start or stopped with an error.
    fn serve(&self) -> Result<()>;

    /// Writes the user service definition.
    ///
    /// # Errors
    /// This host does not install the service, or the write failed.
    fn install(&self, _dry_run: bool, _stdout: &mut dyn Write) -> Result<()> {
        Err(Failure::new(
            "this binary does not install a service; write its unit with the deployment's own tooling",
        ))
    }

    /// Removes the user service definition and says what it did.
    ///
    /// # Errors
    /// This host does not install the service, or the removal failed.
    fn uninstall(&self) -> Result<String> {
        Err(Failure::new("this binary does not install a service"))
    }
}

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

/// Runs one service verb.
///
/// # Errors
/// The verb failed; the failure says whether the gateway was unreachable.
pub fn execute(host: &dyn Host, command: GatewayCommand, stdout: &mut dyn Write) -> Result<()> {
    match command {
        GatewayCommand::Init { tcp } => write_init(&host.home()?, tcp.as_deref(), stdout),
        GatewayCommand::Serve => host.serve(),
        GatewayCommand::Install { dry_run } => host.install(dry_run, stdout),
        GatewayCommand::Uninstall => {
            let note = host.uninstall()?;
            writeln!(stdout, "{note}").map_err(write_failed)
        }
        GatewayCommand::Status { dry_run: true } => dry_status(&host.home()?, stdout),
        GatewayCommand::Status { dry_run: false } => {
            let link = host.link()?;
            let text = crate::status_text(&host.home()?, &link.address, link.key())?;
            writeln!(stdout, "via gateway {}\n{text}", link.address.label()).map_err(write_failed)
        }
        GatewayCommand::CallerAdd {
            id,
            sources,
            relay,
            admin,
            key_out,
        } => crate::caller_add(
            &local_service(host)?,
            &id,
            &sources,
            &relay,
            &admin,
            key_out.as_deref(),
            stdout,
        ),
        GatewayCommand::CallerList => crate::caller_list(&local_service(host)?, stdout),
        GatewayCommand::CallerRemove { id } => crate::caller_remove(&local_service(host)?, &id),
        GatewayCommand::CallerRotate { id } => {
            crate::caller_rotate(&local_service(host)?, &id, stdout)
        }
        GatewayCommand::Disable {
            account,
            caller,
            cut,
        } => {
            let link = host.link()?;
            crate::set_flag(
                &link.address,
                link.key(),
                account.as_deref(),
                caller.as_deref(),
                cut,
                false,
            )
        }
        GatewayCommand::Enable { account, caller } => crate::set_flag(
            &local_service(host)?,
            None,
            account.as_deref(),
            caller.as_deref(),
            false,
            true,
        ),
        GatewayCommand::Drain => crate::drain(&local_service(host)?),
        GatewayCommand::Audit { since, caller } => {
            let text = crate::audit_text(&host.home()?, since.as_deref(), caller.as_deref())?;
            if !text.is_empty() {
                writeln!(stdout, "{text}").map_err(write_failed)?;
            }
            Ok(())
        }
        GatewayCommand::Check { json: false } => {
            let link = checked_link(host)?;
            let mut checked = Vec::new();
            crate::check(&link.address, link.key(), &mut checked)?;
            writeln!(stdout, "via gateway {}", link.address.label()).map_err(write_failed)?;
            stdout.write_all(&checked).map_err(write_failed)
        }
        GatewayCommand::Check { json: true } => json_check(host, stdout),
    }
}

/// The gateway's address and instance, for a doctor. A gateway that does
/// not answer, or that does not hold this host's store, is an error.
///
/// # Errors
/// The gateway is unreachable or holds another store.
pub fn doctor_line(host: &dyn Host) -> Result<String> {
    let link = checked_link(host)?;
    let versions = crate::client::versions(&link.address, link.key())?;
    Ok(format!(
        "gateway: {} {}",
        link.address.label(),
        versions.instance.as_str()
    ))
}

fn json_check(host: &dyn Host, stdout: &mut dyn Write) -> Result<()> {
    use plakous::gateway::protocol::Endpoint;
    use plakous::gateway::protocol::facts::{FactsReply, FactsRequest};

    let link = checked_link(host)?;
    let versions = crate::client::versions(&link.address, link.key())?;
    let accounts = crate::admin::listed_accounts(&link.address, link.key())?;
    let facts = if accounts.is_empty() {
        Vec::new()
    } else {
        crate::client::request::<FactsReply>(
            &link.address,
            link.key(),
            Endpoint::Facts,
            &FactsRequest {
                accounts: accounts.clone(),
            },
        )?
        .facts
    };
    let mut rows = Vec::with_capacity(facts.len());
    for account in &accounts {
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
    let report = CheckReport {
        address: link.address.label(),
        instance: versions.instance.as_str().to_owned(),
        versions: versions.versions,
        holder: true,
        accounts: rows,
    };
    serde_json::to_writer(&mut *stdout, &report)
        .map_err(|error| Failure::new(error.to_string()))?;
    writeln!(stdout).map_err(write_failed)
}

fn write_init(home: &dyn SecretHome, tcp: Option<&str>, stdout: &mut dyn Write) -> Result<()> {
    let config = crate::init(home, tcp)?;
    writeln!(stdout, "wrote {}", ServerConfig::path(home).display()).map_err(write_failed)?;
    writeln!(stdout, "state_root {}", config.state_root.display()).map_err(write_failed)
}

fn dry_status(home: &dyn SecretHome, stdout: &mut dyn Write) -> Result<()> {
    let config = ServerConfig::load(home)?;
    ServerConfig::require_host_state_root(&config.state_root)?;
    writeln!(
        stdout,
        "gateway.toml {}\nstate_root {}\nsocket {}",
        ServerConfig::path(home).display(),
        config.state_root.display(),
        config.socket.display()
    )
    .map_err(write_failed)
}

fn local_service(host: &dyn Host) -> Result<GatewayAddress> {
    Ok(AdminLink::local(&host.home()?)?.address)
}

/// The host's link, which a Unix gateway must serve from this host's store.
fn checked_link(host: &dyn Host) -> Result<AdminLink> {
    let link = host.link()?;
    if !verify_holder(&link.address, &host.state_home()?)? {
        return Err(GatewayUnavailable::Unreachable(&link.address).failure());
    }
    Ok(link)
}

fn write_failed(error: std::io::Error) -> Failure {
    Failure::new(error.to_string())
}
