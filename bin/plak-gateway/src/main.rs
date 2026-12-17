//! `plak-gateway`: a standalone credential gateway (spec 02 §4.7). It
//! serves the machine's provider logins and API keys to callers over the
//! gateway protocol, and its operator verbs administer that service and the
//! accounts it holds; it runs no model, runner or agent tree.
//!
//! The service verbs and flags are `plakd gateway`'s, and
//! `plak-gateway gateway <verb>` is accepted too, so a unit's
//! `ExecStart=<link> gateway serve` serves from either binary. The account
//! verbs (`accounts`, `login`, `logout`, `refresh`, `key`, `remove`) go to
//! this home's running service, as `plakd`'s do under a configured gateway.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use plakd_gateway::cli::{GatewayCommand, Host};
use plakd_gateway::{AccountHome, AdminLink, Failure, admin};

#[derive(Debug, Parser)]
#[command(name = "plak-gateway", version, about = "Plak credential gateway")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write gateway.toml and create the gateway directory. Never touches the store.
    Init {
        #[arg(long, value_name = "IP:PORT")]
        tcp: Option<String>,
    },
    /// Foreground service. Takes the exclusive holder lock, then listens.
    Serve,
    /// Versions, listeners and flags. `--dry-run` prints paths without the lock.
    Status {
        #[arg(long)]
        dry_run: bool,
    },
    /// Negotiate a version and list accounts.
    Check {
        /// Print the result as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// The service's address and instance, or why it does not answer.
    Doctor,
    Caller {
        #[command(subcommand)]
        action: CallerAction,
    },
    /// Engage the kill switch; `--cut` cancels in-flight relays.
    Disable {
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        caller: Option<String>,
        #[arg(long)]
        cut: bool,
    },
    /// Clear the kill switch. Local administrator only.
    Enable {
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        caller: Option<String>,
    },
    /// Stop accepting, wait for in-flight work, then exit. Local administrator only.
    Drain,
    /// Print audit metadata. Never prints secrets.
    Audit {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        caller: Option<String>,
    },
    /// Each held account's credential state, or one account's.
    Accounts { account: Option<String> },
    /// Log in to a subscription account; the service's store holds the login.
    Login { account: String },
    /// Revoke a subscription login at the provider and retire it.
    Logout {
        account: String,
        /// Retire the stored login without contacting the provider.
        #[arg(long)]
        local: bool,
    },
    /// Refresh a subscription credential now.
    Refresh { account: String },
    /// An API-key account's stored key.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Remove a named, signed-out account.
    Remove {
        account: String,
        /// Skip the typed confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CallerAction {
    Add {
        id: String,
        #[arg(long = "source", required = true)]
        sources: Vec<String>,
        /// Allow relay only for these accounts: an exact account, `<kind>/*`
        /// or `*`; repeat for more. Without one, relay covers every account.
        #[arg(long = "relay", value_name = "ACCOUNTS")]
        relay: Vec<String>,
        /// Allow admin for these accounts, in the same form as `--relay`.
        #[arg(long = "admin", value_name = "ACCOUNTS")]
        admin: Vec<String>,
        #[arg(long)]
        key_out: Option<PathBuf>,
    },
    List,
    Rm {
        id: String,
    },
    Rotate {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum KeyAction {
    /// Store the key typed on the terminal (input hidden).
    Set { account: String },
    /// Delete the stored key.
    Clear { account: String },
    /// Where each key comes from and its fingerprint.
    Status { account: Option<String> },
    /// Check each credential with its provider; fails when any check fails.
    Check { account: Option<String> },
}

fn main() -> ExitCode {
    let cli = Cli::parse_from(arguments(std::env::args_os()));
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("plak-gateway: {failure}");
            ExitCode::FAILURE
        }
    }
}

/// The command line with `plakd`'s `gateway` group word dropped, so a unit's
/// `<link> gateway serve` runs the same verb for both binaries.
fn arguments(arguments: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut arguments: Vec<_> = arguments.into_iter().collect();
    if arguments.get(1).is_some_and(|word| word == "gateway") {
        arguments.remove(1);
    }
    arguments
}

/// This machine's homes, read once from `PLAK_HOME`, `HOME` and
/// `XDG_STATE_HOME`.
struct Machine {
    home: AccountHome,
    state_home: PathBuf,
}

impl Machine {
    fn resolve() -> plakd_gateway::Result<Self> {
        let home = plakd_accounts::product_home()?;
        plakd_accounts::home::ensure_private_home(&home)?;
        Ok(Self {
            home: AccountHome::new(home),
            state_home: plakd_accounts::application_state_home()?,
        })
    }
}

impl Host for Machine {
    fn home(&self) -> plakd_gateway::Result<AccountHome> {
        Ok(self.home.clone())
    }

    fn state_home(&self) -> plakd_gateway::Result<PathBuf> {
        Ok(self.state_home.clone())
    }

    fn serve(&self) -> plakd_gateway::Result<()> {
        plakd_gateway::serve(&self.home).map_err(Failure::from)
    }
}

fn run(command: Command) -> plakd_gateway::Result<()> {
    let machine = Machine::resolve()?;
    let stdout = &mut io::stdout().lock();
    if let Some(command) = command.service_command() {
        return plakd_gateway::cli::execute(&machine, command, stdout);
    }
    if matches!(command, Command::Doctor) {
        let line = plakd_gateway::cli::doctor_line(&machine)?;
        return writeln!(stdout, "{line}").map_err(|_| Failure::new("stdout failed"));
    }
    let link = AdminLink::local(&machine.home)?;
    let (address, key) = (&link.address, link.key());
    let stdin = &mut io::stdin().lock();
    let stderr = &mut io::stderr().lock();
    match command {
        Command::Accounts { account }
        | Command::Key {
            action: KeyAction::Status { account },
        } => admin::status(address, key, account.as_deref(), stdout),
        Command::Login { account } => admin::login(
            address,
            key,
            &account,
            &mut TerminalPrompt { stdin, stderr },
        )
        .and_then(|()| {
            writeln!(stdout, "{account}: logged in").map_err(|_| Failure::new("stdout failed"))
        }),
        Command::Logout { account, local } => admin::logout(address, key, &account, local, stdout),
        Command::Refresh { account } => admin::refresh(address, key, &account, stdout),
        Command::Key {
            action: KeyAction::Set { account },
        } => admin::key_set(address, key, &account, stdin, stderr),
        Command::Key {
            action: KeyAction::Clear { account },
        } => admin::key_clear(address, key, &account, stdout),
        Command::Key {
            action: KeyAction::Check { account },
        } => admin::key_check(address, key, account.as_deref(), stdout),
        Command::Remove { account, yes } => {
            admin::remove(address, key, &account, yes, stdin, stdout, stderr)
        }
        _ => Ok(()),
    }
}

impl Command {
    /// The service verb this command names, if it is one.
    fn service_command(&self) -> Option<GatewayCommand> {
        let command = match self {
            Self::Init { tcp } => GatewayCommand::Init { tcp: tcp.clone() },
            Self::Serve => GatewayCommand::Serve,
            Self::Status { dry_run } => GatewayCommand::Status { dry_run: *dry_run },
            Self::Check { json } => GatewayCommand::Check { json: *json },
            Self::Caller { action } => match action {
                CallerAction::Add {
                    id,
                    sources,
                    relay,
                    admin,
                    key_out,
                } => GatewayCommand::CallerAdd {
                    id: id.clone(),
                    sources: sources.clone(),
                    relay: relay.clone(),
                    admin: admin.clone(),
                    key_out: key_out.clone(),
                },
                CallerAction::List => GatewayCommand::CallerList,
                CallerAction::Rm { id } => GatewayCommand::CallerRemove { id: id.clone() },
                CallerAction::Rotate { id } => GatewayCommand::CallerRotate { id: id.clone() },
            },
            Self::Disable {
                account,
                caller,
                cut,
            } => GatewayCommand::Disable {
                account: account.clone(),
                caller: caller.clone(),
                cut: *cut,
            },
            Self::Enable { account, caller } => GatewayCommand::Enable {
                account: account.clone(),
                caller: caller.clone(),
            },
            Self::Drain => GatewayCommand::Drain,
            Self::Audit { since, caller } => GatewayCommand::Audit {
                since: since.clone(),
                caller: caller.clone(),
            },
            _ => return None,
        };
        Some(command)
    }
}

/// A login's prompts on this process's terminal; the paste is read with
/// echo suppressed.
struct TerminalPrompt<'a> {
    stdin: &'a mut dyn io::BufRead,
    stderr: &'a mut dyn Write,
}

