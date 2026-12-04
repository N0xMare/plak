//! Account commands when a gateway holds the store.
//!
//! The command prints `via gateway <label>` and sends the admin verb.

use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use crate::hosted::account::AccountRef;
use crate::hosted::error::{CliFailure, CliFailureKind, CliResult, ProcessOutcome};
use plakous::gateway::protocol::admin::{
    AdminRefusal, AdminRequest, AdminResponse, LoginMethod, LoginPhase, LogoutMode,
};
use plakous::gateway::protocol::facts::{CredentialStatus, KeySource};
use plakous::gateway::protocol::{BoundedText, GatewayAccount, SecretText};
use plakous::subscriptions::{NativeLoginMode, NativeSubscriptions};

use super::AdminLink;
use super::address::GatewayAddress;
use super::client;
use crate::command::Command;
use crate::commands::login::read_remote_authorization_interactive;
use crate::commands::login_flow::{LoginUi as _, SystemLoginUi};
use crate::presentation::MAX_REMOTE_AUTHORIZATION_INPUT_BYTES;
use crate::shell::services::Services;
use crate::terminal_application::read_terminal_secret_line;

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
    let link = AdminLink::for_cli(services.paths()?).map_err(CliFailure::new)?;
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
        Command::AccountsList => list_accounts(address, key, stdout),
        Command::AccountsRemove { account, confirmed } => remove_account(
            address,
            key,
            account.as_str(),
            *confirmed,
            stdin,
            stdout,
            stderr,
        ),
        Command::KeySet { account } => key_set(address, key, account.as_str(), stdin, stderr),
        Command::KeyClear { account } => {
            changed(
                address,
                key,
                AdminRequest::KeyClear {
                    account: account_of(account.as_str())?,
                },
            )?;
            writeln!(stdout, "cleared").map_err(|_| CliFailure::new("stdout failed"))?;
            Ok(ProcessOutcome::Success)
        }
        Command::KeyStatus { account } => status(
            address,
            key,
            account.as_ref().map(AccountRef::as_str),
            stdout,
        ),
        Command::AuthStatus(account) => status(address, key, Some(account.as_str()), stdout),
        Command::StatusAll => status(address, key, None, stdout),
        Command::AuthRefresh(account) => refresh(address, key, account.as_str(), stdout),
        Command::AuthLogout {
            provider,
            local_only,
        } => logout(address, key, provider.as_str(), *local_only, stdout),
        Command::AuthLogin { provider, mode } => {
            login(address, key, provider.as_str(), *mode, stdin, stderr)
        }
        Command::Usage { account, .. } => usage(address, key, account.as_ref(), stdout),
        _ => Ok(ProcessOutcome::Success),
    }
}

fn list_accounts(
    address: &GatewayAddress,
    key: Option<&str>,
    stdout: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    for account in listed_accounts(address, key)? {
        writeln!(stdout, "{account}").map_err(|_| CliFailure::new("stdout failed"))?;
    }
    Ok(ProcessOutcome::Success)
}

