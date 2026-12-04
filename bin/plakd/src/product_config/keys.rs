//! Documented config keys and the parsers that admit their values.

use super::load::ProductConfig;
use super::policy::CEILING_MAX_MODEL_ROUNDS;

/// A value on its way into one documented key: the TOML value a file carried,
/// or the single unquoted argument `plakd config set` takes.
///
/// The two spellings differ for exactly three keys — `[root] agent` reads an
/// empty argument as *clear the pointer*, `[roster] working_set` also accepts
/// a shell shorthand, and a command-line argument is never quoted — so the
/// distinction is the value's own, not a flag beside it.
#[derive(Clone, Copy, Debug)]
pub(super) enum FieldValue<'a> {
    /// A value read out of `config.toml`, with its TOML type.
    Toml(&'a toml::Value),
    /// One `plakd config set` argument, as the shell handed it over.
    Cli(&'a str),
}

/// The working set's array, and the one sentence that names it.
const WORKING_SET_MUST_BE_AN_ARRAY: &str =
    "[roster] working_set must be an array like [\"a\", \"b\"]";

impl<'a> FieldValue<'a> {
    /// The value as a string. A file must spell it as a TOML string.
    pub(super) fn string(self, key: &ConfigKey) -> Result<&'a str, String> {
        match self {
            Self::Cli(value) => Ok(value),
            Self::Toml(toml::Value::String(value)) => Ok(value.as_str()),
            Self::Toml(_) => Err(format!(
                "[{}] {} must be a string",
                key.section(),
                key.key()
            )),
        }
    }

    /// A real TOML boolean. `1`, `yes`, `0` and `no` are not booleans and the
    /// file grammar no longer pretends they are.
    pub(super) fn boolean(self) -> Result<bool, String> {
        match self {
            Self::Cli("true") => Ok(true),
            Self::Cli("false") => Ok(false),
            Self::Toml(toml::Value::Boolean(value)) => Ok(*value),
            _ => Err("boolean config values must be true or false".to_owned()),
        }
    }

    /// The integer the value carries, or `None` when it is not one. The key's
    /// own bound then says what a number out of range is called.
    pub(super) fn integer(self) -> Option<i64> {
        match self {
            Self::Cli(value) => value.trim().parse().ok(),
            Self::Toml(toml::Value::Integer(value)) => Some(*value),
            Self::Toml(_) => None,
        }
    }

    /// The working set: the file's own array of strings, or, from the command
    /// line, that same array or the comma- or space-separated shorthand a
    /// shell is easier to type. One key, one meaning, so a copy-paste out of
    /// `config.toml` cannot be the wrong grammar.
    pub(super) fn names(self) -> Result<Vec<String>, String> {
        self.strings(WORKING_SET_MUST_BE_AN_ARRAY)
    }

    /// An array of strings, from the file or the command line, with the
    /// command line's comma- or space-separated shorthand; `must_be` is the
    /// key's sentence for anything else.
    pub(super) fn strings(self, must_be: &str) -> Result<Vec<String>, String> {
        let array = |values: &[toml::Value]| {
            values
                .iter()
                .map(|value| match value {
                    toml::Value::String(name) => Ok(name.clone()),
                    _ => Err(must_be.to_owned()),
                })
                .collect()
        };
        match self {
            Self::Toml(toml::Value::Array(values)) => array(values),
            Self::Toml(_) => Err(must_be.to_owned()),
            Self::Cli(value) if value.trim().starts_with('[') => {
                let parsed: toml::Value = toml::from_str(&format!("v = {}", value.trim()))
                    .map(|table: toml::Table| table["v"].clone())
                    .map_err(|_| must_be.to_owned())?;
                match parsed {
                    toml::Value::Array(values) => array(&values),
                    _ => Err(must_be.to_owned()),
                }
            }
            Self::Cli(value) => Ok(value
                .split([',', ' '])
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()),
        }
    }
}

/// A key the table does not carry. Removed keys get no named error: they are
/// unknown keys like any other.
pub(super) fn unknown_key(section: &str, key: &str) -> String {
    match (section, key) {
        ("roster", _) => {
            format!("[roster] only accepts working_set; move {key} into agents/<name>.toml")
        }
        // A key above the first header belongs to no section; the whole of
        // its spelling is the name the reader has to fix.
        ("", _) => format!("unknown config key: {key}"),
        _ => format!("unknown config key: {section}.{key}"),
    }
}

