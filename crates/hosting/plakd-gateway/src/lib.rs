//! The credential gateway service: listeners, caller keys, the kill switch,
//! audit and the admin bridge. The listener relays API-key accounts and the
//! subscription logins through the shared server core; an account worker
//! holds the store behind the admin verbs. The crate root and [`cli`] hold
//! the service verbs and [`admin`] the account verbs, which `plak-gateway`
//! sends to this home's service as its local administrator.
//!
//! It links the provider and subscription crates the custody needs, and no
//! runner, Code Mode engine, agent tree or product configuration.

#![forbid(unsafe_code)]
#![allow(
    clippy::doc_markdown,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::map_unwrap_or,
    clippy::format_push_string,
    clippy::collapsible_if,
    reason = "the lint set this service code trips"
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
mod accounts;
pub mod address;
pub mod admin;
mod allowance;
mod audit;
mod auth;
mod callers;
pub mod cli;
pub mod client;
pub mod custody;
mod dispatch;
mod failure;
mod flags;
pub mod holder;
pub mod io_file;
mod link;
mod login_log;
mod product;
pub mod secret_line;
pub mod server_config;
mod service;
#[cfg(feature = "test-support")]
mod test_hooks;
mod worker;

pub use address::GatewayAddress;
pub use failure::{Failure, FailureKind, Result};
pub use link::{GatewayUnavailable, local_address, verify_holder};
pub use plakd_accounts::home::AccountHome;
pub use server_config::{ServerConfig, default_socket};

use std::io::Write;
use std::net::SocketAddr;

use plakd_accounts::home::SecretHome;

use plakous::gateway::protocol::GatewayAccount;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse, CallerRow, DisableTarget};
use plakous::gateway::protocol::scope::{CallerId, Capability, ScopeSet, SourceNet};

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
pub fn serve(home: &AccountHome) -> std::result::Result<(), String> {
    install_client_identity()?;
    let config = ServerConfig::load(home)?;
    ServerConfig::require_host_state_root(&config.state_root)?;
    service::Gateway::open_with(home, config)?.serve_foreground()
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

pub fn status_text(home: &dyn SecretHome, address: &GatewayAddress) -> Result<String> {
    let versions = client::versions(address)?;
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
    let persisted = flags::Flags::load(&server_config::flags_path(home))
        .map_or_else(|_| "unavailable".to_owned(), |flags| flags.summary());
    lines.push(format!(
        "persisted flags {persisted} (active flags may differ)"
    ));
    Ok(lines.join("\n"))
}

pub fn audit_text(
    home: &dyn SecretHome,
    since: Option<&str>,
    caller: Option<&str>,
) -> Result<String, String> {
    let since = since.map(audit::parse_since).transpose()?;
    if let Ok(address) = local_address(home)
        && let Ok(versions) = client::versions(&address)
        && let Some(count @ 1..) = audit::published_failures(
            &server_config::audit_failures_path(home),
            versions.instance.as_str(),
        )
    {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "audit append failures {count}");
    }
    let lines = audit::read_lines(&server_config::audit_dir(home), since, caller)
        .map_err(|error| error.to_string())?;
    Ok(lines.join("\n"))
}

/// The scopes `caller add` grants: one `relay:<accounts>` per `--relay`
/// (every account without one), one `admin:<accounts>` per `--admin` and one
/// `login:<accounts>` per `--login`.
/// Each names `*`, `<kind>/*` or one exact account, as the gateway's own
/// scope grammar does.
fn caller_scopes(relay: &[String], admin: &[String], login: &[String]) -> Result<ScopeSet, String> {
    let every = ["*".to_owned()];
    let relay = if relay.is_empty() { &every[..] } else { relay };
    let mut scopes = scopes_of("relay", relay)?;
    scopes.extend(scopes_of("admin", admin)?);
    scopes.extend(scopes_of("login", login)?);
    ScopeSet::parse(&scopes.join(",")).map_err(|error| error.to_string())
}

/// One `<capability>:<accounts>` scope for each of `accounts`.
fn scopes_of(capability: &str, accounts: &[String]) -> Result<Vec<String>, String> {
    let scope = |accounts: &String| {
        // Each grants one scope; a comma would smuggle in another.
        if accounts.contains(',') {
            return Err(format!(
                "{capability} {accounts:?} names more than one scope"
            ));
        }
        Ok(format!("{capability}:{accounts}"))
    };
    accounts.iter().map(scope).collect()
}

/// One service verb's admin call: a refusal becomes the operator's
/// `<verb> refused: …` failure; any other answer is the verb's to read.
fn service_call(
    address: &GatewayAddress,
    verb: &str,
    request: &AdminRequest,
) -> Result<AdminResponse> {
    match client::admin::<AdminResponse>(address, request)? {
        AdminResponse::Refused { refusal } => Err(format!("{verb} refused: {refusal:?}").into()),
        response => Ok(response),
    }
}

