//! `plak`: the Plak command line. Argument parsing and output only; the
//! connection, credentials and session logic are `plak-client`'s.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Once;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use plak_client::{Config, Connection, Error, Host, Skipped};

mod admin;
mod catalog;
mod control;
mod directory;
mod fleet;
mod mcp;
mod turn;

/// The build ID sent in Hello.
pub const BINARY_ID: &str = concat!("plak/", env!("CARGO_PKG_VERSION"));

#[derive(Parser)]
#[command(
    name = "plak",
    version,
    about = "Drive sessions on a Plak host.",
    after_help = "Example: plak run \"run the tests and summarize failures\"\n\
                  Exit codes: 0 completed, 1 turn error, 2 bad arguments, 3 refused,\n\
                  4 interrupted, 5 timed out, 6 connection or authentication failed,\n\
                  7 outcome unknown (the host may have applied the request; check before retrying)."
)]
struct Cli {
    /// The configured host to use.
    #[arg(long, global = true, value_name = "NAME")]
    host: Option<String>,
    /// Write one compact JSON object per line.
    #[arg(long, global = true)]
    json: bool,
    /// Print nothing on success but the answer.
    #[arg(long, short, global = true)]
    quiet: bool,
    /// Show progress on stderr even when it is not a terminal.
    #[arg(long, short, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a session, prompt it and wait for the answer.
    #[command(
        after_help = "Example: plak run --machine worker-1 --workspace /src/app \"fix the build\""
    )]
    Run(turn::RunArgs),
    /// Prompt an existing session and wait for the answer.
    #[command(after_help = "Example: plak send 9f2c \"now add a test\"")]
    Send(turn::SendArgs),
    /// Wait until a session is idle, then print its last answer.
    #[command(
        after_help = "On an idle session the exit code is what the last turn's rows show: \
                            an interruption exits 4, an error notice 1, and an outcome the rows \
                            do not show exits 0.\n\
                            Example: plak wait --last --timeout 10m"
    )]
    Wait(turn::WaitArgs),
    /// Print a session's last turn, one line per tool call.
    #[command(after_help = "Example: plak log 9f2c --full --max-bytes 20000")]
    Log(turn::LogArgs),
    /// List sessions.
    #[command(after_help = "Example: plak ls --all")]
    Ls(directory::LsArgs),
    /// Delete a session.
    #[command(after_help = "Example: plak rm 9f2c --wait")]
    Rm(directory::RmArgs),
    /// Create a session and print its ID.
    #[command(after_help = "Example: plak new --machine worker-1 --workspace /src/app")]
    New(turn::NewArgs),
    /// Show a session's state, queue, agents and usage.
    #[command(after_help = "Example: plak show 9f2c --timing")]
    Show(control::ShowArgs),
    /// Interrupt the root turn and wait for it to end.
    #[command(after_help = "Example: plak interrupt --last")]
    Interrupt(Target),
    /// Stop the turn, its processes and its subagents.
    #[command(after_help = "Example: plak stop 9f2c")]
    Stop(Target),
    /// Compact an idle session's history.
    #[command(after_help = "Example: plak compact 9f2c")]
    Compact(Target),
    /// Copy an idle session into a new one and print its ID.
    #[command(after_help = "Example: plak fork 9f2c")]
    Fork(Target),
    /// Set or clear a session's title.
    #[command(after_help = "Example: plak rename 9f2c --title \"build fix\"")]
    Rename(control::RenameArgs),
    /// Archive a session, or restore it with --undo.
    #[command(after_help = "Example: plak archive 9f2c --undo")]
    Archive(control::ArchiveArgs),
    /// List or edit a session's queued prompts.
    #[command(after_help = "Example: plak queue 9f2c mv 4b1e 1")]
    Queue(control::QueueArgs),
    /// List a session's agents, or interrupt, close or mail one.
    #[command(after_help = "Example: plak agents 9f2c interrupt a1")]
    Agents(control::AgentsArgs),
    /// List paired machines, or directories on one.
    #[command(after_help = "Example: plak machines dirs worker-1 /home/me/dev")]
    Machines {
        #[command(subcommand)]
        command: Option<catalog::MachinesCommand>,
    },
    /// List the profiles, templates and accounts a new session can use.
    #[command(after_help = "Example: plak profiles")]
    Profiles,
    /// Show account readiness and usage limits.
    #[command(after_help = "Example: plak accounts refresh")]
    Accounts {
        #[command(subcommand)]
        command: Option<catalog::AccountsCommand>,
    },
    /// Read or push the host's settings document.
    #[command(subcommand)]
    Settings(catalog::SettingsCommand),
    /// Show the host's protocol, build, gateway and machines.
    #[command(after_help = "Example: plak status")]
    Status,
    /// Show the owner's diagnostics: build, protocols, gateway, machines
    /// and every session's state. Needs the host's owner credential.
    #[command(after_help = "Example: plak diagnostics --json")]
    Diagnostics,
    /// Write an idle session's backup to a new file. Needs the host's
    /// owner credential.
    #[command(
        after_help = "The backup keeps the root conversation, the session's binding, \
                            machine, workspace and transcript. Subagents and their \
                            conversations are not kept.\n\
                            Example: plak export 9f2c -o 9f2c.json"
    )]
    Export(admin::ExportArgs),
    /// Save owner settings and settled sessions (including archived sessions).
    ExportAll(fleet::ExportArgs),
    /// Verify a fleet archive and restore its sessions as new sessions.
    ImportAll(fleet::ImportArgs),
    /// Restore a backup as a new session and print its ID. Needs the
    /// host's owner credential.
    #[command(
        after_help = "By default only the home that wrote the backup restores it, on the same \
                            machine, while it still admits the workspace. Pass --adopt to rebind \
                            a cross-home backup to this home's paired runner (matched by name) \
                            and latest settings revision. The new session has the root \
                            conversation only: subagents are not restored.\n\
                            Example: plak import 9f2c.json"
    )]
    Import(admin::ImportArgs),
    /// Manage configured hosts.
    #[command(subcommand)]
    Host(directory::HostCommand),
    /// The wire protocol this build speaks.
    #[command(subcommand)]
    Wire(catalog::WireCommand),
    /// Print the agent skill for this build.
    Skill,
    /// Serve run, send, wait, read, inspect, list, stop and catalog as MCP
    /// tools on stdio.
    #[command(after_help = "Example: claude mcp add plak -- plak mcp")]
    Mcp,
}