/// The removed sections name their replacement.
pub(super) fn removed_or_unknown_section(section: &str) -> String {
    if section == "tui" || section.starts_with("tui.") {
        return "the [tui] section was removed with the public terminal client in 0.0.4; delete it"
            .to_owned();
    }
    if let Some(template) = section.strip_prefix("agent.") {
        return format!(
            "[agent.{template}] in config.toml is no longer a template; move it to ~/.plak/agents/{template}.toml"
        );
    }
    if section == "default" {
        return "unknown config section [default]; tuple fields moved to template files under ~/.plak/agents with [root] agent, and subagents moved to [orchestration]".to_owned();
    }
    if section.starts_with("roster.") {
        return format!(
            "unknown config section [{section}]; [roster] holds only working_set = [\"<template>\", ...]"
        );
    }
    if section == "tools" || section.starts_with("tools.") {
        return format!(
            "unknown config section [{section}]; [tools.<name>] takes fetch_url, web_search or x_search"
        );
    }
    format!("unknown config section [{section}]")
}

/// The key sections `config.toml` accepts, in render order, each with the one
/// sentence the reference file prints above it.
pub const CONFIG_SECTION_DOCS: &[(&str, &str)] = &[
    ("root", "The template new sessions bind at genesis."),
    ("roster", "The templates spawnable this epoch."),
    ("orchestration", "Tree shape and spawn authority."),
    (
        "turn",
        "How long one root turn may run; there is no wall clock.",
    ),
    (
        "jobs",
        "Session-owned process budgets and hard runtime caps.",
    ),
    (
        "api",
        "Direct API-key routes: the input window new sessions are admitted under.",
    ),
    ("compaction", "Automatic transcript compaction."),
    (
        "openai_compat",
        "Home route for openai-compat templates and sessions.",
    ),
    (
        "runtime_store",
        "Home-wide runtime retention bounds; read at host startup.",
    ),
    (
        "skills",
        "Agent Skills under .agents/skills and ~/.agents/skills.",
    ),
    (
        "telemetry",
        "Local analytics store bounds; nothing leaves the machine.",
    ),
    (
        "mcp",
        "The MCP client; servers are [mcp_servers.<id>] tables.",
    ),
    (
        "host",
        "The per-user host: how it treats work a lost host left.",
    ),
    (
        "web",
        "The maintainer web endpoint (plakd host --web): who it admits and where it is served.",
    ),
    (
        "gateway",
        "The separate credential gateway. Required for hosts; standalone account commands can use the local service.",
    ),
];

/// Sections an earlier build refuses as unknown. A render writes one live
/// only when one of its keys is set, so a file `plakd` writes stays loadable
/// by those builds until the operator opts in.
pub(crate) const FORWARD_ONLY_SECTIONS: &[&str] =
    &["host", "web", "gateway", "runtime_store", "openai_compat"];

/// One documented `config.toml` key.
///
/// This table is the one source for the key list: the file parser
/// ([`ProductConfig::parse`]), the `plakd config set` grammar
/// ([`ProductConfig::set_key`]), the renderer behind `plakd config show`,
/// `docs/reference-config/config.toml` ([`ProductConfig::render_annotated`]) and
/// the `docs/spec/07-config-reference.md` §3 table all read it, so none of
/// them can disagree. The default column is not stored: it is what the schema
/// default renders ([`ConfigKey::default_value`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfigKey {
    /// Dotted spelling, which is also the `plakd config set` key.
    pub path: &'static str,
    /// The `ProductConfig` field this key reads and writes.
    pub field: ConfigField,
    /// Value type, in the words the error messages use.
    pub kind: &'static str,
    /// Accepted range or value set; empty when the type is the whole rule.
    pub constraint: &'static str,
    /// What the key does, in one sentence.
    pub doc: &'static str,
    /// Value shown in the reference file when the key carries no value.
    pub example: &'static str,
    /// Whether a save of this key has to move through a successor epoch.
    pub scope: ConfigScope,
}

/// Whether changing a key takes a successor-epoch apply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigScope {
    /// `[root]`, `[roster]` and `[orchestration]`: the tree's own rules, which
    /// only a new epoch may change.
    Epoch,
    /// Everything else: no successor-epoch publication is required. The
    /// owning read site still decides when a running host observes it.
    Immediate,
}

