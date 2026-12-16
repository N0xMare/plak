//! The plakd credential gateway: listeners, caller keys, the kill switch,
//! audit and the admin bridge. The listener relays API-key accounts and the
//! subscription logins through the shared server core; [`accounts`] is the
//! store-holding account worker behind the admin verbs, [`cli`] runs the
//! service verbs and [`admin`] sends the account verbs.
//!
//! Both `plakd gateway` and the standalone `plak-gateway` build on this
//! crate. It links the provider and subscription crates the custody needs,
//! and no runner, Code Mode engine, agent tree or product configuration.

#![forbid(unsafe_code)]
#![allow(
    clippy::doc_markdown,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::map_unwrap_or,
    clippy::format_push_string,
    clippy::collapsible_if,
    reason = "lint allowances the service code carried in plakd"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::unwrap_in_result,
        reason = "unit tests"
    )
)]

mod account_limit;
pub mod accounts;
pub mod address;
pub mod admin;
mod allowance;
mod audit;
mod auth;
mod bridge;
mod callers;
pub mod cli;
pub mod client;
pub mod custody;
mod dispatch;
mod failure;
mod flags;
pub mod holder;
mod http;
pub mod io_file;
mod link;
mod ops;
mod product;
pub mod secret_line;
pub mod server_config;
mod service;
mod test_hooks;

pub use address::GatewayAddress;
pub use failure::{Failure, FailureKind, Result};
pub use link::{AdminLink, GatewayUnavailable, verify_holder};
pub use plakd_accounts::home::AccountHome;
pub use server_config::{ServerConfig, default_socket};

use std::io::Write;
use std::net::SocketAddr;

use plakd_accounts::home::SecretHome;

use plakous::gateway::protocol::GatewayAccount;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse, DisableTarget};
use plakous::gateway::protocol::scope::{CallerId, ScopeSet, SourceNet};

/// How a host composes the service: credential kinds it custodies beside
/// this crate's own, and a hook run before each credential refresh.
#[derive(Default)]
pub struct Composition {
    /// Extra custody, such as a configured compatible endpoint.
    pub custody: Option<std::sync::Arc<dyn custody::CustodyExtension>>,
    /// Called on the account worker before each refresh, for example to
    /// install credential telemetry. Never required.
    pub before_refresh: Option<Box<dyn FnMut() + Send>>,
}

/// Names this process Plak to the providers: `plak/<version>`, the user agent
/// every existing login was made and is refreshed under.
///
/// # Errors
/// Another identity is already in effect for this process.
pub fn install_client_identity() -> std::result::Result<(), String> {
    use plakous::identity::ClientIdentity;
    let identity = ClientIdentity::at_library_version(plakd_accounts::APPLICATION)
        .map_err(|error| error.to_string())?;
    plakous::identity::install_client_identity(identity).map_err(|error| error.to_string())
}

/// Runs `gateway serve` until a signal or an admin drain.
pub fn serve(home: &AccountHome, composition: Composition) -> std::result::Result<(), String> {
    install_client_identity()?;
    let config = ServerConfig::load(home)?;
    ServerConfig::require_host_state_root(&config.state_root)?;
    // The service is the store's custodian: it never relays to a gateway,
    // even when the shared home's config.toml names this one.
    let accounts = accounts::NativeAccounts::open(config.state_root.clone(), home.clone())?
        .with_before_refresh(composition.before_refresh);
    let bridge = ops::OpsBridge::new(accounts, fresh_instance()?)
        .with_openai_compat(config.openai_compat.is_some())
        .with_mcp(config.mcp.keys().cloned());
    let gateway = service::Gateway::open_with(home, config, Box::new(bridge), composition.custody)?;
    gateway.serve_foreground()
}

fn fresh_instance() -> std::result::Result<plakous::gateway::protocol::UuidText, String> {
    plakous::gateway::protocol::UuidText::new(uuid::Uuid::new_v4().to_string())
        .map_err(|error| error.to_string())
}

/// Writes a fresh `gateway.toml`, listening on `tcp` too when given.
pub fn init(home: &dyn SecretHome, tcp: Option<&str>) -> std::result::Result<ServerConfig, String> {
    let listen_tcp = match tcp {
        Some(text) => Some(parse_listen(text)?),
        None => None,
    };
    ServerConfig::init(home, listen_tcp)
}

fn parse_listen(text: &str) -> std::result::Result<SocketAddr, String> {
    let addr: SocketAddr = text
        .parse()
        .map_err(|_| "tcp address must be <ip>:<port>".to_owned())?;
    address::admit_ip(addr.ip(), false).map_err(|error| error.to_string())?;
    if !address::interface_has(addr.ip()) {
        return Err(format!("{addr} is not assigned on this machine"));
    }
    Ok(addr)
}

