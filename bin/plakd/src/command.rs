//! The parsed `plakd` command and the classifiers the dispatcher reads.

use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CutCommand {
    Promote {
        from: PathBuf,
        transfer_sha256: String,
    },
    Rollback {
        discard_candidate: bool,
    },
    Abort,
    Retire {
        yes: bool,
    },
    Status,
}

use plakous::agent::ReasoningEffort;
use plakous::subscriptions::{NativeLoginMode, NativeProvider};

use crate::hosted::account::AccountRef;
use crate::{CliFailureKind, product_config};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HostInstall {
    pub(crate) web: String,
    pub(crate) ui: PathBuf,
    pub(crate) dry_run: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TraceReceiptRecord {
    pub(crate) id: String,
    pub(crate) attempt: String,
    pub(crate) head: String,
    pub(crate) revision: u64,
    pub(crate) sha256: String,
    pub(crate) archive: String,
}

/// `plakd host`'s arguments.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct HostCommand {
    pub(crate) start: HostStart,
    /// The web endpoint, when the host serves one.
    pub(crate) web: Option<HostWeb>,
    pub(crate) verify_only: Option<PathBuf>,
    /// How long an idle session stays resident; the product's idle release
    /// when unset.
    pub(crate) idle_release: Option<std::time::Duration>,
}

/// Private stages of an explicitly selected detached start.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum HostStart {
    #[default]
    Foreground,
    Helper,
    Supervisor,
    Detached,
}

/// `plakd host --web`'s arguments, parsed by the web module when the host
/// starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HostWeb {
    /// `unix:<path>` or `127.0.0.1:<port>`.
    pub(crate) listen: String,
    /// The web UI's build directory; none serves `/wire` only.
    pub(crate) ui: Option<PathBuf>,
    /// Dev mode on a loopback listener: every request is this login.
    pub(crate) dev_login: Option<String>,
}

/// `path` against `launch` when it is relative and the launch directory is
/// known; otherwise as given.
fn against(path: PathBuf, launch: Option<&std::path::Path>) -> PathBuf {
    match launch {
        Some(launch) if path.is_relative() => launch.join(path),
        _ => path,
    }
}

impl Command {
    /// This command with every path the operator typed made absolute against
    /// the launch directory, so nothing below the CLI edge resolves one
    /// against the process working directory.
    #[must_use]
    pub(crate) fn resolved_against(self, launch: Option<&std::path::Path>) -> Self {
        let at = |path: PathBuf| against(path, launch);
        match self {
            Self::SessionExport { id, out } => Self::SessionExport {
                id,
                out: out.map(at),
            },
            Self::SessionTrace { id, out } => Self::SessionTrace {
                id,
                out: out.map(at),
            },
            Self::SessionImport { path } => Self::SessionImport { path: at(path) },
            Self::WriteBinaryManifest { directory } => Self::WriteBinaryManifest {
                directory: at(directory),
            },
            Self::CarryProbe { path } => Self::CarryProbe { path: at(path) },
            Self::StoreRehearse { into } => Self::StoreRehearse { into: at(into) },
            Self::StoreCut(CutCommand::Promote {
                from,
                transfer_sha256,
            }) => Self::StoreCut(CutCommand::Promote {
                from: at(from),
                transfer_sha256,
            }),
            Self::StoreStageCut {
                backup,
                source_artifact,
                manifest_sha256,
                into,
            } => Self::StoreStageCut {
                backup: at(backup),
                source_artifact: at(source_artifact),
                manifest_sha256,
                into: at(into),
            },
            Self::SessionCheckReopen {
                session,
                store_probe,
                runner_commands,
            } => Self::SessionCheckReopen {
                session,
                store_probe: store_probe.map(at),
                runner_commands,
            },
            Self::Host(mut host) => {
                if let Some(web) = &mut host.web {
                    web.ui = web.ui.take().map(at);
                }
                Self::Host(host)
            }
            Self::Gateway(GatewayCommand::CallerAdd {
                id,
                sources,
                relay,
                admin,
                key_out,
            }) => Self::Gateway(GatewayCommand::CallerAdd {
                id,
                sources,
                relay,
                admin,
                key_out: key_out.map(at),
            }),
            other => other,
        }
    }
}

/// `plakd gateway`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GatewayCommand {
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

/// Which retained heads `session check-binding` decodes (spec 02 §4.5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BindingScope {
    /// Every retained head: the full audit.
    All,
    /// Only heads that can gate a same-key upgrade.
    Gating,
}