/// The `ProductConfig` field one key reads and writes.
///
/// Naming the field rather than matching the key spelling is what keeps the
/// parser, the setter and the renderer honest: each is one exhaustive match
/// the compiler checks, and the spellings live only in [`CONFIG_KEYS`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ConfigField {
    /// `[root] agent`.
    RootAgent,
    /// `[root] composition`, independent of child template capabilities.
    RootComposition,
    /// `[roster] working_set`.
    WorkingSet,
    /// `[orchestration] subagents`.
    Subagents,
    /// `[turn] auto_continue`.
    AutoContinue,
    /// `[orchestration] max_depth`.
    MaxDepth,
    /// `[orchestration] max_children`.
    MaxChildren,
    /// `[orchestration] max_nodes`.
    MaxNodes,
    /// Dormant checkout reclamation control.
    WorkspaceBudgetMib,
    ChildRetentionDays,
    ChildRetentionCount,
    /// Dormant checkout reclamation control.
    WorkspaceIdleSeconds,
    /// `[orchestration] max_attempts`.
    MaxAttempts,
    /// `[orchestration] transient_resumes`.
    TransientResumes,
    /// `[orchestration] max_concurrent_requests_per_account`.
    RequestsPerAccount,
    /// `[orchestration] require_review_evidence`.
    RequireReviewEvidence,
    /// `[turn] max_model_rounds`.
    MaxModelRounds,
    /// `[jobs] foreground_seconds`.
    JobsForegroundSeconds,
    /// `[jobs] max_runtime_hours`.
    JobsMaxRuntimeHours,
    /// `[api] full_window`.
    ApiFullWindow,
    OpenAiCompatBaseUrl,
    OpenAiCompatKeySecret,
    OpenAiCompatContextWindow,
    OpenAiCompatMaxOutputTokens,
    OpenAiCompatReasoningField,
    OpenAiCompatStrictToolSchemas,
    /// `[host] reload_requests`.
    ReloadRequests,
    /// `[compaction] enabled`.
    CompactionEnabled,
    /// `[compaction] trigger_percent`.
    CompactionTriggerPercent,
    /// `[skills] enabled`.
    SkillsEnabled,
    /// `[telemetry] max_bytes`.
    TelemetryMaxBytes,
    /// `[runtime_store] max_checkpoints`.
    RuntimeStoreMaxCheckpoints,
    /// `[runtime_store] max_objects`.
    RuntimeStoreMaxObjects,
    /// `[runtime_store] max_object_bytes`.
    RuntimeStoreMaxObjectBytes,
    /// `[runtime_store] max_sessions`.
    RuntimeStoreMaxSessions,
    /// `[runtime_store] retire_finished_children`.
    RuntimeStoreRetireFinishedChildren,
    /// `[runtime_store] child_retention_hours`.
    RuntimeStoreChildRetentionHours,
    /// `[runtime_store] retire_requires_archive_receipt`.
    RuntimeStoreRetireRequiresArchiveReceipt,
    /// `[telemetry] max_age_days`.
    TelemetryMaxAgeDays,
    /// `[mcp] client_id_metadata_url`.
    McpClientIdMetadataUrl,
    /// `[host] resume_after_loss`.
    ResumeAfterLoss,
    /// `[web] allow`.
    WebAllow,
    /// `[web] origin`.
    WebOrigin,
    /// Attachment-free web console reads; home-only, captured at host start.
    WebAccountsRead,
    WebCredentialsWrite,
    WebConfigRead,
    WebConfigWrite,
    WebFilesRead,
    WebTerminal,
    /// `[gateway] address`.
    GatewayAddress,
    /// `[gateway] key_file`.
    GatewayKeyFile,
    /// `[gateway] allow_non_tailnet`.
    GatewayAllowNonTailnet,
}

impl ConfigField {
    /// Orchestration authority comes from the operator's product home.
    pub(crate) const fn is_home_only(self) -> bool {
        if self.is_openai_compat() {
            return true;
        }
        matches!(
            self,
            Self::Subagents
                | Self::AutoContinue
                | Self::MaxDepth
                | Self::MaxChildren
                | Self::MaxNodes
                | Self::MaxAttempts
                | Self::TransientResumes
                | Self::RequestsPerAccount
                | Self::RequireReviewEvidence
                | Self::McpClientIdMetadataUrl
                | Self::ReloadRequests
                | Self::ResumeAfterLoss
                | Self::WebAllow
                | Self::WebOrigin
                | Self::WebAccountsRead
                | Self::WebCredentialsWrite
                | Self::WebConfigRead
                | Self::WebConfigWrite
                | Self::WebFilesRead
                | Self::WebTerminal
                | Self::GatewayAddress
                | Self::GatewayKeyFile
                | Self::GatewayAllowNonTailnet
                | Self::RuntimeStoreMaxCheckpoints
                | Self::RuntimeStoreMaxObjects
                | Self::RuntimeStoreMaxObjectBytes
                | Self::RuntimeStoreMaxSessions
                | Self::RuntimeStoreRetireFinishedChildren
                | Self::RuntimeStoreChildRetentionHours
                | Self::RuntimeStoreRetireRequiresArchiveReceipt
        )
    }