fn listed_accounts(address: &GatewayAddress, key: Option<&str>) -> CliResult<Vec<GatewayAccount>> {
    match ask(address, key, AdminRequest::List {})? {
        AdminResponse::Accounts { accounts } => Ok(accounts),
        other => unexpected(other),
    }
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

fn remove_account(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    confirmed: bool,
    stdin: &mut dyn io::BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    if !confirmed {
        writeln!(stderr, "Remove {account}? Type {account} to confirm:")
            .map_err(|_| CliFailure::new("stderr failed"))?;
        let mut answer = String::new();
        stdin
            .read_line(&mut answer)
            .map_err(|_| CliFailure::new("stdin failed"))?;
        if answer.trim() != account {
            return Err(CliFailure::new(
                "account removal was not confirmed; nothing changed",
            ));
        }
    }
    changed(
        address,
        key,
        AdminRequest::Remove {
            account: account_of(account)?,
        },
    )?;
    writeln!(stdout, "{account}: removed").map_err(|_| CliFailure::new("stdout failed"))?;
    Ok(ProcessOutcome::Success)
}

fn key_set(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    stdin: &mut dyn io::BufRead,
    stderr: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    write!(stderr, "API key for {account} (input hidden): ")
        .map_err(|_| CliFailure::new("stderr failed"))?;
    stderr
        .flush()
        .map_err(|_| CliFailure::new("stderr failed"))?;
    let secret = read_terminal_secret_line(stdin, stderr, MAX_REMOTE_AUTHORIZATION_INPUT_BYTES)
        .map_err(|_| CliFailure::new("could not read API key"))?;
    let secret = SecretText::new(zeroize::Zeroizing::new(secret.as_str().to_owned()))
        .map_err(|error| CliFailure::new(error.to_string()))?;
    changed(
        address,
        key,
        AdminRequest::KeySet {
            account: account_of(account)?,
            secret,
        },
    )?;
    writeln!(
        stderr,
        "stored API key for {account} (fingerprint only on status)"
    )
    .map_err(|_| CliFailure::new("stderr failed"))?;
    Ok(ProcessOutcome::Success)
}

fn status(
    address: &GatewayAddress,
    key: Option<&str>,
    account: Option<&str>,
    stdout: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    account_rows(address, key, account, stdout, status_cell)
}

fn status_cell(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &GatewayAccount,
) -> CliResult<String> {
    let response = ask(
        address,
        key,
        AdminRequest::Status {
            accounts: vec![account.clone()],
        },
    )?;
    let AdminResponse::Status { rows } = response else {
        return unexpected(response);
    };
    let [row] = rows.as_slice() else {
        return Err(CliFailure::new("the gateway did not return one status row"));
    };
    if row.facts.account != *account {
        return Err(CliFailure::new(
            "the gateway returned status for a different account",
        ));
    }
    let source =
        row.facts
            .key
            .as_ref()
            .map_or_else(String::new, |key| match (&key.source, &key.env_var) {
                (KeySource::Environment, Some(variable)) => {
                    format!(" source=environment ({})", variable.as_str())
                }
                (KeySource::Environment, None) => " source=environment".to_owned(),
                (KeySource::File, _) => " source=file".to_owned(),
                (KeySource::Missing, _) => " source=missing".to_owned(),
            });
    // Same fingerprint as in-process key status, for comparison across custody flips.
    let fingerprint = row
        .facts
        .key
        .as_ref()
        .and_then(|key| key.fingerprint.as_ref())
        .map_or_else(String::new, |fingerprint| {
            format!(" fingerprint={}", fingerprint.as_str())
        });
    Ok(format!(
        "credential={}{source}{fingerprint}",
        credential_word(row.facts.credential.status)
    ))
}

fn refresh(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    stdout: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    match ask(
        address,
        key,
        AdminRequest::Refresh {
            account: account_of(account)?,
        },
    )? {
        AdminResponse::Refreshed { facts } => {
            writeln!(
                stdout,
                "{account}: credential={}",
                credential_word(facts.credential.status)
            )
            .map_err(|_| CliFailure::new("stdout failed"))?;
            Ok(ProcessOutcome::Success)
        }
        other => unexpected(other),
    }
}

fn logout(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    local_only: bool,
    stdout: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    let mode = if local_only {
        LogoutMode::Local
    } else {
        LogoutMode::Remote
    };
    match ask(
        address,
        key,
        AdminRequest::Logout {
            account: account_of(account)?,
            mode,
        },
    )? {
        AdminResponse::Changed {
            remote_grant_may_remain,
            ..
        } => {
            let tail = if remote_grant_may_remain == Some(true) {
                "; the remote grant may remain active"
            } else {
                ""
            };
            writeln!(stdout, "{account}: logged out{tail}")
                .map_err(|_| CliFailure::new("stdout failed"))?;
            Ok(ProcessOutcome::Success)
        }
        other => unexpected(other),
    }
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
        return unexpected(response);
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

fn account_rows(
    address: &GatewayAddress,
    key: Option<&str>,
    account: Option<&str>,
    stdout: &mut dyn Write,
    cell: impl Fn(&GatewayAddress, Option<&str>, &GatewayAccount) -> CliResult<String>,
) -> CliResult<ProcessOutcome> {
    let all = account.is_none();
    let accounts = match account {
        Some(account) => vec![account_of(account)?],
        None => listed_accounts(address, key)?,
    };
    for account in accounts {
        let detail = match cell(address, key, &account) {
            Ok(detail) => detail,
            Err(error) if all && error.code() != Some("gateway_unavailable") => {
                format!("error={}", error.message())
            }
            Err(error) => return Err(error),
        };
        writeln!(stdout, "{account}: {detail}").map_err(|_| CliFailure::new("stdout failed"))?;
    }
    Ok(ProcessOutcome::Success)
}

fn login(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    mode: NativeLoginMode,
    stdin: &mut dyn io::BufRead,
    stderr: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    if mode == NativeLoginMode::Browser {
        writeln!(
            stderr,
            "{account}: the gateway runs the remote login; a browser callback cannot reach its store"
        )
        .map_err(|_| CliFailure::new("stderr failed"))?;
    }
    let revision = accepted_notice(account, stdin, stderr)?;
    let mut replace_newer = false;
    loop {
        let response = ask(
            address,
            key,
            AdminRequest::LoginStart {
                account: account_of(account)?,
                notice_revision: bounded(&revision)?,
                replace_newer,
            },
        )?;
        if !replace_newer
            && matches!(
                &response,
                AdminResponse::Refused {
                    refusal: AdminRefusal::WrittenByNewerBuild {},
                }
            )
        {
            writeln!(stderr, "a newer build wrote this login. Replace it? [y/N]")
                .map_err(|_| CliFailure::new("stderr failed"))?;
            let mut answer = String::new();
            stdin
                .read_line(&mut answer)
                .map_err(|_| CliFailure::new("stdin failed"))?;
            if !answer.trim().eq_ignore_ascii_case("y") {
                return Err(CliFailure::classified(
                    CliFailureKind::Auth,
                    "login was not replaced; nothing changed",
                ));
            }
            replace_newer = true;
            continue;
        }
        return finish_login(address, key, response, mode, stdin, stderr);
    }
}

fn finish_login(
    address: &GatewayAddress,
    key: Option<&str>,
    response: AdminResponse,
    mode: NativeLoginMode,
    stdin: &mut dyn io::BufRead,
    stderr: &mut dyn Write,
) -> CliResult<ProcessOutcome> {
    let AdminResponse::Challenge {
        attempt,
        method,
        authorize_url,
        user_code,
        warning,
        ..
    } = response
    else {
        return unexpected(response);
    };
    if let Some(warning) = warning {
        writeln!(stderr, "{}", warning.as_str()).map_err(|_| CliFailure::new("stderr failed"))?;
    }
    let mut ui = SystemLoginUi;
    ui.present_url(
        stderr,
        authorize_url.expose(),
        "gateway",
        method == LoginMethod::Paste,
    )
    .map_err(|_| CliFailure::new("stderr failed"))?;
    if mode == NativeLoginMode::Browser && !ui.ssh_session_detected() {
        let _ = ui.open_browser(authorize_url.expose());
    }
    if let Some(code) = user_code.as_ref() {
        writeln!(stderr, "code {}", code.expose()).map_err(|_| CliFailure::new("stderr failed"))?;
    }
    if method == LoginMethod::Paste {
        write!(stderr, "paste the provider response (input hidden): ")
            .map_err(|_| CliFailure::new("stderr failed"))?;
        stderr
            .flush()
            .map_err(|_| CliFailure::new("stderr failed"))?;
        let pasted = read_remote_authorization_interactive(
            stdin,
            stderr,
            authorize_url.expose(),
            MAX_REMOTE_AUTHORIZATION_INPUT_BYTES,
            &mut ui,
        )?;
        let pasted = SecretText::new(zeroize::Zeroizing::new(pasted.as_str().to_owned()))
            .map_err(|error| CliFailure::new(error.to_string()))?;
        return finish_progress(ask(
            address,
            key,
            AdminRequest::LoginComplete { attempt, pasted },
        )?);
    }
    let waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    ui.wait_reminder("gateway".to_owned(), waiting.clone());
    let result = (|| {
        for _ in 0..900 {
            thread::sleep(Duration::from_millis(1100));
            let progress = ask(
                address,
                key,
                AdminRequest::LoginPoll {
                    attempt: attempt.clone(),
                },
            )?;
            if terminal_phase(&progress) {
                return finish_progress(progress);
            }
        }
        let _ = ask(address, key, AdminRequest::LoginCancel { attempt });
        Err(CliFailure::classified(
            CliFailureKind::Auth,
            "the login attempt expired",
        ))
    })();
    waiting.store(false, std::sync::atomic::Ordering::Release);
    result
}

fn finish_progress(response: AdminResponse) -> CliResult<ProcessOutcome> {
    match response {
        AdminResponse::Progress {
            phase: LoginPhase::Succeeded,
            ..
        } => Ok(ProcessOutcome::Success),
        AdminResponse::Progress { phase, warning, .. } => Err(CliFailure::classified(
            CliFailureKind::Auth,
            format!(
                "login {phase:?}{}",
                warning
                    .map(|text| format!(" ({})", text.as_str()))
                    .unwrap_or_default()
            ),
        )),
        other => unexpected(other),
    }
}

fn terminal_phase(response: &AdminResponse) -> bool {
    matches!(
        response,
        AdminResponse::Progress {
            phase: LoginPhase::Succeeded
                | LoginPhase::Failed
                | LoginPhase::OutcomeUnknown
                | LoginPhase::Cancelled
                | LoginPhase::Expired,
            ..
        } | AdminResponse::Refused { .. }
    )
}

fn accepted_notice(
    account: &str,
    stdin: &mut dyn io::BufRead,
    stderr: &mut dyn Write,
) -> CliResult<String> {
    let parsed: AccountRef = account.parse().map_err(
        |error: crate::hosted::capabilities::AccountAdmissionError| {
            CliFailure::new(error.to_string())
        },
    )?;
    let provider = crate::commands::application::native_provider(&parsed)?;
    let notice = NativeSubscriptions::notice(provider)
        .map_err(|error| CliFailure::classified(CliFailureKind::Auth, error.to_string()))?;
    writeln!(
        stderr,
        "{account} compatibility profile {} revision {}. Continue? [y/N]",
        notice.profile_id(),
        notice.notice_revision()
    )
    .map_err(|_| CliFailure::new("stderr failed"))?;
    let mut answer = String::new();
    stdin
        .read_line(&mut answer)
        .map_err(|_| CliFailure::new("stdin failed"))?;
    if answer.trim().eq_ignore_ascii_case("y") || answer.trim() == notice.notice_revision() {
        Ok(notice.notice_revision().to_owned())
    } else {
        Err(CliFailure::classified(
            CliFailureKind::Auth,
            format!("compatibility confirmation was declined; nothing was sent to {account}"),
        ))
    }
}

fn changed(address: &GatewayAddress, key: Option<&str>, request: AdminRequest) -> CliResult<()> {
    match ask(address, key, request)? {
        AdminResponse::Changed { .. } => Ok(()),
        other => unexpected(other),
    }
}

fn ask(
    address: &GatewayAddress,
    key: Option<&str>,
    request: AdminRequest,
) -> CliResult<AdminResponse> {
    client::admin(address, key, &request)
}

fn account_of(account: &str) -> CliResult<GatewayAccount> {
    GatewayAccount::new(account.to_owned()).map_err(|error| CliFailure::new(error.to_string()))
}

fn bounded(text: &str) -> CliResult<BoundedText<128>> {
    BoundedText::new(text.to_owned()).map_err(|error| CliFailure::new(error.to_string()))
}

fn unexpected<T>(response: AdminResponse) -> CliResult<T> {
    match response {
        AdminResponse::Refused { refusal } => Err(CliFailure::classified(
            CliFailureKind::Auth,
            refusal_text(&refusal),
        )),
        _ => Err(CliFailure::new(
            "the gateway returned an unexpected admin response",
        )),
    }
}

fn refusal_text(refusal: &AdminRefusal) -> String {
    match refusal {
        AdminRefusal::EnvironmentOverride { variable } => {
            environment_override_message(variable.as_str())
        }
        AdminRefusal::LocalAdminRequired {} => {
            "replacing an account or this verb needs the local administrator".to_owned()
        }
        other => format!("{other:?}").to_lowercase().replace(' ', "_"),
    }
}

fn environment_override_message(variable: &str) -> String {
    format!("the gateway environment variable {variable} overrides the stored key")
}

fn credential_word(status: CredentialStatus) -> &'static str {
    match status {
        CredentialStatus::SignedOut => "signed-out",
        CredentialStatus::Ready => "ready",
        CredentialStatus::RefreshRequired => "refresh-required",
        CredentialStatus::Refreshing => "refreshing",
        CredentialStatus::Quarantined => "quarantined",
        CredentialStatus::LoginRequired => "login-required",
        CredentialStatus::ProfileChanged => "profile-changed",
        CredentialStatus::WrittenByNewerBuild => "written-by-newer-build",
        CredentialStatus::Revoked => "revoked",
    }
}

#[cfg(test)]
mod probe_tests;
