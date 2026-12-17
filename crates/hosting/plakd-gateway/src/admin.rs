//! The account verbs an operator sends a gateway's admin endpoint: status,
//! refresh, logout, login, API keys and removal, and the credential check
//! relayed through it. `plakd` sends them when a gateway holds its store;
//! `plak-gateway` sends them to its own service.

use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use plakd_accounts::AccountRef;
use plakous::gateway::protocol::admin::{
    AdminRefusal, AdminRequest, AdminResponse, LoginMethod, LoginPhase, LogoutMode,
};
use plakous::gateway::protocol::facts::{CredentialStatus, KeySource};
use plakous::gateway::protocol::{BoundedText, GatewayAccount, SecretText};
use plakous::gateway::{CredentialProbeFailure, GatewayCustody, GatewayEndpoint, SensitiveBytes};
use plakous::subscriptions::NativeSubscriptions;

use crate::address::GatewayAddress;
use crate::{Failure, FailureKind, Result};

/// The largest pasted login response or API key read from the terminal.
pub const MAX_SECRET_INPUT_BYTES: usize = 16 * 1024;

/// The operator's side of a login: answers, the challenge and the paste.
pub trait LoginPrompt {
    /// Asks `question` and returns the answer line.
    ///
    /// # Errors
    /// The terminal failed.
    fn answer(&mut self, question: &str) -> Result<String>;

    /// Shows a line that needs no answer.
    ///
    /// # Errors
    /// The terminal failed.
    fn note(&mut self, text: &str) -> Result<()>;

    /// Shows the challenge the gateway issued.
    ///
    /// # Errors
    /// The terminal failed.
    fn present(&mut self, url: &str, user_code: Option<&str>, paste: bool) -> Result<()>;

    /// Reads the provider response the operator pastes.
    ///
    /// # Errors
    /// The terminal failed or the operator cancelled.
    fn paste(&mut self, url: &str) -> Result<zeroize::Zeroizing<String>>;

    /// Called while a device-code login is polled and when it stops.
    fn waiting(&mut self, waiting: bool);
}

/// Every account the gateway holds.
///
/// # Errors
/// The gateway refused or did not answer.
pub fn listed_accounts(address: &GatewayAddress, key: Option<&str>) -> Result<Vec<GatewayAccount>> {
    match ask(address, key, AdminRequest::List {})? {
        AdminResponse::Accounts { accounts } => Ok(accounts),
        other => unexpected(other),
    }
}

/// `<account>: credential=…` for `account`, or for every account when
/// `None`; a per-account failure is a row when listing every account.
///
/// # Errors
/// The gateway refused or did not answer.
pub fn status(
    address: &GatewayAddress,
    key: Option<&str>,
    account: Option<&str>,
    stdout: &mut dyn Write,
) -> Result<()> {
    let all = account.is_none();
    let accounts = match account {
        Some(account) => vec![account_of(account)?],
        None => listed_accounts(address, key)?,
    };
    for account in accounts {
        let detail = match status_cell(address, key, &account) {
            Ok(detail) => detail,
            Err(error) if all && error.kind() != FailureKind::GatewayUnavailable => {
                format!("error={}", error.message())
            }
            Err(error) => return Err(error),
        };
        writeln!(stdout, "{account}: {detail}").map_err(|_| Failure::new("stdout failed"))?;
    }
    Ok(())
}