    /// The home-only keys a project file names under `[orchestration]`:
    /// every one but those with their own table and warning.
    pub(crate) const fn is_home_orchestration(self) -> bool {
        self.is_home_only()
            && !self.is_openai_compat()
            && !matches!(
                self,
                Self::McpClientIdMetadataUrl
                    | Self::ResumeAfterLoss
                    | Self::WebAllow
                    | Self::WebOrigin
                    | Self::WebAccountsRead
                    | Self::WebCredentialsWrite
                    | Self::WebConfigRead
                    | Self::WebConfigWrite
                    | Self::WebFilesRead
                    | Self::WebTerminal
                    | Self::GatewayAddress
                    | Self::GatewayKeyFile
                    | Self::GatewayAllowNonTailnet
                    | Self::RuntimeStoreMaxCheckpoints
                    | Self::RuntimeStoreMaxObjects
                    | Self::RuntimeStoreMaxObjectBytes
                    | Self::RuntimeStoreMaxSessions
                    | Self::RuntimeStoreRetireFinishedChildren
                    | Self::RuntimeStoreChildRetentionHours
                    | Self::RuntimeStoreRetireRequiresArchiveReceipt
            )
    }

    pub(crate) const fn is_openai_compat(self) -> bool {
        matches!(
            self,
            Self::OpenAiCompatBaseUrl
                | Self::OpenAiCompatKeySecret
                | Self::OpenAiCompatContextWindow
                | Self::OpenAiCompatMaxOutputTokens
                | Self::OpenAiCompatReasoningField
                | Self::OpenAiCompatStrictToolSchemas
        )
    }
}

impl ConfigKey {
    /// Section the key lives in, without brackets.
    #[must_use]
    pub fn section(&self) -> &'static str {
        self.split().0
    }

    /// Key spelling inside the section.
    #[must_use]
    pub fn key(&self) -> &'static str {
        self.split().1
    }

    fn split(&self) -> (&'static str, &'static str) {
        match self.path.split_once('.') {
            Some(parts) => parts,
            None => (self.path, self.path),
        }
    }

    /// The key's effective default, or `(unset)` where omission does not
    /// select a value. Derived from the configuration defaults.
    #[must_use]
    pub fn default_value(&self) -> String {
        use crate::openai_compat_product::{DEFAULT_OUTPUT_TOKENS, DEFAULT_PROFILE};

        match self.field {
            ConfigField::OpenAiCompatMaxOutputTokens => {
                return DEFAULT_OUTPUT_TOKENS.to_string();
            }
            ConfigField::OpenAiCompatReasoningField => {
                return DEFAULT_PROFILE.reasoning_field.to_string();
            }
            ConfigField::OpenAiCompatStrictToolSchemas => {
                return DEFAULT_PROFILE.strict_tool_schemas.to_string();
            }
            _ => {}
        }
        ProductConfig::default_product()
            .field_value(self.field)
            .map_or_else(|| "(unset)".to_owned(), |value| value.to_string())
    }

    /// The two comment lines the reference file prints above the key.
    #[must_use]
    pub fn comment_block(&self) -> String {
        let mut facts = format!("type: {} · default: {}", self.kind, self.default_value());
        if !self.constraint.is_empty() {
            facts.push_str(&format!(" · {}", self.constraint));
        }
        format!("\n# {}\n# {facts}\n", self.doc)
    }
}

/// The table row a `plakd config set` key names by its dotted spelling.
#[must_use]
pub fn config_key(key: &str) -> Option<&'static ConfigKey> {
    CONFIG_KEYS.iter().find(|row| row.path == key)
}