fn unexpected<T>(verb: &str) -> Result<T> {
    Err(format!("{verb} returned an unexpected response").into())
}

pub fn caller_add(
    address: &GatewayAddress,
    id: &str,
    sources: &[String],
    relay: &[String],
    admin: &[String],
    login: &[String],
    key_out: Option<&std::path::Path>,
    stdout: &mut dyn Write,
) -> Result<()> {
    let caller = CallerId::new(id.to_owned()).map_err(|error| error.to_string())?;
    let scopes = caller_scopes(relay, admin, login)?;
    let sources = sources
        .iter()
        .map(|source| SourceNet::parse(source).map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let request = AdminRequest::CallerAdd {
        caller,
        scopes,
        sources,
    };
    let AdminResponse::CallerKeyIssued { caller, key } =
        service_call(address, "caller add", &request)?
    else {
        return unexpected("caller add");
    };
    if let Some(path) = key_out {
        io_file::write_private(path, key.expose().as_bytes()).map_err(|error| error.to_string())?;
        writeln!(stdout, "caller {} key written", caller.as_str())
    } else {
        writeln!(stdout, "{}", key.expose())
    }
    .map_err(|error| error.to_string().into())
}

fn callers(address: &GatewayAddress) -> Result<Vec<CallerRow>> {
    match service_call(address, "caller list", &AdminRequest::CallerList {})? {
        AdminResponse::Callers { callers } => Ok(callers),
        _ => unexpected("caller list"),
    }
}

/// `scopes` with the permission to sign in to `accounts` too, or without it for
/// any when there are none.
fn with_login(scopes: &ScopeSet, accounts: &[String]) -> Result<ScopeSet, String> {
    let kept = scopes.scopes().iter();
    let mut scopes: Vec<_> = kept
        .filter(|scope| !accounts.is_empty() || scope.capability != Capability::Login)
        .map(ToString::to_string)
        .collect();
    for scope in scopes_of("login", accounts)? {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    if scopes.is_empty() {
        return Err("the caller may do nothing else; use `caller rm`".to_owned());
    }
    ScopeSet::parse(&scopes.join(",")).map_err(|error| error.to_string())
}

/// Allows a caller to sign in to `accounts` too, or to none when there are
/// none. Its key and its other scopes stay.
pub fn caller_login(
    address: &GatewayAddress,
    id: &str,
    accounts: &[String],
    stdout: &mut dyn Write,
) -> Result<()> {
    let row = callers(address)?
        .into_iter()
        .find(|row| row.caller.as_str() == id && row.revoked_at_unix_ms.is_none())
        .ok_or_else(|| format!("no caller {id:?}"))?;
    let request = AdminRequest::CallerScopes {
        caller: row.caller,
        scopes: with_login(&row.scopes, accounts)?,
    };
    match service_call(address, "caller login", &request)? {
        AdminResponse::CallerChanged { caller, scopes } => {
            writeln!(stdout, "{} {scopes}", caller.as_str())
                .map_err(|error| Failure::new(error.to_string()))
        }
        _ => unexpected("caller login"),
    }
}

pub fn caller_list(address: &GatewayAddress, stdout: &mut dyn Write) -> Result<()> {
    for caller in callers(address)? {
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
    match service_call(address, "caller rm", &AdminRequest::CallerRemove { caller })? {
        AdminResponse::CallerRemoved { .. } => Ok(()),
        _ => unexpected("caller rm"),
    }
}

pub fn caller_rotate(address: &GatewayAddress, id: &str, stdout: &mut dyn Write) -> Result<()> {
    let caller = CallerId::new(id.to_owned()).map_err(|error| error.to_string())?;
    let request = AdminRequest::CallerRotate { caller };
    match service_call(address, "caller rotate", &request)? {
        AdminResponse::CallerKeyIssued { key, .. } => {
            writeln!(stdout, "{}", key.expose()).map_err(|error| Failure::new(error.to_string()))
        }
        _ => unexpected("caller rotate"),
    }
}

pub fn set_flag(
    address: &GatewayAddress,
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
    match service_call(address, "gateway flag", &request)? {
        AdminResponse::Disabled {} | AdminResponse::Enabled {} => Ok(()),
        _ => unexpected("gateway flag"),
    }
}

pub fn drain(address: &GatewayAddress) -> Result<()> {
    match service_call(address, "drain", &AdminRequest::Drain {})? {
        AdminResponse::Draining {} => Ok(()),
        _ => unexpected("drain"),
    }
}

pub fn check(address: &GatewayAddress, stdout: &mut dyn Write) -> Result<()> {
    let versions = client::versions(address)?;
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
    for account in admin::listed_accounts(address)? {
        writeln!(stdout, "account {account}").map_err(|error| error.to_string())?;
    }
    Ok(())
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

#[cfg(test)]
mod tests;