pub(crate) const NATIVE_RUN_MAX_PROMPT_BYTES: usize = 64 * 1024;
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::enum_variant_names,
    reason = "CommandHelp is a recursive help subcommand name"
)]
#[cfg_attr(
    not(feature = "maintainer"),
    allow(
        dead_code,
        reason = "maintainer verbs stay on Command for execute/tests; parse cannot emit them"
    )
)]
pub(crate) enum Command {
    Snapshot(crate::snapshot_install::Action),
    Help,
    CommandHelp {
        command: String,
    },
    Version,
    Fork {
        session_id: String,
        confirmed: bool,
    },
    Compact {
        session_id: String,
        confirmed: bool,
    },
    Doctor {
        json: bool,
        audit_runtime: bool,
        verify_cut: bool,
    },
    StoreBackup {
        directory: PathBuf,
        budget_secs: Option<u64>,
        stopped: bool,
    },
    /// `plakd store rehearse --into <dir>`: read-only copies of the product and
    /// tree stores at this build's revisions, for the binding and reopen probes.
    StoreRehearse {
        into: PathBuf,
    },
    StoreStageCut {
        backup: PathBuf,
        source_artifact: PathBuf,
        manifest_sha256: String,
        into: PathBuf,
    },
    StoreCut(CutCommand),
    Gateway(GatewayCommand),
    StatusAll,
    StatusJson,
    StatusProbe(Vec<AccountRef>),
    AccountsList,
    AccountsRemove {
        account: AccountRef,
        confirmed: bool,
    },
    ConfigShow,
    ConfigSet {
        key: String,
        value: String,
        scope: product_config::ConfigWriteScope,
    },
    ConfigEdit,
    ConfigInit,
    /// Record the discovered project `.plak` as trusted configuration.
    ConfigTrust,
    /// Remove the discovered project `.plak` from the trust registry.
    ConfigUntrust,
    KeySet {
        account: AccountRef,
    },
    KeyClear {
        account: AccountRef,
    },
    KeyStatus {
        account: Option<AccountRef>,
    },
    /// `plakd secret set` (the host's named secrets) or `plakd runner secret
    /// set` (this machine's runner secrets).
    SecretSet {
        shelf: crate::home::paths::SecretShelf,
        name: String,
    },
    SecretRm {
        shelf: crate::home::paths::SecretShelf,
        name: String,
    },
    SecretList {
        shelf: crate::home::paths::SecretShelf,
    },
    Mcp(crate::commands::mcp::McpCommand),
    Runner(crate::commands::runner::RunnerCommand),
    Usage {
        account: Option<AccountRef>,
        session_id: Option<String>,
    },
    SessionList {
        include_archived: bool,
    },
    SessionCheckBinding {
        scope: BindingScope,
        summary: bool,
        store_probe: Option<PathBuf>,
    },
    SessionRename {
        id: String,
        title: Option<String>,
    },
    SessionUnarchive {
        id: String,
    },
    SessionArchive {
        id: String,
        yes: bool,
    },
    SessionShow {
        id: String,
    },
    SessionRecover {
        id: String,
    },
    #[cfg(feature = "maintainer")]
    SessionRehearse {
        id: String,
    },
    SessionExport {
        id: String,
        out: Option<PathBuf>,
    },
    SessionTrace {
        id: String,
        out: Option<PathBuf>,
    },
    SessionTraces {
        since: Option<time::OffsetDateTime>,
    },
    SessionTraceReceipt(TraceReceiptRecord),
    SessionImport {
        path: PathBuf,
    },
    SessionDelete {
        id: String,
        yes: bool,
        abandon_children: bool,
        abandon_jobs: bool,
    },
    /// `plakd session reload <id> --expect-binary <binary>`.
    SessionReloadRequest {
        id: String,
        expect_binary: String,
    },
    /// `plakd session gc <id>` or, with `None`, `plakd session gc --all`.
    SessionGc {
        id: Option<String>,
    },
    /// Hidden `plakd version --state-key`.
    StateKey,
    BuildInfo,
    WriteBinaryManifest {
        directory: PathBuf,
    },
    ReloadProbe,
    /// Hidden `plakd version --reopen-probe <id>`.
    ReopenProbe {
        session: String,
        child_binding_probe: bool,
        store_probe: Option<PathBuf>,
    },
    /// `plakd session check-reopen <id>`: this build's read-only exact-reopen
    /// verdict for a root and every open child branch of its tree.
    SessionCheckReopen {
        session: String,
        store_probe: Option<PathBuf>,
        runner_commands: crate::carry::placement::RunnerCommands,
    },
    CarryProbe {
        path: PathBuf,
    },
    ExportVersion,
    /// `plakd tree release --force <tree-id>`: the custody break-glass.
    TreeRelease {
        tree_id: String,
        force: bool,
    },
    /// Abort a pending child retirement offline.
    TreeAbortRetirement {
        tree_id: String,
        child: String,
    },
    StatePruneLegacy {
        yes: bool,
        forget_missing_launches: bool,
        prune_orphaned_references: bool,
    },
    SessionLog {
        id: String,
        kind: Option<String>,
        tail: usize,
        json: bool,
    },
    TelemetryStatus {
        views: bool,
    },
    TelemetrySql {
        query: String,
        json: bool,
    },
    TelemetryPrune {
        max_age_days: Option<u64>,
        max_bytes: Option<u64>,
    },
    CompatibilityNotice(NativeProvider),
    AuthStatus(AccountRef),
    AuthLogin {
        provider: AccountRef,
        mode: NativeLoginMode,
    },
    AuthRefresh(AccountRef),
    AuthLogout {
        provider: AccountRef,
        local_only: bool,
    },
    Models(AccountRef),
    /// Authenticated OpenRouter catalog identifier listing.
    ModelsOpenRouter(AccountRef),
    ModelsPlatform(AccountRef),
    Run {
        provider: AccountRef,
        model: String,
        /// Reasoning effort, exactly as the operator typed `--effort` (SuperGrok/Codex
        /// portable: low|medium|high; the CLI also accepts xhigh|max|ultra and adapters
        /// fail closed when unsupported). `None` means the flag was absent; there is no
        /// silent default.
        effort: Option<ReasoningEffort>,
        composition: Option<product_config::ProductCompositionSelection>,
        prompt: plakous_host_protocol::Draft,
        print_session_id: bool,
        limits: crate::hosted::runtime::RunBounds,
        /// Repeatable `--account <kind>=<ref>` choices. The bare `--account` is `provider`.
        accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
    },
    RunOpenRouter {
        account: AccountRef,
        model: String,
        effort: Option<ReasoningEffort>,
        composition: product_config::ProductCompositionSelection,
        wire: product_config::ProductWireBinding,
        prompt: plakous_host_protocol::Draft,
        print_session_id: bool,
        limits: crate::hosted::runtime::RunBounds,
        /// Repeatable `--account <kind>=<ref>` choices.
        accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
    },
    RunPlatform {
        account: AccountRef,
        provider: crate::hosted::binding::PlatformProvider,
        model: String,
        effort: Option<ReasoningEffort>,
        composition: product_config::ProductCompositionSelection,
        prompt: plakous_host_protocol::Draft,
        print_session_id: bool,
        limits: crate::hosted::runtime::RunBounds,
        /// Repeatable `--account <kind>=<ref>` choices.
        accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
    },
    ContinueSession {
        session_id: String,
        prompt: plakous_host_protocol::Draft,
        print_session_id: bool,
        limits: crate::hosted::runtime::RunBounds,
    },
    Agent {
        account: Option<AccountRef>,
        session_id: Option<String>,
        provider: Option<NativeProvider>,
        platform: Option<crate::hosted::binding::PlatformProvider>,
        wire: Option<product_config::ProductWireBinding>,
        model: Option<String>,
        effort: Option<ReasoningEffort>,
        effort_explicit: bool,
        composition: Option<product_config::ProductCompositionSelection>,
        /// Speak wire v2 on stdio instead of JSONL v1 (hidden, not yet
        /// supported).
        wire_v2: bool,
        /// Repeatable `--account <kind>=<ref>` choices. A bare `--account` is `account`.
        accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
    },
    /// `plakd host`: the per-user host process.
    Host(HostCommand),
    HostInstall(HostInstall),
    /// `plakd host wake --session <id> --text <text>`: submit one prompt to a
    /// session through the running host.
    HostWake {
        session: String,
        text: String,
    },
    /// `plakd host hold --for-upgrade --timeout <seconds>`: hold the running
    /// host's admission for a planned same-key upgrade.
    HostHold {
        timeout: u64,
    },
    /// `plakd host release`: withdraw the upgrade hold.
    HostRelease,
    /// A byte-transparent bridge to the home's existing host.
    HostConnect {
        auto_start: bool,
    },
    /// Hidden `plakd wire schema`: this build's wire v2 JSON Schema.
    WireSchema,
}