/// Every `config.toml` key, in render order.
pub const CONFIG_KEYS: &[ConfigKey] = &[
    ConfigKey {
        path: "openai_compat.base_url",
        field: ConfigField::OpenAiCompatBaseUrl,
        kind: "string",
        constraint: "HTTPS or HTTP to a loopback literal; home-scoped",
        doc: "Base URL; the route appends /chat/completions.",
        example: "\"http://127.0.0.1:8080/v1\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "openai_compat.api_key_secret",
        field: ConfigField::OpenAiCompatKeySecret,
        kind: "string",
        constraint: "named secret; home-scoped",
        doc: "Optional gateway-held bearer by secret name, never literal key text.",
        example: "\"local-inference\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "openai_compat.context_window",
        field: ConfigField::OpenAiCompatContextWindow,
        kind: "integer",
        constraint: "positive tokens, greater than max_output_tokens; home-scoped",
        doc: "Operator-declared context window for model literals on this endpoint.",
        example: "32768",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "openai_compat.max_output_tokens",
        field: ConfigField::OpenAiCompatMaxOutputTokens,
        kind: "integer",
        constraint: "1..=4294967295; home-scoped",
        doc: "Reserve and request at most this many completion tokens.",
        example: "4096",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "openai_compat.reasoning_field",
        field: ConfigField::OpenAiCompatReasoningField,
        kind: "bool",
        constraint: "true or false; home-scoped",
        doc: "Read visible reasoning fields without requesting a reasoning effort.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "openai_compat.strict_tool_schemas",
        field: ConfigField::OpenAiCompatStrictToolSchemas,
        kind: "bool",
        constraint: "true or false; home-scoped",
        doc: "Emit the optional strict field for tool functions.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "root.composition",
        field: ConfigField::RootComposition,
        kind: "enum",
        constraint: "direct|plakous-default|native-ptc|js-ptc|py-ptc|py-sdk",
        doc: "Root-only composition override for the exact root account/model tuple, validated against its account/model. Changing root.agent or applying a profile clears it. Children keep their own template composition. py-sdk uses the typed Python SDK and is not valid in child templates.",
        example: "\"py-sdk\"",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "root.agent",
        field: ConfigField::RootAgent,
        kind: "string",
        constraint: "names an agents/<name>.toml file; [a-z][a-z0-9-]{0,31}, and never a section name",
        doc: "Template a new session binds at genesis; unset leaves the tuple to the CLI flags or the shell binding.",
        example: "\"root-agent\"",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "roster.working_set",
        field: ConfigField::WorkingSet,
        kind: "array of string",
        constraint: "0..=5 names, no duplicates, each a template file with a description",
        doc: "Templates the root may spawn this epoch; every other node spawns from its own template's spawns list.",
        example: "[\"worker\", \"reviewer\"]",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.subagents",
        field: ConfigField::Subagents,
        kind: "bool",
        constraint: "true or false",
        doc: "Whether the topology tools are compiled into the root catalog at all.",
        example: "true",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.max_depth",
        field: ConfigField::MaxDepth,
        kind: "integer",
        constraint: "1..=4",
        doc: "Deepest node the tree admits, counting the root as depth 0.",
        example: "4",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.max_children",
        field: ConfigField::MaxChildren,
        kind: "integer",
        constraint: "1..=64",
        doc: "Active or undelivered direct children; dormant children release slots.",
        example: "8",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.max_nodes",
        field: ConfigField::MaxNodes,
        kind: "integer",
        constraint: "1..=65",
        doc: "Root plus active, undelivered or recovery-required nodes.",
        example: "32",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.workspace_idle_seconds",
        field: ConfigField::WorkspaceIdleSeconds,
        kind: "integer",
        constraint: "1..=65535",
        doc: "Idle seconds before lossless dormant-checkout reclamation.",
        example: "600",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.workspace_budget_mib",
        field: ConfigField::WorkspaceBudgetMib,
        kind: "integer",
        constraint: "1..=65535",
        doc: "Soft fork-checkout disk budget in MiB; retains uncovered work.",
        example: "4096",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.child_retention_days",
        field: ConfigField::ChildRetentionDays,
        kind: "integer",
        constraint: "1..=65535",
        doc: "Days before a sealed dormant child conversation is retired, unless superseded by nonzero runtime_store.child_retention_hours.",
        example: "7",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.child_retention_count",
        field: ConfigField::ChildRetentionCount,
        kind: "integer",
        constraint: "1..=65535",
        doc: "Dormant conversations retained; protected work refs never expire.",
        example: "128",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.max_attempts",
        field: ConfigField::MaxAttempts,
        kind: "integer",
        constraint: "1..=256",
        doc: "Attempts one root prompt may open across the tree.",
        example: "64",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.transient_resumes",
        field: ConfigField::TransientResumes,
        kind: "integer",
        constraint: "0..=2",
        doc: "New continuation turns after transient failure per root user prompt or child attempt; 0 disables automatic continuation.",
        example: "1",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "orchestration.max_concurrent_requests_per_account",
        field: ConfigField::RequestsPerAccount,
        kind: "integer",
        constraint: "1..=64",
        doc: "Model requests one account may have in flight across the root and every descendant; excess requests wait in order for a slot. Takes effect on the next launch.",
        example: "8",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "orchestration.require_review_evidence",
        field: ConfigField::RequireReviewEvidence,
        kind: "bool",
        constraint: "true or false",
        doc: "When true, adopt_candidate refuses unless its evidence names a subtree attempt that referenced the candidate.",
        example: "false",
        scope: ConfigScope::Epoch,
    },
    ConfigKey {
        path: "turn.auto_continue",
        field: ConfigField::AutoContinue,
        kind: "bool",
        constraint: "true or false",
        doc: "Wake an idle interactive root when background processes finish or child results or questions arrive. Takes effect immediately; JSONL and children do not auto-continue.",
        example: "true",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "turn.max_model_rounds",
        field: ConfigField::MaxModelRounds,
        kind: "integer",
        constraint: "1..=1024",
        doc: "Model rounds one root turn may run; the next round must answer without tools. A turn has no wall clock, so this is what stops a runaway turn. Takes effect when a session next attaches; a running turn keeps the cap it was admitted under.",
        example: "512",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "jobs.foreground_seconds",
        field: ConfigField::JobsForegroundSeconds,
        kind: "integer",
        constraint: "1..=600",
        example: "30",
        doc: "Default process foreground budget before promotion. A fresh Codex exec_command start yields after its own yield_time_ms instead and is not governed by this setting. Bound at session construction and rebind; exact reopen keeps the stored value.",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "jobs.max_runtime_hours",
        field: ConfigField::JobsMaxRuntimeHours,
        kind: "integer",
        constraint: "1..=24",
        example: "10",
        doc: "Hard runtime cap per background process. Bound at session construction and rebind; exact reopen keeps the stored value.",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "api.full_window",
        field: ConfigField::ApiFullWindow,
        kind: "bool",
        constraint: "true or false",
        example: "false",
        doc: "Admit direct API sessions (openai, anthropic, xai-api) under the model's full input window instead of the provider's price threshold. Bound at session construction and rebind; exact reopen keeps the stored value.",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "host.reload_requests",
        field: ConfigField::ReloadRequests,
        kind: "bool",
        constraint: "true or false; home-scoped",
        doc: "Permit this user's own processes to request a hosted-session reload (plakd session reload <session> --expect-binary <id>). The serving host records the outcome and points to the operator-managed host restart; replacing a client does not upgrade its sessions.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "compaction.enabled",
        field: ConfigField::CompactionEnabled,
        kind: "bool",
        constraint: "",
        doc: "Automatic transcript compaction when a session approaches its context bound.",
        example: "true",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "compaction.trigger_percent",
        field: ConfigField::CompactionTriggerPercent,
        kind: "integer",
        constraint: "1..=100; unset uses the route default",
        doc: "Lower the scheduled compaction trigger as a percent of the context window, within safe input bounds. A template override wins; existing sessions read the setting at their next fence.",
        example: "85",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "skills.enabled",
        field: ConfigField::SkillsEnabled,
        kind: "bool",
        constraint: "true or false",
        doc: "Discover Agent Skills (<workspace>/.agents/skills, then ~/.agents/skills; both on the selected runner for a remote session, using that runner process's home, never the host's) when a session is constructed, list them in its instructions, let its read tool read files under that user skill root on the same machine, and give Claude-vocabulary sessions the Skill tool. Bound when a new session or spawn is constructed; exact reopen keeps the listing and tools it froze, and a fork, rebind or switch keeps the source session's on or off.",
        example: "true",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.max_sessions",
        field: ConfigField::RuntimeStoreMaxSessions,
        kind: "integer",
        constraint: "greater than 0, representable by the SQLite and platform integer ranges; home-scoped",
        doc: "Whole runtime-store session cap; includes children and archived sessions. Serving hosts read these limits at startup.",
        example: "1024",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.max_checkpoints",
        field: ConfigField::RuntimeStoreMaxCheckpoints,
        kind: "integer",
        constraint: "at least 16, representable by the SQLite and platform integer ranges; home-scoped",
        doc: "Whole runtime-store cap; checkpoints, not disk usage. Serving hosts read these limits at startup.",
        example: "524288",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.max_objects",
        field: ConfigField::RuntimeStoreMaxObjects,
        kind: "integer",
        constraint: "at least 16, representable by the SQLite and platform integer ranges; home-scoped",
        doc: "Whole runtime-store cap; objects, not disk usage. Serving hosts read these limits at startup.",
        example: "4194304",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.max_object_bytes",
        field: ConfigField::RuntimeStoreMaxObjectBytes,
        kind: "integer",
        constraint: "at least 16, representable by the SQLite and platform integer ranges; home-scoped",
        doc: "Whole runtime-store cap; accounted object payload and edge bytes, not disk usage. Serving hosts read these limits at startup.",
        example: "4294967296",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.retire_finished_children",
        field: ConfigField::RuntimeStoreRetireFinishedChildren,
        kind: "bool",
        constraint: "true or false; home-scoped",
        doc: "Retire settled child runtimes after their result is consumed. Serving hosts read this at startup.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.child_retention_hours",
        field: ConfigField::RuntimeStoreChildRetentionHours,
        kind: "integer",
        constraint: "0..=65535; home-scoped",
        doc: "Override the child retirement age for all attached trees. Zero keeps each tree's epoch age. Serving hosts read this at startup.",
        example: "0",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "runtime_store.retire_requires_archive_receipt",
        field: ConfigField::RuntimeStoreRetireRequiresArchiveReceipt,
        kind: "bool",
        constraint: "true or false; home-scoped",
        doc: "Require a verified archive receipt for the exact child revision before retirement. Serving hosts read this at startup.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "telemetry.max_bytes",
        field: ConfigField::TelemetryMaxBytes,
        kind: "integer",
        constraint: "greater than 0; zero is refused as ambiguous. 536870912 is 512 MiB",
        doc: "Best-effort byte retention target for the main database, WAL and SHM; busy readers or unfinished sessions may keep it above target.",
        example: "536870912",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "telemetry.max_age_days",
        field: ConfigField::TelemetryMaxAgeDays,
        kind: "integer",
        constraint: "greater than 0; zero is refused as ambiguous",
        doc: "Retention cutoff for local analytics rows, in days.",
        example: "90",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "mcp.client_id_metadata_url",
        field: ConfigField::McpClientIdMetadataUrl,
        kind: "string",
        constraint: "https:// URL with a path, no query or fragment; home-scoped",
        doc: "The OAuth Client ID Metadata Document that identifies Plak to an MCP authorization server that supports one (spec 01 §8.5). Unset disables that registration path; the document lists the redirect URI http://127.0.0.1/callback, which a server matches on any port. Takes effect at the next plakd mcp login.",
        example: "\"https://plak.example/oauth/client.json\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "host.resume_after_loss",
        field: ConfigField::ResumeAfterLoss,
        kind: "enum",
        constraint: "hold|continue; unset continues under plakd host and holds in embedded faces; home-scoped",
        doc: "Whether the root and sub-agents that lost their owner (a crash or a proven lease loss) hold for the operator's Resume or continue once by themselves with a new instruction turn, the root's restored queue draining too (chapter 03 §14.1). A loss that interrupted a continuation itself holds under either policy. Read when the root attaches and opens, and by plakd host's start scan, which opens eligible held roots under continue.",
        example: "\"hold\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.allow",
        field: ConfigField::WebAllow,
        kind: "array of string",
        constraint: "tailnet logins, no duplicates; unset admits no one; home-scoped",
        doc: "The tailnet logins (Tailscale-User-Login) plakd host --web admits through tailscale serve. Read when plakd host starts with --web.",
        example: "[\"you@example.com\"]",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.origin",
        field: ConfigField::WebOrigin,
        kind: "string",
        constraint: "https://<host>[:port], nothing after it; home-scoped",
        doc: "The exact origin tailscale serve publishes plakd host --web at; every request must name its host and a WebSocket upgrade its origin. Read when plakd host starts with --web.",
        example: "\"https://host.example.ts.net\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.accounts_read",
        field: ConfigField::WebAccountsRead,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Allow admitted web principals to read home account status and usage. Same-user sockets are trusted independently. Captured at host startup; restart to change it.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.credentials_write",
        field: ConfigField::WebCredentialsWrite,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Allow confirmed operator credential mutations. Requires accounts_read; home-only, default off and captured at host startup. Credentials replace this user's machine-wide selected account, not the browser's credentials.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.config_read",
        field: ConfigField::WebConfigRead,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Allow admitted web principals to read home profiles, templates and allowlisted configuration. Same-user sockets are trusted independently. Captured at host startup; restart to change it.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.config_write",
        field: ConfigField::WebConfigWrite,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Allow confirmed allowlisted home configuration, template and profile writes. Grants deferred execution through tools, on_mint and env. Requires config_read; home-only, default off and captured at host startup.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.files_read",
        field: ConfigField::WebFilesRead,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Allow admitted web principals to inspect saved workspaces and Changes. Exact file bytes may contain secrets. Same-user sockets are trusted independently; default off and captured at host startup.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "web.terminal",
        field: ConfigField::WebTerminal,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Allow confirmed interactive operator shells as the runner user. Shells are not confined to the workspace. Same-user sockets are trusted independently; default off and captured at host startup.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "gateway.address",
        field: ConfigField::GatewayAddress,
        kind: "string",
        constraint: "Required for hosts; unix:<absolute path> or tcp:<ip>:<port>; loopback, tailnet or allow_non_tailnet; home-scoped; host restart required",
        doc: "Where the host sends account and relay calls. plakd host install sets the default Unix socket. Standalone account administration without host configuration targets the local gateway service; neither mode opens credentials in-process.",
        example: "\"unix:/run/user/1000/plak/gateway.sock\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "gateway.key_file",
        field: ConfigField::GatewayKeyFile,
        kind: "string",
        constraint: "absolute path; single-link regular file owned by euid, mode 0600 (no symlink/hardlink, max 16 KiB); home-scoped; host restart required",
        doc: "The caller key file for a configured gateway address. A tcp address defaults to the home secrets gateway.key; a unix address sends a key only when this is set, and a same-UID unix peer without one is the local administrator. Captured at host startup.",
        example: "\"/home/user/.plak/secrets/gateway.key\"",
        scope: ConfigScope::Immediate,
    },
    ConfigKey {
        path: "gateway.allow_non_tailnet",
        field: ConfigField::GatewayAllowNonTailnet,
        kind: "bool",
        constraint: "true or false; home-scoped; host restart required",
        doc: "Admit a tcp gateway address outside loopback and the tailnet ranges. Default false. Captured at host startup.",
        example: "false",
        scope: ConfigScope::Immediate,
    },
];

