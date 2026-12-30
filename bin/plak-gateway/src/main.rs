//! `plak-gateway`: a standalone credential gateway (spec 02 §4.7). It
//! serves the machine's provider logins and API keys to callers over the
//! gateway protocol, and its operator verbs administer that service and the
//! accounts it holds; it runs no model, runner or agent tree.
//!
//! `plak-gateway gateway <verb>` is accepted as `plak-gateway <verb>`, so a
//! unit written as `ExecStart=<binary> gateway serve` keeps working. Every
//! verb but `init`, `serve` and `audit` goes to this home's running service
//! as its local administrator.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use plakd_gateway::{AccountHome, Failure, admin, cli};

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
        /// Allow signing in to these accounts and nothing else, in the same
        /// form as `--relay`.
        #[arg(long = "login", value_name = "ACCOUNTS")]
        login: Vec<String>,
        #[arg(long)]
        key_out: Option<PathBuf>,
    },
    /// Allow a caller to sign in to these accounts too, or to none any more
    /// with `--off`. Its key and what else it may do stay.
    Login {
        id: String,
        /// An exact account, `<kind>/*` or `*`.
        #[arg(required_unless_present = "off", conflicts_with = "off")]
        accounts: Vec<String>,
        #[arg(long)]
        off: bool,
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

/// The command line with a leading `gateway` group word dropped, so a unit's
/// `<binary> gateway serve` runs `serve`.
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

fn run(command: Command) -> plakd_gateway::Result<()> {
    let Machine { home, state_home } = Machine::resolve()?;
    if matches!(command, Command::Serve) {
        return plakd_gateway::serve(&home).map_err(Failure::from);
    }
    let stdout = &mut io::stdout().lock();
    let stdin = &mut io::stdin().lock();
    let stderr = &mut io::stderr().lock();
    let stdout_failed = |_| Failure::new("stdout failed");
    match command {
        Command::Init { tcp } => return cli::init(&home, tcp.as_deref(), stdout),
        Command::Status { dry_run } => return cli::status(&home, dry_run, stdout),
        Command::Check { json } => return cli::check(&home, &state_home, json, stdout),
        Command::Doctor => {
            let line = cli::doctor_line(&home, &state_home)?;
            return writeln!(stdout, "{line}").map_err(stdout_failed);
        }
        Command::Audit { since, caller } => {
            let text = plakd_gateway::audit_text(&home, since.as_deref(), caller.as_deref())?;
            if !text.is_empty() {
                writeln!(stdout, "{text}").map_err(stdout_failed)?;
            }
            return Ok(());
        }
        _ => {}
    }
    let address = &plakd_gateway::local_address(&home)?;
    match command {
        Command::Caller { action } => match action {
            CallerAction::Add {
                id,
                sources,
                relay,
                admin,
                login,
                key_out,
            } => plakd_gateway::caller_add(
                address,
                &id,
                &sources,
                &relay,
                &admin,
                &login,
                key_out.as_deref(),
                stdout,
            ),
            CallerAction::Login { id, accounts, .. } => {
                plakd_gateway::caller_login(address, &id, &accounts, stdout)
            }
            CallerAction::List => plakd_gateway::caller_list(address, stdout),
            CallerAction::Rm { id } => plakd_gateway::caller_remove(address, &id),
            CallerAction::Rotate { id } => plakd_gateway::caller_rotate(address, &id, stdout),
        },
        Command::Disable {
            account,
            caller,
            cut,
        } => plakd_gateway::set_flag(address, account.as_deref(), caller.as_deref(), cut, false),
        Command::Enable { account, caller } => {
            plakd_gateway::set_flag(address, account.as_deref(), caller.as_deref(), false, true)
        }
        Command::Drain => plakd_gateway::drain(address),
        Command::Accounts { account }
        | Command::Key {
            action: KeyAction::Status { account },
        } => admin::status(address, account.as_deref(), stdout),
        Command::Login { account } => {
            admin::login(address, &account, &mut TerminalPrompt { stdin, stderr })?;
            writeln!(stdout, "{account}: logged in").map_err(stdout_failed)
        }
        Command::Logout { account, local } => admin::logout(address, &account, local, stdout),
        Command::Refresh { account } => admin::refresh(address, &account, stdout),
        Command::Key {
            action: KeyAction::Set { account },
        } => admin::key_set(address, &account, stdin, stderr),
        Command::Key {
            action: KeyAction::Clear { account },
        } => admin::key_clear(address, &account, stdout),
        Command::Key {
            action: KeyAction::Check { account },
        } => admin::key_check(address, account.as_deref(), stdout),
        Command::Remove { account, yes } => {
            admin::remove(address, &account, yes, stdin, stdout, stderr)
        }
        Command::Init { .. }
        | Command::Serve
        | Command::Status { .. }
        | Command::Check { .. }
        | Command::Doctor
        | Command::Audit { .. } => Ok(()),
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

    /// A unit runs `<binary> gateway serve`; the group word is dropped.
    #[test]
    fn command_lines_parse_with_and_without_the_group_word() {
        for prefix in [&[][..], &["gateway"][..]] {
            let parsed = |rest: &[&str]| parse(&[prefix, rest].concat());
            assert!(matches!(parsed(&["serve"]), Command::Serve));
            assert!(matches!(
                parsed(&["status", "--dry-run"]),
                Command::Status { dry_run: true }
            ));
            assert!(matches!(
                parsed(&["check", "--json"]),
                Command::Check { json: true }
            ));
            assert!(matches!(parsed(&["drain"]), Command::Drain));
            let Command::Caller {
                action:
                    CallerAction::Add {
                        id,
                        sources,
                        relay,
                        admin,
                        login,
                        key_out,
                    },
            } = parsed(&[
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
                "--login",
                "claude",
            ])
            else {
                panic!("expected caller add");
            };
            assert_eq!(id, "fixture");
            assert_eq!(sources, ["127.0.0.1/32"]);
            assert_eq!(relay, ["anthropic", "openai/work", "claude/*"]);
            assert_eq!(login, ["claude"]);
            assert!(admin.is_empty() && key_out.is_none());
            assert!(matches!(
                parsed(&["disable", "--account", "codex", "--cut"]),
                Command::Disable { account: Some(account), caller: None, cut: true } if account == "codex"
            ));
        }
    }

    #[test]
    fn caller_add_needs_a_source() {
        let words = ["plak-gateway", "caller", "add", "host"].map(OsString::from);
        assert!(Cli::try_parse_from(words).is_err());
    }

    /// Taking the permission away is said, never the result of a forgotten
    /// account.
    #[test]
    fn caller_login_names_accounts_or_says_off() {
        for (words, valid) in [
            (&["claude", "codex"][..], true),
            (&["--off"], true),
            (&[], false),
            (&["claude", "--off"], false),
        ] {
            let command = [&["plak-gateway", "caller", "login", "host"], words].concat();
            assert_eq!(Cli::try_parse_from(command).is_ok(), valid, "{words:?}");
        }
    }
}