/// A session named by ID, unique ID prefix, or `--last`.
#[derive(Args, Clone)]
pub struct Target {
    /// Session ID or a unique prefix of one.
    #[arg(value_name = "SESSION")]
    pub session: Option<String>,
    /// The most recently active session.
    #[arg(long)]
    pub last: bool,
}

impl Target {
    pub fn name(&self) -> Result<&str, Failure> {
        match (self.last, self.session.as_deref()) {
            (true, None) => Ok("@last"),
            (false, Some(session)) if session.trim().is_empty() => {
                Err(Failure::usage("SESSION cannot be blank"))
            }
            (false, Some(session)) => Ok(session),
            (true, Some(_)) => Err(Failure::usage("give SESSION or --last, not both")),
            (false, None) => Err(Failure::usage("give a SESSION or --last")),
        }
    }
}

/// The documented exit codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exit {
    Completed = 0,
    TurnError = 1,
    Usage = 2,
    Refused = 3,
    Interrupted = 4,
    Timeout = 5,
    Connect = 6,
    /// The host may have applied the write.
    Unknown = 7,
}

/// A failed command: its exit code and one line for stderr.
#[derive(Debug)]
pub struct Failure {
    pub exit: Exit,
    pub message: String,
    /// The refusal's wire name, when the host refused.
    pub refusal: Option<String>,
    pub hint: Option<String>,
}