static HOSTED_LOSSES_CONTINUE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Called once by `plakd host`: in that process an unset
/// `[host] resume_after_loss` continues, so a restart is safe with live
/// children (spec 02 §4.6). Embedded faces keep holding.
pub(crate) fn continue_hosted_losses() {
    HOSTED_LOSSES_CONTINUE.store(true, std::sync::atomic::Ordering::Release);
}

pub(crate) fn hosted_losses_continue() -> bool {
    HOSTED_LOSSES_CONTINUE.load(std::sync::atomic::Ordering::Acquire)
}

/// `[host] resume_after_loss`: what a root whose owner was lost does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeAfterLoss {
    /// Hold for the operator's Resume; the embedded default when unset.
    Hold,
    /// Continue by itself; the `plakd host` default when unset.
    Continue,
}

impl ResumeAfterLoss {
    /// The spelling `config.toml` carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Continue => "continue",
        }
    }

    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "hold" => Ok(Self::Hold),
            "continue" => Ok(Self::Continue),
            _ => Err("[host] resume_after_loss must be hold or continue".to_owned()),
        }
    }
}

/// A Client ID Metadata Document URL: `https://` with a path beyond `/`,
/// no query, fragment or credentials.
pub(super) fn check_client_id_metadata_url(url: &str) -> Result<(), String> {
    let refused = || {
        "mcp.client_id_metadata_url must be an https:// URL with a path, without query or fragment"
            .to_owned()
    };
    let rest = url.strip_prefix("https://").ok_or_else(refused)?;
    let (authority, path) = rest.split_once('/').ok_or_else(refused)?;
    if authority.is_empty()
        || authority.contains('@')
        || path.is_empty()
        || url.contains(['?', '#'])
        || url
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(refused());
    }
    Ok(())
}