/// Operator-selected reasoning effort for subscription runs.
///
/// Dialects fail closed when a model does not admit a level (e.g. SuperGrok
/// rejects xhigh/max/ultra). Preferred capability keeps runs usable if omitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunEffort {
    None,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
}

/// The effort words `--effort` accepts, spelled from the one shared ladder
/// (`crate::hosted::effort`) that templates and this flag both read. No surface
/// carries its own list.
pub(crate) fn run_effort_levels() -> String {
    crate::hosted::effort::levels_pipe_list()
}

/// The one `--effort` usage message, in the ladder's own words.
pub(crate) fn run_effort_usage() -> String {
    format!("effort must be {}", run_effort_levels())
}

impl RunEffort {
    pub(crate) fn as_reasoning_effort(self) -> ReasoningEffort {
        match self {
            Self::Low => ReasoningEffort::Low,
            Self::Medium => ReasoningEffort::Medium,
            Self::High => ReasoningEffort::High,
            Self::XHigh => ReasoningEffort::XHigh,
            Self::Max => ReasoningEffort::Max,
            Self::Ultra => ReasoningEffort::Ultra,
            Self::None => ReasoningEffort::None,
        }
    }

    /// Named levels come from the shared ladder, so a level cannot exist in a
    /// template and be missing from `--effort`.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match crate::hosted::effort::parse(value)? {
            "none" => Some(Self::None),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            _ => None,
        }
    }
}