impl Failure {
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Exit::Usage, message)
    }

    pub fn new(exit: Exit, message: impl Into<String>) -> Self {
        Self {
            exit,
            message: message.into(),
            refusal: None,
            hint: None,
        }
    }

    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn with_create_id(mut self, id: uuid::Uuid) -> Self {
        if self.exit == Exit::Unknown {
            let _ = write!(self.message, "; create request ID: --request-id {id}");
        }
        self
    }

    /// A write can take effect before its answer arrives, and the host may
    /// answer that it does not know yet. Dial errors and other refusals still
    /// have a known outcome.
    pub fn after_send(what: &str, error: &Error) -> Self {
        let mut failure = Self::from_error(what, error);
        let unknown = match error {
            Error::Refused(refusal) => refusal.pending() || refusal.unknown(),
            Error::Socket(_)
            | Error::Closed(_)
            | Error::Timeout(_)
            | Error::Decode(_)
            | Error::Protocol(_)
            | Error::Http {
                status: 500..=599, ..
            } => true,
            _ => false,
        };
        if unknown {
            failure.exit = Exit::Unknown;
            failure.hint = None;
            // Such a refusal may say so itself.
            if !failure
                .message
                .contains(plakd_wire_types::wire::OUTCOME_UNKNOWN)
            {
                failure
                    .message
                    .push_str("; outcome unknown, check before retrying");
            }
        }
        failure
    }

    /// A client error while doing `what`.
    pub fn from_error(what: &str, error: &Error) -> Self {
        let (exit, hint, refusal) = match error {
            Error::Config(_) => (Exit::Usage, None, None),
            Error::Connect { .. }
            | Error::Socket(_)
            | Error::Closed(_)
            | Error::Handshake(_)
            | Error::Decode(_) => (Exit::Connect, Some("plak status".to_owned()), None),
            Error::Auth { .. } => (
                Exit::Connect,
                Some(
                    "check the host's bearer_file, access_file or access_env, and admin_file \
                     for the owner's commands, in ~/.config/plak/config.toml or $PLAK_CONFIG"
                        .to_owned(),
                ),
                None,
            ),
            Error::Protocol(_) => (Exit::TurnError, None, None),
            Error::Refused(refusal) => (Exit::Refused, refusal_hint(refusal), Some(refusal.name())),
            Error::Http { status, .. } if *status >= 500 => (Exit::Connect, None, None),
            Error::Http { .. } => (Exit::Refused, None, None),
            Error::Timeout(_) => (Exit::Timeout, None, None),
            Error::OutcomeUnknown(_) => (Exit::Unknown, None, None),
        };
        let mut message = format!("{what}: {error}");
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            // Some errors print their cause already.
            let cause_text = cause.to_string();
            if !message.ends_with(&cause_text) {
                let _ = write!(message, ": {cause_text}");
            }
            source = cause.source();
        }
        Self {
            exit,
            message,
            refusal,
            hint,
        }
    }
}

/// The command to try after a refusal, by its wire name.
fn refusal_hint(refusal: &plak_client::Refusal) -> Option<String> {
    if refusal.busy() {
        return Some("plak interrupt SESSION, or plak wait SESSION".to_owned());
    }
    Some(
        match refusal.name().as_str() {
            "session_archived" => "plak archive SESSION --undo",
            "placement_refused" => "plak machines",
            "account_choice_required" | "account_choice_invalid" => {
                "plak run --account KIND=ACCOUNT; see plak accounts"
            }
            "unknown_session" | "unknown_node" => "plak ls --all",
            "binding_refused" => "plak profiles",
            "backpressure" | "rate_limited" => "the same command again in a moment",
            _ => return None,
        }
        .to_owned(),
    )
}

/// Where output goes.
#[allow(clippy::struct_excessive_bools, reason = "independent output switches")]
pub struct Out {
    pub json: bool,
    pub quiet: bool,
    /// Progress on stderr: a terminal, or `-v`.
    pub progress: bool,
    pub color: bool,
}

impl Out {
    /// A line of the command's result on stdout.
    pub fn line(&self, text: &str) {
        if !self.quiet {
            let _ = writeln!(std::io::stdout().lock(), "{text}");
        }
    }

    /// The answer itself: printed even with `--quiet`.
    pub fn answer(&self, text: &str) {
        let _ = writeln!(std::io::stdout().lock(), "{}", text.trim_end());
    }

    /// A line on stderr that the result is incomplete, even with `--quiet`.
    pub fn warn(&self, text: &str) {
        let _ = writeln!(std::io::stderr().lock(), "plak: {text}");
    }

    /// One compact JSON object on stdout.
    pub fn object(&self, value: &serde_json::Value) {
        let _ = writeln!(std::io::stdout().lock(), "{value}");
    }

    /// A progress line on stderr.
    pub fn note(&self, text: &str) {
        if self.progress {
            let mut stderr = std::io::stderr().lock();
            if self.color {
                let _ = writeln!(stderr, "\x1b[2m{text}\x1b[0m");
            } else {
                let _ = writeln!(stderr, "{text}");
            }
        }
    }
}

/// The configured host and the file it came from.
pub fn host(name: Option<&str>) -> Result<Host, Failure> {
    let path = Config::path().map_err(|error| Failure::from_error("config", &error))?;
    let config = Config::load(&path).map_err(|error| Failure::from_error("config", &error))?;
    config
        .host(name)
        .map_err(|error| Failure::from_error("config", &error))
}