pub fn status_text(
    home: &dyn SecretHome,
    address: &GatewayAddress,
    key: Option<&str>,
) -> Result<String> {
    let versions = client::versions(address, key)?;
    let mut lines = vec![format!("instance {}", versions.instance.as_str())];
    if let Some(count) = audit::published_failures(
        &server_config::audit_failures_path(home),
        versions.instance.as_str(),
    ) {
        lines.push(format!("audit append failures {count}"));
    }
    lines.push(format!(
        "versions {}",
        versions
            .versions
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    ));
    lines.push(address.label());
    let flags = flags::Flags::load(&server_config::flags_path(home)).ok();
    if let Some(flags) = flags {
        lines.push(format!("flags {}", flags.summary()));
    }
    Ok(lines.join("\n"))
}

pub fn audit_text(
    home: &dyn SecretHome,
    since: Option<&str>,
    caller: Option<&str>,
) -> Result<String, String> {
    let since = since.map(audit::parse_since).transpose()?;
    let lines = audit::read_lines(&server_config::audit_dir(home), since, caller)
        .map_err(|error| error.to_string())?;
    Ok(lines.join("\n"))
}

/// The scopes `caller add` grants: one `relay:<accounts>` per `--relay`
/// (every account without one) and one `admin:<accounts>` per `--admin`.
/// Each names `*`, `<kind>/*` or one exact account, as the gateway's own
/// scope grammar does.
fn caller_scopes(relay: &[String], admin: &[String]) -> Result<ScopeSet, String> {
    let every = ["*".to_owned()];
    let relay = if relay.is_empty() { &every[..] } else { relay };
    let mut scopes = Vec::with_capacity(relay.len() + admin.len());
    for (capability, accounts) in relay
        .iter()
        .map(|accounts| ("relay", accounts))
        .chain(admin.iter().map(|accounts| ("admin", accounts)))
    {
        // One flag grants one scope; a comma would smuggle in another.
        if accounts.contains(',') {
            return Err(format!(
                "--{capability} {accounts:?} names more than one scope"
            ));
        }
        scopes.push(format!("{capability}:{accounts}"));
    }
    ScopeSet::parse(&scopes.join(",")).map_err(|error| error.to_string())
}