impl admin::LoginPrompt for TerminalPrompt<'_> {
    fn answer(&mut self, question: &str) -> plakd_gateway::Result<String> {
        writeln!(self.stderr, "{question}").map_err(|_| Failure::new("stderr failed"))?;
        let mut answer = String::new();
        self.stdin
            .read_line(&mut answer)
            .map_err(|_| Failure::new("stdin failed"))?;
        Ok(answer)
    }

    fn note(&mut self, text: &str) -> plakd_gateway::Result<()> {
        writeln!(self.stderr, "{text}").map_err(|_| Failure::new("stderr failed"))
    }

    fn present(
        &mut self,
        url: &str,
        user_code: Option<&str>,
        paste: bool,
    ) -> plakd_gateway::Result<()> {
        let failed = |_| Failure::new("stderr failed");
        writeln!(self.stderr, "open this URL in a browser:\n{url}").map_err(failed)?;
        if let Some(code) = user_code {
            writeln!(self.stderr, "code {code}").map_err(failed)?;
        }
        if paste {
            write!(self.stderr, "paste the provider response (input hidden): ").map_err(failed)?;
            self.stderr.flush().map_err(failed)?;
        }
        Ok(())
    }

    fn paste(&mut self, _url: &str) -> plakd_gateway::Result<zeroize::Zeroizing<String>> {
        plakd_gateway::secret_line::read_terminal_secret_line(
            self.stdin,
            self.stderr,
            admin::MAX_SECRET_INPUT_BYTES,
        )
        .map(|line| zeroize::Zeroizing::new(line.as_str().to_owned()))
        .map_err(|error| Failure::new(error.operator_message()))
    }

    fn waiting(&mut self, waiting: bool) {
        if waiting {
            let _ = writeln!(self.stderr, "waiting for the provider to confirm the code…");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    fn parse(words: &[&str]) -> Command {
        let words = std::iter::once("plak-gateway")
            .chain(words.iter().copied())
            .map(OsString::from);
        Cli::try_parse_from(arguments(words))
            .map(|cli| cli.command)
            .unwrap()
    }

    /// A unit runs `<link> gateway serve`; the operator verbs are
    /// `plakd gateway`'s, with or without the group word.
    #[test]
    fn plakd_gateway_command_lines_parse_with_and_without_the_group_word() {
        for prefix in [&[][..], &["gateway"][..]] {
            let service =
                |rest: &[&str]| parse(&[prefix, rest].concat()).service_command().unwrap();
            assert_eq!(service(&["serve"]), GatewayCommand::Serve);
            assert_eq!(
                service(&["status", "--dry-run"]),
                GatewayCommand::Status { dry_run: true }
            );
            assert_eq!(
                service(&["check", "--json"]),
                GatewayCommand::Check { json: true }
            );
            assert_eq!(service(&["drain"]), GatewayCommand::Drain);
            assert_eq!(
                service(&[
                    "caller",
                    "add",
                    "fixture",
                    "--source",
                    "127.0.0.1/32",
                    "--relay",
                    "anthropic",
                    "--relay",
                    "openai/work",
                    "--relay",
                    "claude/*",
                ]),
                GatewayCommand::CallerAdd {
                    id: "fixture".to_owned(),
                    sources: vec!["127.0.0.1/32".to_owned()],
                    relay: vec![
                        "anthropic".to_owned(),
                        "openai/work".to_owned(),
                        "claude/*".to_owned(),
                    ],
                    admin: Vec::new(),
                    key_out: None,
                }
            );
            assert_eq!(
                service(&["disable", "--account", "codex", "--cut"]),
                GatewayCommand::Disable {
                    account: Some("codex".to_owned()),
                    caller: None,
                    cut: true,
                }
            );
        }
    }

    #[test]
    fn account_verbs_are_not_service_verbs() {
        for words in [
            &["accounts"][..],
            &["login", "claude/work"],
            &["logout", "codex", "--local"],
            &["key", "set", "openai"],
            &["key", "status"],
            &["refresh", "grok"],
            &["remove", "openai/old", "--yes"],
        ] {
            assert!(parse(words).service_command().is_none(), "{words:?}");
        }
    }

    #[test]
    fn caller_add_needs_a_source() {
        let words = ["plak-gateway", "caller", "add", "host"].map(OsString::from);
        assert!(Cli::try_parse_from(words).is_err());
    }
}