/// Says once that the host sent what this build cannot read.
fn skipped(message: &Skipped) {
    static SAID: Once = Once::new();
    SAID.call_once(|| {
        let kind = message.kind.as_deref().unwrap_or("unknown");
        let _ = writeln!(
            std::io::stderr().lock(),
            "plak: skipped a message this version cannot read ({kind}); plak may need an update"
        );
    });
}

/// An open connection to the host.
pub async fn connect(host: &Host) -> Result<Connection, Failure> {
    Connection::open(host, BINARY_ID)
        .await
        .map(|connection| connection.on_skipped(skipped))
        .map_err(|error| Failure::from_error(&format!("connect to {}", host.name), &error))
}

/// Connects to the host and finds the session `target` names.
pub async fn session(
    host_name: Option<&str>,
    target: &Target,
) -> Result<(Connection, plakd_wire_types::v14::SessionRow), Failure> {
    let host = host(host_name)?;
    let mut connection = connect(&host).await?;
    let row = turn::resolve(&mut connection, target).await?;
    Ok((connection, row))
}

/// Attaches `node` and waits for its first page.
pub async fn attach(
    connection: &mut Connection,
    node: &plakd_wire_types::wire::NodeAddress,
) -> Result<plak_client::session::View, Failure> {
    connection
        .attach(node)
        .await
        .map_err(|error| Failure::from_error("attach the session", &error))
}

/// `30`, `30s`, `500ms`, `5m` or `2h`.
pub fn duration(text: &str) -> Result<Duration, String> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("{text} is not a duration such as 30s, 5m or 2h"))?;
    match &text[digits.len()..] {
        "" | "s" => Ok(Duration::from_secs(value)),
        "ms" => Ok(Duration::from_millis(value)),
        "m" => Ok(Duration::from_secs(value * 60)),
        "h" => Ok(Duration::from_secs(value * 3600)),
        _ => Err(format!("{text} is not a duration such as 30s, 5m or 2h")),
    }
}