impl Command {
    /// This command with `plakd agent` speaking wire v2 when `v2` holds;
    /// any other command unchanged.
    #[must_use]
    pub(crate) fn speaking_wire(self, v2: bool) -> Self {
        match self {
            Self::Agent {
                account,
                session_id,
                provider,
                platform,
                wire,
                model,
                effort,
                effort_explicit,
                composition,
                accounts,
                ..
            } => Self::Agent {
                account,
                session_id,
                provider,
                platform,
                wire,
                model,
                effort,
                effort_explicit,
                composition,
                wire_v2: v2,
                accounts,
            },
            other => other,
        }
    }

    pub(crate) const fn diagnostic_verb(&self) -> &'static str {
        match self {
            Self::Help | Self::CommandHelp { .. } => "help",
            Self::Snapshot(_) => "snapshot",
            Self::Version
            | Self::StateKey
            | Self::BuildInfo
            | Self::ReloadProbe
            | Self::WriteBinaryManifest { .. }
            | Self::CarryProbe { .. }
            | Self::ReopenProbe { .. }
            | Self::ExportVersion => "version",
            Self::Fork { .. } => "fork",
            Self::Compact { .. } => "compact",
            Self::Doctor { .. } => "doctor",
            Self::StoreBackup { .. }
            | Self::StoreRehearse { .. }
            | Self::StoreStageCut { .. }
            | Self::StoreCut(_) => "store",
            Self::Gateway(_) => "gateway",
            Self::StatusAll | Self::StatusJson | Self::StatusProbe(_) | Self::AuthStatus(_) => {
                "status"
            }
            Self::AccountsList | Self::AccountsRemove { .. } => "accounts",
            Self::ConfigShow
            | Self::ConfigSet { .. }
            | Self::ConfigEdit
            | Self::ConfigInit
            | Self::ConfigTrust
            | Self::ConfigUntrust => "config",
            Self::KeySet { .. } | Self::KeyClear { .. } | Self::KeyStatus { .. } => "key",
            Self::SecretSet { shelf, .. }
            | Self::SecretRm { shelf, .. }
            | Self::SecretList { shelf } => match shelf {
                crate::home::paths::SecretShelf::Api(_) => "key",
                crate::home::paths::SecretShelf::Named => "secret",
                crate::home::paths::SecretShelf::Runner => "runner",
                crate::home::paths::SecretShelf::Web => "web",
            },
            Self::Mcp(_) => "mcp",
            Self::Runner(_) => "runner",
            Self::Usage { .. } => "usage",
            Self::SessionList { .. }
            | Self::SessionCheckBinding { .. }
            | Self::SessionCheckReopen { .. }
            | Self::SessionRename { .. }
            | Self::SessionUnarchive { .. }
            | Self::SessionArchive { .. }
            | Self::SessionShow { .. }
            | Self::SessionRecover { .. }
            | Self::SessionExport { .. }
            | Self::SessionTrace { .. }
            | Self::SessionTraces { .. }
            | Self::SessionTraceReceipt(_)
            | Self::SessionImport { .. }
            | Self::SessionDelete { .. }
            | Self::SessionGc { .. }
            | Self::SessionReloadRequest { .. }
            | Self::SessionLog { .. } => "session",
            #[cfg(feature = "maintainer")]
            Self::SessionRehearse { .. } => "session",
            Self::StatePruneLegacy { .. } => "state",
            Self::TreeRelease { .. } | Self::TreeAbortRetirement { .. } => "tree",
            Self::TelemetryStatus { .. }
            | Self::TelemetrySql { .. }
            | Self::TelemetryPrune { .. } => "telemetry",
            Self::CompatibilityNotice(_) => "compatibility",
            Self::AuthLogin { .. } => "login",
            Self::AuthRefresh(_) => "refresh",
            Self::AuthLogout { .. } => "logout",
            Self::Models(_) | Self::ModelsOpenRouter(_) | Self::ModelsPlatform(_) => "models",
            Self::Run { .. }
            | Self::RunOpenRouter { .. }
            | Self::RunPlatform { .. }
            | Self::ContinueSession { .. } => "run",
            Self::Agent { .. } => "agent",
            Self::Host(_)
            | Self::HostInstall(_)
            | Self::HostConnect { .. }
            | Self::HostWake { .. }
            | Self::HostHold { .. }
            | Self::HostRelease => "host",
            Self::WireSchema => "wire",
        }
    }

    pub(crate) const fn default_failure_kind(&self) -> CliFailureKind {
        match self {
            Self::AuthStatus(_)
            | Self::AuthLogin { .. }
            | Self::AuthRefresh(_)
            | Self::AuthLogout { .. }
            | Self::Models(_)
            | Self::ModelsOpenRouter(_) => CliFailureKind::Auth,
            _ => CliFailureKind::Internal,
        }
    }
}

