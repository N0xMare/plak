//! Account commands when a gateway holds the store.
//!
//! The command prints `via gateway <label>` and sends the admin verb.

use std::io::{self, Write};

use crate::hosted::account::AccountRef;
use crate::hosted::error::{CliFailure, CliFailureKind, CliResult, ProcessOutcome};
use plakd_gateway::admin::{
    self, LoginPrompt, account_of, ask, environment_override_message, listed_accounts,
};
use plakous::gateway::protocol::GatewayAccount;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};
use plakous::subscriptions::NativeLoginMode;

use super::AdminLink;
use super::address::GatewayAddress;
use super::client;
use crate::command::Command;
use crate::commands::login::read_remote_authorization_interactive;
use crate::commands::login_flow::{LoginUi as _, SystemLoginUi};
use crate::presentation::MAX_REMOTE_AUTHORIZATION_INPUT_BYTES;
use crate::shell::services::Services;

/// Forwards an account command to the separate gateway.
/// `Ok(None)` means the command runs in this process: it is not an account
/// command, or it dispatches model traffic (`run`, `continue`, `models`),
/// whose routes take this process's gateway custody themselves.
pub(crate) fn try_remote_account(
    services: &Services,
    command: &Command,
    stdin: &mut dyn io::BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> CliResult<Option<ProcessOutcome>> {
    if !is_account_command(command) {
        return Ok(None);
    }
    if matches!(command, Command::StatusAll) {
        if let Err(error) = crate::runtime_headroom::write_status(services.paths()?, stderr, false)
        {
            writeln!(stderr, "Runtime store headroom unavailable: {error}")
                .map_err(|_| CliFailure::new("stderr failed"))?;
        }
        crate::session_attention::write_status(services.paths()?, stdout)
            .map_err(|_| CliFailure::new("stdout failed"))?;
    }
    let review_scope = match command {
        Command::StatusAll => Some(None),
        Command::AuthStatus(account)
        | Command::KeyStatus {
            account: Some(account),
        } => Some(Some(account.vertical().as_str())),
        _ => None,
    };
    let link = super::admin_link_for_cli(services.paths()?).map_err(CliFailure::new)?;
    if let Command::StatusProbe(accounts) = command {
        return probe(link, accounts, stdout).map(Some);
    }
    let address = &link.address;
    let key = link.key();
    client::versions(address, key)?;
    writeln!(stdout, "via gateway {}", address.label())
        .map_err(|_| CliFailure::new("stdout failed"))?;
    let outcome = dispatch(address, key, command, stdin, stdout, stderr)?;
    if let Some(route) = review_scope {
        crate::provider_review::write_warnings(
            stdout,
            crate::provider_review::notices(services.now_unix_seconds(), route),
        )
        .map_err(|_| CliFailure::new("stdout failed"))?;
    }
    Ok(Some(outcome))
}

pub(crate) fn is_account_command(command: &Command) -> bool {
    matches!(
        command,
        Command::AuthStatus(_)
            | Command::AuthLogin { .. }
            | Command::AuthRefresh(_)
            | Command::AuthLogout { .. }
            | Command::KeySet { .. }
            | Command::KeyClear { .. }
            | Command::KeyStatus { .. }
            | Command::AccountsList
            | Command::AccountsRemove { .. }
            | Command::StatusAll
            | Command::StatusProbe(_)
            | Command::Usage {
                session_id: None,
                ..
            }
    )
}

fn dispatch(
    address: &GatewayAddress,
    key: Option<&str>,
    command: &Command,
    stdin: &mut dyn io::BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    match command {
        Command::AccountsList => list_accounts(address, key, stdout)?,
        Command::AccountsRemove { account, confirmed } => admin::remove(
            address,
            key,
            account.as_str(),
            *confirmed,
            stdin,
            stdout,
            stderr,
        )?,
        Command::KeySet { account } => {
            admin::key_set(address, key, account.as_str(), stdin, stderr)?;
        }
        Command::KeyClear { account } => admin::key_clear(address, key, account.as_str(), stdout)?,
        Command::KeyStatus { account } => admin::status(
            address,
            key,
            account.as_ref().map(AccountRef::as_str),
            stdout,
        )?,
        Command::AuthStatus(account) => {
            admin::status(address, key, Some(account.as_str()), stdout)?;
        }
        Command::StatusAll => admin::status(address, key, None, stdout)?,
        Command::AuthRefresh(account) => admin::refresh(address, key, account.as_str(), stdout)?,
        Command::AuthLogout {
            provider,
            local_only,
        } => admin::logout(address, key, provider.as_str(), *local_only, stdout)?,
        Command::AuthLogin { provider, mode } => {
            if *mode == NativeLoginMode::Browser {
                writeln!(
                    stderr,
                    "{provider}: the gateway runs the remote login; a browser callback cannot reach its store"
                )
                .map_err(|_| CliFailure::new("stderr failed"))?;
            }
            let mut prompt = TerminalLogin {
                mode: *mode,
                stdin,
                stderr,
                ui: SystemLoginUi,
                waiting: None,
            };
            admin::login(address, key, provider.as_str(), &mut prompt)?;
        }
        Command::Usage { account, .. } => return usage(address, key, account.as_ref(), stdout),
        _ => {}
    }
    Ok(ProcessOutcome::Success)
}

/// A gateway login's prompts on `plakd`'s terminal: the URL presentation,
/// browser launch, paste reader and wait reminder of a local login.
struct TerminalLogin<'a> {
    mode: NativeLoginMode,
    stdin: &'a mut dyn io::BufRead,
    stderr: &'a mut dyn Write,
    ui: SystemLoginUi,
    waiting: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl LoginPrompt for TerminalLogin<'_> {
    fn answer(&mut self, question: &str) -> plakd_gateway::Result<String> {
        writeln!(self.stderr, "{question}")
            .map_err(|_| plakd_gateway::Failure::new("stderr failed"))?;
        let mut answer = String::new();
        self.stdin
            .read_line(&mut answer)
            .map_err(|_| plakd_gateway::Failure::new("stdin failed"))?;
        Ok(answer)
    }

    fn note(&mut self, text: &str) -> plakd_gateway::Result<()> {
        writeln!(self.stderr, "{text}").map_err(|_| plakd_gateway::Failure::new("stderr failed"))
    }

    fn present(
        &mut self,
        url: &str,
        user_code: Option<&str>,
        paste: bool,
    ) -> plakd_gateway::Result<()> {
        let failed = |_| plakd_gateway::Failure::new("stderr failed");
        self.ui
            .present_url(self.stderr, url, "gateway", paste)
            .map_err(failed)?;
        if self.mode == NativeLoginMode::Browser && !self.ui.ssh_session_detected() {
            let _ = self.ui.open_browser(url);
        }
        if let Some(code) = user_code {
            writeln!(self.stderr, "code {code}").map_err(failed)?;
        }
        if paste {
            write!(self.stderr, "paste the provider response (input hidden): ").map_err(failed)?;
            self.stderr.flush().map_err(failed)?;
        }
        Ok(())
    }

    fn paste(&mut self, url: &str) -> plakd_gateway::Result<zeroize::Zeroizing<String>> {
        read_remote_authorization_interactive(
            self.stdin,
            self.stderr,
            url,
            MAX_REMOTE_AUTHORIZATION_INPUT_BYTES,
            &mut self.ui,
        )
        .map(|line| zeroize::Zeroizing::new(line.as_str().to_owned()))
        .map_err(|failure| plakd_gateway::Failure::new(failure.message()))
    }

    fn waiting(&mut self, waiting: bool) {
        if waiting {
            let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            self.ui.wait_reminder("gateway".to_owned(), flag.clone());
            self.waiting = Some(flag);
        } else if let Some(flag) = self.waiting.take() {
            flag.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

fn list_accounts(
    address: &GatewayAddress,
    key: Option<&str>,
    stdout: &mut dyn Write,
) -> CliResult<()> {
    for account in listed_accounts(address, key)? {
        writeln!(stdout, "{account}").map_err(|_| CliFailure::new("stdout failed"))?;
    }
    Ok(())
}

fn probe(
    link: AdminLink,
    selected: &[AccountRef],
    stdout: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    let mut accounts = if selected.is_empty() {
        listed_accounts(&link.address, link.key())?
    } else {
        selected
            .iter()
            .map(|account| account_of(account.as_str()))
            .collect::<Result<_, _>>()?
    };
    accounts.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
    accounts.dedup();
    let host = super::HostCustody::from_admin(link)?;
    let gateway = host
        .gateway()
        .ok_or_else(|| CliFailure::new("missing probe gateway"))?;
    let runtime = plakous::application::ApplicationExecutor::new()
        .map_err(|error| CliFailure::new(error.to_string()))?;
    let mut failure = None;
    for account in accounts {
        let check = runtime
            .block_on(gateway.probe_credential(account.as_str()))
            .map_err(|error| CliFailure::new(error.to_string()))?;
        let kind = render_probe(stdout, account.as_str(), !selected.is_empty(), check)?;
        if kind.is_some() && failure != Some(CliFailureKind::Auth) {
            failure = kind;
        }
    }
    probe_outcome(failure)
}

fn probe_outcome(failure: Option<CliFailureKind>) -> CliResult<ProcessOutcome> {
    match failure {
        Some(kind) => Err(CliFailure::classified(
            kind,
            "credential health check did not pass",
        )),
        None => Ok(ProcessOutcome::Success),
    }
}

fn render_probe(
    stdout: &mut dyn Write,
    account: &str,
    selected: bool,
    check: Result<(), plakous::gateway::CredentialProbeFailure>,
) -> CliResult<Option<CliFailureKind>> {
    use crate::commands::support::{
        credential_not_ready_for, credential_status_name, custody_credential_state,
    };
    use crate::presentation::CredentialState as S;
    use plakous::gateway::CredentialProbeFailure as F;

    let Err(failure) = check else {
        writeln!(stdout, "{account}\tok").map_err(|_| CliFailure::new("stdout failed"))?;
        return Ok(None);
    };
    let repair = |environment| {
        if environment && let Some(variable) = crate::home::secrets::env_var_for_account(account) {
            return format!(
                "{}; replace it, or unset it at the gateway and run `plakd key set {account}`",
                environment_override_message(variable)
            );
        }
        let command = if crate::product_secrets::is_api_key_account(account) {
            "key set"
        } else {
            "login"
        };
        format!("run `plakd {command} {account}`")
    };
    let retry = || {
        format!(
            "retry `plakd status --probe {account}` after checking gateway and provider availability"
        )
    };
    let auth = Some(CliFailureKind::Auth);
    let unavailable = Some(CliFailureKind::GatewayUnavailable);
    let (status, reason, message, kind) = match failure {
        F::NotConfigured => (
            "not configured",
            "credential-missing".to_owned(),
            repair(false),
            selected.then_some(CliFailureKind::Auth),
        ),
        F::Unsupported => (
            "not verifiable",
            "no-pinned-probe".to_owned(),
            "this route has no non-inference probe".to_owned(),
            None,
        ),
        F::NotReady(state) => {
            let state = custody_credential_state(state);
            let (status, kind) = match state {
                S::RefreshRequired => ("expired", auth),
                S::Refreshing => ("unreachable", unavailable),
                _ => ("unauthorized", auth),
            };
            (
                status,
                credential_status_name(state).to_owned(),
                credential_not_ready_for(account, state)
                    .message()
                    .to_owned(),
                kind,
            )
        }
        F::Unauthorized { environment } => (
            "unauthorized",
            "credential-rejected".to_owned(),
            repair(environment),
            auth,
        ),
        F::ProvisioningKey { environment } => (
            "unauthorized",
            "provisioning-key".to_owned(),
            format!("use an inference key; {}", repair(environment)),
            auth,
        ),
        F::LimitExhausted => (
            "unauthorized",
            "key-limit-exhausted".to_owned(),
            "raise the key limit in OpenRouter or wait for it to reset".to_owned(),
            auth,
        ),
        F::ScopeNotVerifiable => (
            "not verifiable",
            "usage-scope-forbidden".to_owned(),
            "the grant may still authorize inference; check its scopes before replacing it"
                .to_owned(),
            unavailable,
        ),
        F::ScopeDenied => (
            "unreachable",
            "gateway-scope-denied".to_owned(),
            "use a gateway caller with relay scope for this account".to_owned(),
            unavailable,
        ),
        F::FenceMoved | F::CredentialChanged => (
            "unreachable",
            "credential-changed".to_owned(),
            format!("retry `plakd status --probe {account}` once the credential settles"),
            unavailable,
        ),
        F::AccountChanged => (
            "unreachable",
            "account-changed".to_owned(),
            format!(
                "verify the account selection before retrying `plakd status --probe {account}`"
            ),
            unavailable,
        ),
        F::Upstream(code) => (
            "unreachable",
            format!("upstream-http-{code}"),
            retry(),
            unavailable,
        ),
        F::InvalidReply => (
            "unreachable",
            "invalid-reply".to_owned(),
            retry(),
            unavailable,
        ),
        F::Transport => ("unreachable", "transport".to_owned(), retry(), unavailable),
        _ => ("unreachable", "gateway".to_owned(), retry(), unavailable),
    };
    writeln!(stdout, "{account}\t{status}\t{reason}; {message}")
        .map_err(|_| CliFailure::new("stdout failed"))?;
    Ok(kind)
}

fn usage(
    address: &GatewayAddress,
    key: Option<&str>,
    account: Option<&AccountRef>,
    stdout: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    let all = account.is_none();
    let accounts = match account {
        Some(account) => vec![account_of(account.as_str())?],
        None => listed_accounts(address, key)?,
    };
    let mut limits = plakous_host_protocol::views::presentation::UsageLimitsView::default();
    for account in accounts {
        let vertical = crate::commands::usage::usage_vertical_for_account(account.as_str())
            .unwrap_or_else(|| {
                plakous_host_protocol::views::presentation::UsageVertical::new(
                    account.as_str(),
                    account.as_str(),
                )
            });
        let row = match usage_row(address, key, &account, &vertical) {
            Ok(row) => row,
            Err(error) if all && error.code() != Some("gateway_unavailable") => usage_observation(
                vertical,
                crate::hosted::subscription_usage::VerticalObservation::Unavailable(
                    error.message().to_owned(),
                ),
            )?,
            Err(error) => return Err(error),
        };
        limits.verticals.push(row);
    }
    crate::product_subscription_usage::write_limits(
        &limits,
        None,
        crate::local_time_zone(),
        stdout,
    )
    .map_err(|_| CliFailure::new("stdout failed"))?;
    writeln!(stdout, "\nTurn tokens and context capacity require `plakd usage --session <uuid>`; they are not subscription allowance.")
        .map_err(|_| CliFailure::new("stdout failed"))?;
    Ok(ProcessOutcome::Success)
}

fn usage_row(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &GatewayAccount,
    vertical: &plakous_host_protocol::views::presentation::UsageVertical,
) -> CliResult<plakous_host_protocol::views::presentation::VerticalUsageView> {
    use crate::hosted::subscription_usage::VerticalObservation;
    let response = ask(
        address,
        key,
        AdminRequest::Allowance {
            account: account.clone(),
        },
    )?;
    let AdminResponse::Allowance {
        account: returned,
        unavailable,
        view,
        observed_at_unix_ms,
    } = response
    else {
        return admin::unexpected(response).map_err(CliFailure::from);
    };
    if returned != *account {
        return Err(CliFailure::new(
            "the gateway returned allowance for a different account",
        ));
    }
    if let Some(reason) = &unavailable
        && !matches!(reason.as_str(), "not-connected" | "not-observed")
    {
        return usage_observation(
            vertical.clone(),
            VerticalObservation::Unavailable(reason.as_str().to_owned()),
        );
    }
    if let Some(value) = view {
        if account.kind() == "openrouter" {
            let observed = observed_at_unix_ms
                .ok_or_else(|| CliFailure::new("OpenRouter allowance has no observation time"))?;
            let usage =
                crate::openrouter_product::gateway_usage(value, observed, account.as_str())?;
            return usage_observation(vertical.clone(), usage);
        }
        let row: plakous_host_protocol::views::presentation::VerticalUsageView =
            serde_json::from_value(value)
                .map_err(|_| CliFailure::new("invalid gateway allowance view"))?;
        if row.vertical.account() != account.as_str() {
            return Err(CliFailure::new(
                "gateway allowance view names a different account",
            ));
        }
        return Ok(row);
    }
    let reason = unavailable
        .as_ref()
        .map_or("unavailable", |reason| reason.as_str());
    let observation = if matches!(reason, "not-connected" | "not-observed") {
        VerticalObservation::NotConnected
    } else {
        VerticalObservation::Unavailable(reason.to_owned())
    };
    usage_observation(vertical.clone(), observation)
}

fn usage_observation(
    vertical: plakous_host_protocol::views::presentation::UsageVertical,
    observation: crate::hosted::subscription_usage::VerticalObservation,
) -> CliResult<plakous_host_protocol::views::presentation::VerticalUsageView> {
    crate::hosted::subscription_usage::project_limits(
        [(vertical.clone(), observation)],
        plakous_host_protocol::views::presentation::SessionLedgerView::default(),
    )
    .verticals
    .into_iter()
    .find(|row| row.vertical == vertical)
    .ok_or_else(|| CliFailure::new("gateway allowance did not project a row"))
}

#[cfg(test)]
mod probe_tests;