pub fn caller_add(
    address: &GatewayAddress,
    id: &str,
    sources: &[String],
    relay: &[String],
    admin: &[String],
    key_out: Option<&std::path::Path>,
    stdout: &mut dyn Write,
) -> Result<()> {
    let caller = CallerId::new(id.to_owned()).map_err(|error| error.to_string())?;
    let scopes = caller_scopes(relay, admin)?;
    let sources = sources
        .iter()
        .map(|source| SourceNet::parse(source).map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let response = client::admin::<AdminResponse>(
        address,
        None,
        &AdminRequest::CallerAdd {
            caller,
            scopes,
            sources,
        },
    )?;
    match response {
        AdminResponse::CallerKeyIssued { caller, key } => {
            if let Some(path) = key_out {
                io_file::write_private(path, key.expose().as_bytes())
                    .map_err(|error| error.to_string())?;
                writeln!(stdout, "caller {} key written", caller.as_str())
                    .map_err(|error| error.to_string())?;
            } else {
                writeln!(stdout, "{}", key.expose()).map_err(|error| error.to_string())?;
            }
            Ok(())
        }
        AdminResponse::Refused { refusal } => {
            Err(format!("caller add refused: {refusal:?}").into())
        }
        _ => Err("caller add returned an unexpected response"
            .to_owned()
            .into()),
    }
}

pub fn caller_list(address: &GatewayAddress, stdout: &mut dyn Write) -> Result<()> {
    let response = client::admin::<AdminResponse>(address, None, &AdminRequest::CallerList {})?;
    let AdminResponse::Callers { callers } = response else {
        return Err("caller list returned an unexpected response"
            .to_owned()
            .into());
    };
    for caller in callers {
        let revoked = if caller.revoked_at_unix_ms.is_some() {
            " revoked"
        } else {
            ""
        };
        writeln!(
            stdout,
            "{} {}{revoked}",
            caller.caller.as_str(),
            caller.scopes
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn caller_remove(address: &GatewayAddress, id: &str) -> Result<()> {
    let caller = CallerId::new(id.to_owned()).map_err(|error| error.to_string())?;
    let response =
        client::admin::<AdminResponse>(address, None, &AdminRequest::CallerRemove { caller })?;
    match response {
        AdminResponse::CallerRemoved { .. } => Ok(()),
        AdminResponse::Refused { refusal } => Err(format!("caller rm refused: {refusal:?}").into()),
        _ => Err("caller rm returned an unexpected response"
            .to_owned()
            .into()),
    }
}

pub fn caller_rotate(address: &GatewayAddress, id: &str, stdout: &mut dyn Write) -> Result<()> {
    let caller = CallerId::new(id.to_owned()).map_err(|error| error.to_string())?;
    let response =
        client::admin::<AdminResponse>(address, None, &AdminRequest::CallerRotate { caller })?;
    match response {
        AdminResponse::CallerKeyIssued { key, .. } => {
            writeln!(stdout, "{}", key.expose()).map_err(|error| Failure::new(error.to_string()))
        }
        AdminResponse::Refused { refusal } => {
            Err(format!("caller rotate refused: {refusal:?}").into())
        }
        _ => Err("caller rotate returned an unexpected response"
            .to_owned()
            .into()),
    }
}

pub fn set_flag(
    address: &GatewayAddress,
    key: Option<&str>,
    account: Option<&str>,
    caller: Option<&str>,
    cut: bool,
    enable: bool,
) -> Result<()> {
    let target = flag_target(account, caller)?;
    let request = if enable {
        AdminRequest::Enable { target }
    } else {
        AdminRequest::Disable { target, cut }
    };
    let response = client::admin::<AdminResponse>(address, key, &request)?;
    match response {
        AdminResponse::Disabled {} | AdminResponse::Enabled {} => Ok(()),
        AdminResponse::Refused { refusal } => {
            Err(format!("gateway flag refused: {refusal:?}").into())
        }
        _ => Err("gateway flag returned an unexpected response"
            .to_owned()
            .into()),
    }
}

pub fn drain(address: &GatewayAddress) -> Result<()> {
    let response = client::admin::<AdminResponse>(address, None, &AdminRequest::Drain {})?;
    match response {
        AdminResponse::Draining {} => Ok(()),
        AdminResponse::Refused { refusal } => Err(format!("drain refused: {refusal:?}").into()),
        _ => Err("drain returned an unexpected response".to_owned().into()),
    }
}

pub fn check(address: &GatewayAddress, key: Option<&str>, stdout: &mut dyn Write) -> Result<()> {
    let versions = client::versions(address, key)?;
    writeln!(
        stdout,
        "gateway {} protocol {}",
        versions.instance.as_str(),
        versions
            .versions
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )
    .map_err(|error| error.to_string())?;
    for account in listed_accounts(address, key)? {
        writeln!(stdout, "account {account}").map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn listed_accounts(address: &GatewayAddress, key: Option<&str>) -> Result<Vec<GatewayAccount>> {
    match client::admin::<AdminResponse>(address, key, &AdminRequest::List {})? {
        AdminResponse::Accounts { accounts } => Ok(accounts),
        AdminResponse::Refused { refusal } => {
            Err(format!("gateway account list refused: {refusal:?}").into())
        }
        _ => Err("gateway account list returned an unexpected response"
            .to_owned()
            .into()),
    }
}

fn flag_target(account: Option<&str>, caller: Option<&str>) -> Result<DisableTarget, String> {
    match (account, caller) {
        (None, None) => Ok(DisableTarget::All {}),
        (Some(account), None) => Ok(DisableTarget::Account {
            account: GatewayAccount::new(account.to_owned()).map_err(|error| error.to_string())?,
        }),
        (None, Some(caller)) => Ok(DisableTarget::Caller {
            caller: CallerId::new(caller.to_owned()).map_err(|error| error.to_string())?,
        }),
        (Some(_), Some(_)) => Err("disable one of an account or a caller, not both".to_owned()),
    }
}

/// Reads the caller key file, which must be a single-link regular file owned
/// by the current user that only its owner can read or write, opened with
/// `O_NOFOLLOW`. The value is zeroized on drop and never logged.
pub fn read_key_file(path: &std::path::Path) -> Result<zeroize::Zeroizing<String>, String> {
    use std::io::Read as _;

    use rustix::fs::{FileType, Mode, OFlags, fstat, open};

    const MAX_KEY_FILE_BYTES: usize = 16 * 1024;
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| std::io::Error::from(error).to_string())?;
    let file = std::fs::File::from(fd);
    let stat = fstat(&file).map_err(|error| std::io::Error::from(error).to_string())?;
    let euid = rustix::process::geteuid().as_raw();
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != euid
        || stat.st_mode & 0o077 != 0
        || stat.st_nlink != 1
    {
        return Err(
            "the gateway key file must be a single-link regular file owned by the current user with mode 0600"
                .to_owned(),
        );
    }
    let mut raw = zeroize::Zeroizing::new(Vec::new());
    file.take((MAX_KEY_FILE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|error| error.to_string())?;
    if raw.len() > MAX_KEY_FILE_BYTES {
        return Err("the gateway key file is too large".to_owned());
    }
    let text =
        std::str::from_utf8(&raw).map_err(|_| "the gateway key file is not UTF-8".to_owned())?;
    let key = text.trim();
    if key.is_empty() {
        return Err("the gateway key file is empty".to_owned());
    }
    Ok(zeroize::Zeroizing::new(key.to_owned()))
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_service;
#[cfg(test)]
mod tests;