pub(super) fn parse_bound(key: &str, value: FieldValue<'_>, ceiling: u16) -> Result<u16, String> {
    match value.integer().and_then(|bound| u16::try_from(bound).ok()) {
        Some(bound) if (1..=ceiling).contains(&bound) => Ok(bound),
        _ => Err(format!(
            "[orchestration] {key} must be an integer between 1 and {ceiling}"
        )),
    }
}

pub(super) fn parse_max_model_rounds(value: FieldValue<'_>) -> Result<u16, String> {
    match value
        .integer()
        .and_then(|rounds| u16::try_from(rounds).ok())
    {
        Some(rounds) if (1..=CEILING_MAX_MODEL_ROUNDS).contains(&rounds) => Ok(rounds),
        _ => Err(format!(
            "[turn] max_model_rounds must be an integer between 1 and {CEILING_MAX_MODEL_ROUNDS}"
        )),
    }
}

/// `telemetry.*` bounds: zero is ambiguous between "unlimited" and
/// "disabled", so it is refused; the pruner relies on a finite cutoff.
pub(super) fn parse_positive(key: &str, value: FieldValue<'_>) -> Result<u64, String> {
    match value
        .integer()
        .and_then(|parsed| u64::try_from(parsed).ok())
    {
        Some(parsed) if parsed > 0 => Ok(parsed),
        _ => Err(format!("{key} must be a positive integer")),
    }
}

/// A `u64` the product holds for the telemetry store as the `i64` a TOML
/// integer is. Neither bound can have come from a file above the TOML
/// maximum, so the saturation is unreachable from a config and is here so the
/// renderer has no panic in it.
pub(super) fn saturating_toml_integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