/// An absolute path argument.
pub fn absolute(text: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(format!("{text} is not an absolute path"))
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if !error.use_stderr() => {
            let _ = error.print();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            // One line: clap's first line, and the help to read.
            let text = error.render().to_string();
            let first = text
                .lines()
                .next()
                .unwrap_or("bad arguments")
                .trim_start_matches("error: ");
            let _ = writeln!(std::io::stderr(), "plak: {first}; try: plak --help");
            return ExitCode::from(Exit::Usage as u8);
        }
    };
    let stderr = std::io::stderr().is_terminal();
    let out = Out {
        json: cli.json,
        quiet: cli.quiet,
        progress: (stderr || cli.verbose) && !cli.quiet,
        color: stderr,
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "plak: {error}");
            return ExitCode::from(Exit::TurnError as u8);
        }
    };
    let host = cli.host.as_deref();
    let result = runtime.block_on(async {
        match cli.command {
            Command::Run(args) => turn::run(&out, host, args).await,
            Command::Send(args) => turn::send(&out, host, args).await,
            Command::Wait(args) => turn::wait(&out, host, args).await,
            Command::Log(args) => turn::log(&out, host, args).await,
            Command::Ls(args) => directory::ls(&out, host, args).await,
            Command::Rm(args) => directory::rm(&out, host, args).await,
            Command::New(args) => control::new(&out, host, args).await,
            Command::Show(args) => control::show(&out, host, args).await,
            Command::Interrupt(target) => control::interrupt(&out, host, target).await,
            Command::Stop(target) => control::stop(&out, host, target).await,
            Command::Compact(target) => control::compact(&out, host, target).await,
            Command::Fork(target) => control::fork(&out, host, target).await,
            Command::Rename(args) => control::rename(&out, host, args).await,
            Command::Archive(args) => control::archive(&out, host, args).await,
            Command::Queue(args) => control::queue(&out, host, args).await,
            Command::Agents(args) => control::agents(&out, host, args).await,
            Command::Machines { command } => catalog::machines(&out, host, command).await,
            Command::Profiles => catalog::profiles(&out, host).await,
            Command::Accounts { command } => catalog::accounts(&out, host, command).await,
            Command::Settings(command) => catalog::settings(&out, host, command).await,
            Command::Status => directory::status(&out, host).await,
            Command::Diagnostics => admin::diagnostics(&out, host).await,
            Command::Export(args) => admin::export(&out, host, args).await,
            Command::ExportAll(args) => fleet::export(&out, host, args).await,
            Command::ImportAll(args) => fleet::import(&out, host, args).await,
            Command::Import(args) => admin::import(&out, host, args).await,
            Command::Host(command) => directory::host_command(&out, command),
            Command::Wire(catalog::WireCommand::Schema) => catalog::schema(&out),
            Command::Skill => Ok(catalog::skill(&out)),
            Command::Mcp => mcp::serve(host.map(str::to_owned)).await,
        }
    });
    match result {
        Ok(exit) => ExitCode::from(exit as u8),
        Err(failure) => {
            let mut line = format!("plak: {}", failure.message);
            if let Some(hint) = &failure.hint {
                line.push_str("; try: ");
                line.push_str(hint);
            }
            let _ = writeln!(std::io::stderr(), "{line}");
            if out.json {
                out.object(&serde_json::json!({
                    "type": "error",
                    "exit": failure.exit as u8,
                    "refusal": failure.refusal,
                    "message": failure.message,
                    "hint": failure.hint,
                }));
            }
            ExitCode::from(failure.exit as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::duration;

    #[test]
    fn lost_creation_answer_reports_the_id_for_recovery() {
        let id = uuid::Uuid::new_v4();
        let failure =
            super::Failure::after_send("create the session", &super::Error::Closed("lost".into()))
                .with_create_id(id);
        assert_eq!(failure.exit, super::Exit::Unknown);
        assert!(failure.message.contains(&format!("--request-id {id}")));
    }

    /// The host's words for a creation it has not finished: to a client that
    /// knows them, and to any other.
    #[test]
    fn a_creation_the_host_has_not_finished_reports_the_id_for_recovery() -> serde_json::Result<()>
    {
        use super::{Error, Exit, Failure};
        let id = uuid::Uuid::new_v4();
        let refused = |refusal| {
            let refusal = serde_json::from_value(refusal)?;
            Ok(Error::Refused(plak_client::Refusal(refusal)))
        };
        let unavailable = |detail| {
            refused(serde_json::json!({"refusal": "session_unavailable", "detail": detail}))
        };
        for unfinished in [
            refused(serde_json::json!({"refusal": "creation_pending"}))?,
            unavailable(plakd_wire_types::wire::OUTCOME_UNKNOWN)?,
        ] {
            let failure = Failure::after_send("create", &unfinished).with_create_id(id);
            assert_eq!(failure.exit, Exit::Unknown);
            let message = failure.message;
            assert!(message.contains(&format!("--request-id {id}")), "{message}");
            assert_eq!(message.matches("outcome unknown").count(), 1, "{message}");
        }
        let refusal = Failure::after_send("create", &unavailable("no such machine")?);
        assert_eq!(refusal.with_create_id(id).exit, Exit::Refused);
        Ok(())
    }

    #[test]
    fn only_an_unanswered_write_has_an_unknown_outcome() {
        use super::{Error, Exit, Failure};
        let http = |status| Error::Http {
            status,
            path: "/admin/import".into(),
            body: String::new(),
        };
        for error in [
            Error::Closed("lost".into()),
            Error::Timeout("answer"),
            Error::Decode("bad body".into()),
            http(503),
        ] {
            assert_eq!(Failure::after_send("import", &error).exit, Exit::Unknown);
            assert_ne!(Failure::from_error("read", &error).exit, Exit::Unknown);
        }
        let dial = Error::Connect {
            url: "host".into(),
            source: "unreachable".into(),
        };
        assert_eq!(Failure::after_send("import", &dial).exit, Exit::Connect);
        assert_eq!(
            Failure::after_send("import", &http(409)).exit,
            Exit::Refused
        );
    }

    #[test]
    fn blank_session_is_a_usage_error() {
        for name in ["", " \t"] {
            let target = super::Target {
                session: Some(name.into()),
                last: false,
            };
            assert!(matches!(
                target.name(),
                Err(super::Failure {
                    exit: super::Exit::Usage,
                    ..
                })
            ));
        }
    }

    #[test]
    fn durations_take_their_unit_suffix() {
        assert_eq!(duration("30"), Ok(Duration::from_secs(30)));
        assert_eq!(duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(duration("2h"), Ok(Duration::from_secs(7200)));
        for bad in ["", "m", "5x", "5 m", "-1s", "1.5s"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }
}