pub(crate) fn command_needs_product_state(command: &Command) -> bool {
    matches!(
        command,
        Command::Run { .. }
            | Command::RunOpenRouter { .. }
            | Command::RunPlatform { .. }
            | Command::ContinueSession { .. }
            | Command::Agent { .. }
            | Command::Host(_)
            | Command::SessionList { .. }
            | Command::SessionRename { .. }
            | Command::SessionUnarchive { .. }
            | Command::SessionArchive { .. }
            | Command::SessionRecover { .. }
            | Command::SessionExport { .. }
            | Command::SessionImport { .. }
            | Command::SessionDelete { .. }
            | Command::SessionGc { .. }
            | Command::SessionReloadRequest { .. }
            | Command::Fork { .. }
            | Command::Compact { .. }
            | Command::Usage {
                session_id: Some(_),
                ..
            }
    )
}

pub(crate) fn command_is_read_only(command: &Command) -> bool {
    matches!(
        command,
        Command::StatusAll
            | Command::StatusJson
            | Command::StatusProbe(_)
            | Command::StoreBackup { .. }
            | Command::WireSchema
            | Command::Host(HostCommand {
                verify_only: Some(_),
                ..
            })
            | Command::HostConnect { .. }
            | Command::AccountsList
            | Command::AuthStatus(_)
            | Command::Doctor { .. }
            | Command::KeyStatus { .. }
            | Command::SecretList { .. }
            | Command::Mcp(
                crate::commands::mcp::McpCommand::List
                    | crate::commands::mcp::McpCommand::Show { .. }
            )
            | Command::ConfigShow
            | Command::SessionShow { .. }
            | Command::SessionTrace { .. }
            | Command::SessionTraces { .. }
            | Command::SessionCheckBinding { .. }
            | Command::SessionCheckReopen { .. }
            | Command::StoreRehearse { .. }
            | Command::StoreStageCut { .. }
            | Command::StoreCut(_)
            | Command::SessionLog { .. }
            | Command::Runner(crate::commands::runner::RunnerCommand::CheckObsolete)
    )
}

/// Whether this command runs a model turn on the CLI face.
///
/// Only these arms reach `commands::run::run_config`, and only they leave a
/// resumable session behind, so only they need the watcher. The JSONL face
/// installs its own, with its own announcement, at the top of `run_agent`.
pub(crate) fn runs_a_cli_turn(command: &Command) -> bool {
    matches!(
        command,
        Command::Run { .. }
            | Command::RunOpenRouter { .. }
            | Command::RunPlatform { .. }
            | Command::ContinueSession { .. }
    )
}