fn status_cell(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &GatewayAccount,
) -> Result<String> {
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
        return Err(Failure::new("the gateway did not return one status row"));
    };
    if row.facts.account != *account {
        return Err(Failure::new(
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

/// Refreshes `account`'s credential now.
///
/// # Errors
/// The gateway refused or did not answer.
pub fn refresh(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    stdout: &mut dyn Write,
) -> Result<()> {
    match ask(
        address,
        key,
        AdminRequest::Refresh {
            account: account_of(account)?,
        },
    )? {
        AdminResponse::Refreshed { facts } => writeln!(
            stdout,
            "{account}: credential={}",
            credential_word(facts.credential.status)
        )
        .map_err(|_| Failure::new("stdout failed")),
        other => unexpected(other),
    }
}

/// Logs `account` out, at the provider unless `local_only`.
///
/// # Errors
/// The gateway refused or did not answer.
pub fn logout(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    local_only: bool,
    stdout: &mut dyn Write,
) -> Result<()> {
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
                .map_err(|_| Failure::new("stdout failed"))
        }
        other => unexpected(other),
    }
}

/// Removes a named account after the operator types its name, unless
/// `confirmed`.
///
/// # Errors
/// The removal was not confirmed, or the gateway refused.
pub fn remove(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    confirmed: bool,
    stdin: &mut dyn io::BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<()> {
    if !confirmed {
        writeln!(stderr, "Remove {account}? Type {account} to confirm:")
            .map_err(|_| Failure::new("stderr failed"))?;
        let mut answer = String::new();
        stdin
            .read_line(&mut answer)
            .map_err(|_| Failure::new("stdin failed"))?;
        if answer.trim() != account {
            return Err(Failure::new(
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
    writeln!(stdout, "{account}: removed").map_err(|_| Failure::new("stdout failed"))
}

/// Stores the API key the operator types, with echo suppressed.
///
/// # Errors
/// The key could not be read, or the gateway refused.
pub fn key_set(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    stdin: &mut dyn io::BufRead,
    stderr: &mut dyn Write,
) -> Result<()> {
    write!(stderr, "API key for {account} (input hidden): ")
        .map_err(|_| Failure::new("stderr failed"))?;
    stderr.flush().map_err(|_| Failure::new("stderr failed"))?;
    let secret =
        crate::secret_line::read_terminal_secret_line(stdin, stderr, MAX_SECRET_INPUT_BYTES)
            .map_err(|_| Failure::new("could not read API key"))?;
    let secret = SecretText::new(zeroize::Zeroizing::new(secret.as_str().to_owned()))
        .map_err(|error| Failure::new(error.to_string()))?;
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
    .map_err(|_| Failure::new("stderr failed"))
}

/// Clears `account`'s stored API key.
///
/// # Errors
/// The gateway refused or did not answer.
pub fn key_clear(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    stdout: &mut dyn Write,
) -> Result<()> {
    changed(
        address,
        key,
        AdminRequest::KeyClear {
            account: account_of(account)?,
        },
    )?;
    writeln!(stdout, "cleared").map_err(|_| Failure::new("stdout failed"))
}

/// Checks each account's credential with the provider's read-only request,
/// relayed through the gateway so the credential never leaves it: one
/// `<account>: ok` or reason line each. Without `account`, every account
/// that holds a credential and has a check.
///
/// # Errors
/// The gateway did not answer, or a check failed.
pub fn key_check(
    address: &GatewayAddress,
    key: Option<&str>,
    account: Option<&str>,
    stdout: &mut dyn Write,
) -> Result<()> {
    let accounts = match account {
        Some(account) => vec![account_of(account)?],
        None => listed_accounts(address, key)?,
    };
    let endpoint = match address {
        GatewayAddress::Unix(socket) => GatewayEndpoint::Unix(socket.clone()),
        GatewayAddress::Tcp(socket) => GatewayEndpoint::Tcp(*socket),
    };
    let caller = key.map(|key| SensitiveBytes::new(key.as_bytes().to_vec()));
    let custody = GatewayCustody::connect(endpoint, caller, probe_headers)
        .map_err(|_| Failure::new("the caller key is not a header value"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Failure::new("could not start the check"))?;
    let mut failed = 0;
    for checked in accounts {
        let line = match runtime.block_on(custody.probe_credential(checked.as_str())) {
            Ok(()) => "ok".to_owned(),
            Err(CredentialProbeFailure::NotConfigured | CredentialProbeFailure::Unsupported)
                if account.is_none() =>
            {
                continue;
            }
            Err(failure) => {
                failed += 1;
                probe_text(failure)
            }
        };
        writeln!(stdout, "{checked}: {line}").map_err(|_| Failure::new("stdout failed"))?;
    }
    match failed {
        0 => Ok(()),
        1 => Err(Failure::auth("1 credential check failed")),
        _ => Err(Failure::auth(format!("{failed} credential checks failed"))),
    }
}

/// The credential headers the gateway fills for each kind a check reads.
fn probe_headers(kind: &str) -> Option<&'static [&'static str]> {
    use plakous::gateway::pins::{anthropic, openai, openrouter, xai};
    Some(match kind {
        "openai" => openai::OPENAI_API_CREDENTIAL_HEADERS,
        "anthropic" => anthropic::ANTHROPIC_API_CREDENTIAL_HEADERS,
        "xai-api" => xai::XAI_API_CREDENTIAL_HEADERS,
        "openrouter" => openrouter::OPENROUTER_CREDENTIAL_HEADERS,
        "claude" => anthropic::CLAUDE_CREDENTIAL_HEADERS,
        "codex" => openai::CODEX_CREDENTIAL_HEADERS,
        "grok" => xai::SUPERGROK_CREDENTIAL_HEADERS,
        _ => return None,
    })
}

/// Why a check failed, in the operator's words.
fn probe_text(failure: CredentialProbeFailure) -> String {
    use CredentialProbeFailure as Probe;
    let source = |environment| {
        if environment {
            " (the key comes from an environment variable)"
        } else {
            ""
        }
    };
    match failure {
        Probe::NotConfigured => "no key or login is stored".to_owned(),
        Probe::NotReady(_) => "the login is not ready; `accounts` shows its state".to_owned(),
        Probe::Unauthorized { environment } => {
            format!("the provider refused the credential{}", source(environment))
        }
        Probe::ProvisioningKey { environment } => format!(
            "the key is a provisioning key, not an inference key{}",
            source(environment)
        ),
        Probe::LimitExhausted => "the key has no allowance left".to_owned(),
        Probe::ScopeNotVerifiable => "the login's grant does not allow the check".to_owned(),
        Probe::ScopeDenied => "this caller may not use the account".to_owned(),
        Probe::FenceMoved | Probe::CredentialChanged => {
            "the credential changed during the check; run it again".to_owned()
        }
        Probe::AccountChanged => "the login now belongs to another provider account".to_owned(),
        Probe::Transport => "the request to the provider did not complete".to_owned(),
        Probe::Upstream(status) => format!("the provider answered HTTP {status}"),
        Probe::InvalidReply => "the provider's answer was not the expected one".to_owned(),
        Probe::Unsupported => "this kind of account has no check".to_owned(),
        _ => "the gateway could not supply the credential".to_owned(),
    }
}

/// Logs in to `account` through the gateway after the operator accepts its
/// compatibility notice; the gateway's store holds the login.
///
/// # Errors
/// The operator declined, the provider refused or the attempt expired.
pub fn login(
    address: &GatewayAddress,
    key: Option<&str>,
    account: &str,
    prompt: &mut dyn LoginPrompt,
) -> Result<()> {
    let revision = accepted_notice(account, prompt)?;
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
            let answer = prompt.answer("a newer build wrote this login. Replace it? [y/N]")?;
            if !answer.trim().eq_ignore_ascii_case("y") {
                return Err(Failure::auth("login was not replaced; nothing changed"));
            }
            replace_newer = true;
            continue;
        }
        return finish_login(address, key, response, prompt);
    }
}

fn finish_login(
    address: &GatewayAddress,
    key: Option<&str>,
    response: AdminResponse,
    prompt: &mut dyn LoginPrompt,
) -> Result<()> {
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
        prompt.note(warning.as_str())?;
    }
    let paste = method == LoginMethod::Paste;
    prompt.present(
        authorize_url.expose(),
        user_code.as_ref().map(SecretText::expose),
        paste,
    )?;
    if paste {
        let pasted = prompt.paste(authorize_url.expose())?;
        let pasted = SecretText::new(pasted).map_err(|error| Failure::new(error.to_string()))?;
        return finish_progress(ask(
            address,
            key,
            AdminRequest::LoginComplete { attempt, pasted },
        )?);
    }
    prompt.waiting(true);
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
        Err(Failure::auth("the login attempt expired"))
    })();
    prompt.waiting(false);
    result
}

fn finish_progress(response: AdminResponse) -> Result<()> {
    match response {
        AdminResponse::Progress {
            phase: LoginPhase::Succeeded,
            ..
        } => Ok(()),
        AdminResponse::Progress { phase, warning, .. } => Err(Failure::auth(format!(
            "login {phase:?}{}",
            warning
                .map(|text| format!(" ({})", text.as_str()))
                .unwrap_or_default()
        ))),
        other => unexpected(other),
    }
}

const fn terminal_phase(response: &AdminResponse) -> bool {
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

fn accepted_notice(account: &str, prompt: &mut dyn LoginPrompt) -> Result<String> {
    let parsed: AccountRef = account
        .parse()
        .map_err(|error: plakd_accounts::AccountAdmissionError| Failure::new(error.to_string()))?;
    let provider = crate::accounts::subscription_provider(parsed.vertical())
        .ok_or_else(|| Failure::new(format!("{account} is not a subscription account")))?;
    let notice =
        NativeSubscriptions::notice(provider).map_err(|error| Failure::auth(error.to_string()))?;
    let answer = prompt.answer(&format!(
        "{account} compatibility profile {} revision {}. Continue? [y/N]",
        notice.profile_id(),
        notice.notice_revision()
    ))?;
    if answer.trim().eq_ignore_ascii_case("y") || answer.trim() == notice.notice_revision() {
        Ok(notice.notice_revision().to_owned())
    } else {
        Err(Failure::auth(format!(
            "compatibility confirmation was declined; nothing was sent to {account}"
        )))
    }
}

fn changed(address: &GatewayAddress, key: Option<&str>, request: AdminRequest) -> Result<()> {
    match ask(address, key, request)? {
        AdminResponse::Changed { .. } => Ok(()),
        other => unexpected(other),
    }
}

/// One admin request.
///
/// # Errors
/// The gateway did not answer or answered malformed.
pub fn ask(
    address: &GatewayAddress,
    key: Option<&str>,
    request: AdminRequest,
) -> Result<AdminResponse> {
    crate::client::admin(address, key, &request)
}

/// `account` as the gateway names it.
///
/// # Errors
/// The text is not an account name.
pub fn account_of(account: &str) -> Result<GatewayAccount> {
    GatewayAccount::new(account.to_owned()).map_err(|error| Failure::new(error.to_string()))
}

fn bounded(text: &str) -> Result<BoundedText<128>> {
    BoundedText::new(text.to_owned()).map_err(|error| Failure::new(error.to_string()))
}

/// The failure for a response the verb did not expect: a refusal in the
/// operator's words, or a protocol mismatch.
///
/// # Errors
/// Always.
pub fn unexpected<T>(response: AdminResponse) -> Result<T> {
    match response {
        AdminResponse::Refused { refusal } => Err(Failure::auth(refusal_text(&refusal))),
        _ => Err(Failure::new(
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

/// The refusal text for a key an environment variable overrides.
#[must_use]
pub fn environment_override_message(variable: &str) -> String {
    format!("the gateway environment variable {variable} overrides the stored key")
}

const fn credential_word(status: CredentialStatus) -> &'static str {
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
