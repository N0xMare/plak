//! Resolved home settings for a hosted home. No endpoint or credential source
//! is accepted here; the hosted deployment binds its gateway independently.

use std::collections::BTreeMap;

use crate::topology::{Delegation, Tier};
use crate::{CompositionSelection, ProtocolSelection};
use serde::{Deserialize, Deserializer, Serialize};

/// The only settings document revision this reader accepts.
pub const HOSTED_SETTINGS_REVISION: u32 = 1;

/// Longest `display_name`, in Unicode scalar values.
pub const DISPLAY_NAME_CHARS: usize = 64;
/// Longest `summary`, in Unicode scalar values.
pub const SUMMARY_CHARS: usize = 200;
/// Most `tags` on one template or profile.
pub const TAG_LIMIT: usize = 8;
/// Longest tag, in Unicode scalar values.
pub const TAG_CHARS: usize = 32;

/// Revision discriminator. It can only be constructed for this revision.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct HostedSettingsRevision;

impl TryFrom<u32> for HostedSettingsRevision {
    type Error = String;

    fn try_from(revision: u32) -> Result<Self, Self::Error> {
        if revision == HOSTED_SETTINGS_REVISION {
            Ok(Self)
        } else {
            Err(format!("unsupported hosted settings revision {revision}"))
        }
    }
}

impl From<HostedSettingsRevision> for u32 {
    fn from(_: HostedSettingsRevision) -> Self {
        HOSTED_SETTINGS_REVISION
    }
}

/// Versioned settings produced by the native home loader, not an input to
/// that loader. Profiles name templates; all account names are references.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedSettings {
    pub revision: HostedSettingsRevision,
    pub default_profile: HostedProfile,
    pub profiles: BTreeMap<String, HostedProfile>,
    pub templates: BTreeMap<String, HostedTemplate>,
    pub prompts: HostedPrompts,
    pub tools: HostedToolPolicy,
    pub principals: Vec<String>,
    pub subagents: bool,
    pub max_model_rounds: u16,
    pub compaction_enabled: bool,
    pub compaction_trigger_percent: Option<u8>,
    /// The home's one operator-configured compatible Chat endpoint, which
    /// `openai-compat` templates run on. Omitted when unset, so a document
    /// without it encodes exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_compat: Option<HostedOpenAiCompat>,
    /// Direct API route options. Omitted at their defaults.
    #[serde(default, skip_serializing_if = "HostedApiSettings::is_default")]
    pub api: HostedApiSettings,
    /// Tree bounds and workspace policy a new session freezes into its
    /// epoch. Omitted at their defaults.
    #[serde(
        default,
        skip_serializing_if = "HostedOrchestrationSettings::is_default"
    )]
    pub orchestration: HostedOrchestrationSettings,
    /// MCP servers, Code Mode and external agents per template. When
    /// omitted, lines read the deployment's `LINE_TOOLS` document instead.
    /// It names secrets; their values stay in the deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_tools: Option<HostedLineTools>,
}

/// `[api]`: direct API-key route options.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedApiSettings {
    /// Bind the `openai`, `anthropic` and `xai-api` routes to the model's
    /// full input window instead of its long-context price threshold.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_window: bool,
}

impl HostedApiSettings {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `[orchestration]`: the bounds and workspace policy a session freezes at
/// creation. Values are as written; [`Self::validate`] refuses any outside
/// its range, naming the key.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedOrchestrationSettings {
    /// Deepest node the tree admits, the root at depth 0: 1..=4.
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    /// Direct children one node may hold: 1..=64.
    #[serde(default = "default_max_children")]
    pub max_children: u32,
    /// Nodes the whole tree may hold, root included: 1..=65.
    #[serde(default = "default_max_nodes")]
    pub max_nodes: u32,
    /// Idle seconds before a dormant checkout is reclaimed: 1..=65535.
    #[serde(default = "default_workspace_idle_seconds")]
    pub workspace_idle_seconds: u32,
    /// Soft fork-checkout disk budget, in MiB: 1..=65535. Frozen into the
    /// epoch, but inert until the runner reports checkout sizes.
    #[serde(default = "default_workspace_budget_mib")]
    pub workspace_budget_mib: u32,
}

const fn default_max_depth() -> u32 {
    crate::topology::DEFAULT_GRANT_DEPTH as u32
}
#[expect(
    clippy::cast_possible_truncation,
    reason = "the default is 8, far below u32::MAX"
)]
const fn default_max_children() -> u32 {
    crate::topology::DEFAULT_DIRECT_CHILDREN as u32
}
#[expect(
    clippy::cast_possible_truncation,
    reason = "the default is 32, far below u32::MAX"
)]
const fn default_max_nodes() -> u32 {
    crate::topology::DEFAULT_TREE_NODES as u32
}
const fn default_workspace_idle_seconds() -> u32 {
    600
}
const fn default_workspace_budget_mib() -> u32 {
    4096
}

impl Default for HostedOrchestrationSettings {
    fn default() -> Self {
        Self {
            max_depth: default_max_depth(),
            max_children: default_max_children(),
            max_nodes: default_max_nodes(),
            workspace_idle_seconds: default_workspace_idle_seconds(),
            workspace_budget_mib: default_workspace_budget_mib(),
        }
    }
}

impl HostedOrchestrationSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Checks every bound against its range.
    ///
    /// # Errors
    /// Names the first key outside its range.
    pub fn validate(&self) -> Result<(), String> {
        use crate::topology::{MAX_DIRECT_CHILDREN, MAX_TREE_DEPTH, MAX_TREE_NODES};
        let max = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        for (key, value, ceiling) in [
            ("max_depth", self.max_depth, u32::from(MAX_TREE_DEPTH)),
            ("max_children", self.max_children, max(MAX_DIRECT_CHILDREN)),
            ("max_nodes", self.max_nodes, max(MAX_TREE_NODES)),
            (
                "workspace_idle_seconds",
                self.workspace_idle_seconds,
                u32::from(u16::MAX),
            ),
            (
                "workspace_budget_mib",
                self.workspace_budget_mib,
                u32::from(u16::MAX),
            ),
        ] {
            if !(1..=ceiling).contains(&value) {
                return Err(format!("orchestration.{key} must be in 1..={ceiling}"));
            }
        }
        Ok(())
    }
}

/// The line tools a home's templates run with: the shape of the
/// deployment's `LINE_TOOLS` document. Every credential is a deployment
/// secret named by `bearer_secret`, never a value.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedLineTools {
    /// Offer the external agent tools on every root line unless its
    /// template sets `external_agents: false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub root_external_agents: bool,
    /// Default `agent_mode` for `external_agent_spawn` when the model
    /// omits one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agent_default_mode: Option<String>,
    /// Tools per settings template name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub templates: BTreeMap<String, HostedTemplateTools>,
    /// Streamable HTTP MCP servers by id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, HostedMcpServer>,
}

/// How a line presents one optional pack's or MCP server's tools: found
/// through the deferred catalog (`tool_search` and `tool_call`, or
/// `tools.search` and `tools.call` in a Code Mode cell), or up front.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedToolExposure {
    /// Listed by namespace in the prompt and found on demand.
    #[default]
    Deferred,
    /// Presented to the model like the coding tools.
    Eager,
}

impl HostedToolExposure {
    /// Whether this is the default, deferred exposure.
    #[must_use]
    pub const fn is_deferred(&self) -> bool {
        matches!(self, Self::Deferred)
    }
}

/// The deferred namespaces of the optional packs a template may present
/// eagerly; an MCP server's is `mcp:<id>`.
pub const PACK_NAMESPACES: [&str; 4] = ["sessions", "web", "image", "amp"];

/// The line tools one template enables.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(from = "TemplateToolsDocument")]
pub struct HostedTemplateTools {
    /// Overrides `root_external_agents` for this template's root lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agents: Option<bool>,
    /// MCP server ids, each one configured under `mcp`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<String>,
    /// Exposure by deferred namespace (one of [`PACK_NAMESPACES`] or
    /// `mcp:<id>` of an enabled server), over each server's own; every
    /// other namespace is deferred.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exposure: BTreeMap<String, HostedToolExposure>,
}

/// [`HostedTemplateTools`] as a document spells it. The retired `code_mode`
/// switch still decodes, so stored settings revisions and deployment
/// documents that carry it stay readable; it enables nothing and is never
/// written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateToolsDocument {
    #[serde(default, rename = "code_mode")]
    _code_mode: bool,
    #[serde(default)]
    external_agents: Option<bool>,
    #[serde(default)]
    mcp: Vec<String>,
    #[serde(default)]
    exposure: BTreeMap<String, HostedToolExposure>,
}

impl From<TemplateToolsDocument> for HostedTemplateTools {
    fn from(document: TemplateToolsDocument) -> Self {
        Self {
            external_agents: document.external_agents,
            mcp: document.mcp,
            exposure: document.exposure,
        }
    }
}

/// One Streamable HTTP MCP server.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedMcpServer {
    /// Endpoint URL.
    pub url: String,
    /// Service binding the requests go through; empty fetches the URL.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub binding: String,
    /// Deployment secret holding the bearer token, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_secret: Option<String>,
    /// Non-secret headers sent on every request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Allowlist of the server's tool names; every tool when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Whether the home's credential gateway holds the bearer, under the
    /// `mcp-<id>` account its `gateway.toml` pins to this URL; it then names
    /// no `bearer_secret` and no `binding`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gateway: bool,
    /// How lines present the server's tools; deferred when omitted.
    #[serde(default, skip_serializing_if = "HostedToolExposure::is_deferred")]
    pub exposure: HostedToolExposure,
}

/// One OpenAI-compatible Chat Completions server (`llama.cpp`, vLLM,
/// Ollama and the like) the home's credential gateway relays to. It names no
/// credential: an optional bearer stays with the gateway, which must pin the
/// same endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedOpenAiCompat {
    /// Base URL; the route appends `/chat/completions`. HTTPS, or HTTP to a
    /// loopback or private address literal.
    pub base_url: String,
    /// Operator-declared context window, in tokens, of the models served.
    pub context_window: u64,
    /// Completion tokens reserved and requested at most; the route's default
    /// when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Read visible reasoning fields without requesting a reasoning effort.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reasoning_field: bool,
    /// Emit the optional `strict` field for tool functions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_tool_schemas: bool,
}

/// Default or exact named profile selection, resolved on the native side.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedProfile {
    pub root: Option<String>,
    pub working_set: Vec<String>,
    pub root_composition: Option<CompositionSelection>,
    /// Human name for pickers, at most [`DISPLAY_NAME_CHARS`]. Presentation only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "display_name"
    )]
    pub display_name: Option<String>,
    /// One-line human summary, at most [`SUMMARY_CHARS`]. Presentation only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "summary"
    )]
    pub summary: Option<String>,
    /// At most [`TAG_LIMIT`] labels of at most [`TAG_CHARS`]. Presentation only.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "tags"
    )]
    pub tags: Vec<String>,
}

/// The portable parts of one resolved agent template.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTemplate {
    /// Canonical provider kind (the default account reference for that kind).
    pub account: String,
    pub model: String,
    pub effort: Option<String>,
    pub processing_tier: Option<String>,
    pub composition: CompositionSelection,
    pub protocol: ProtocolSelection,
    pub description: String,
    pub max_tier: Tier,
    /// Names in declaration order. Hosted bind refuses unsupported selections.
    pub tools: Vec<String>,
    pub spawns: Vec<String>,
    pub runner: Option<String>,
    pub may_adopt: bool,
    pub delegation: Delegation,
    pub cost_tier: Option<u8>,
    pub max_turns: Option<u32>,
    pub compaction_trigger_percent: Option<u8>,
    /// Native mint commands/environments are not transferred. A hosted spawn
    /// that would need them must refuse rather than skip the configured effect.
    pub requires_native_mint: bool,
    pub show_model: bool,
    /// Human name for pickers, at most [`DISPLAY_NAME_CHARS`]. Presentation
    /// only: it never reaches a prompt, a tool or a binding.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "display_name"
    )]
    pub display_name: Option<String>,
    /// One-line human summary, at most [`SUMMARY_CHARS`]. Presentation only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "summary"
    )]
    pub summary: Option<String>,
    /// At most [`TAG_LIMIT`] labels of at most [`TAG_CHARS`]. Presentation only.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "tags"
    )]
    pub tags: Vec<String>,
}

/// Presentation text is nonempty, bounded in Unicode scalar values and free
/// of control characters. Absence is spelled by omitting the field or `null`.
fn presentation_text(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.chars().count() <= limit && !text.chars().any(char::is_control)
}

fn bounded_text<'de, D: Deserializer<'de>>(
    deserializer: D,
    field: &str,
    limit: usize,
) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    if text
        .as_deref()
        .is_some_and(|text| !presentation_text(text, limit))
    {
        return Err(serde::de::Error::custom(format!(
            "{field} must be 1 to {limit} characters without control characters"
        )));
    }
    Ok(text)
}

fn display_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    bounded_text(deserializer, "display_name", DISPLAY_NAME_CHARS)
}

fn summary<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    bounded_text(deserializer, "summary", SUMMARY_CHARS)
}

fn tags<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let tags = Vec::<String>::deserialize(deserializer)?;
    if tags.len() > TAG_LIMIT || !tags.iter().all(|tag| presentation_text(tag, TAG_CHARS)) {
        return Err(serde::de::Error::custom(format!(
            "tags must be at most {TAG_LIMIT} entries of 1 to {TAG_CHARS} characters without control characters"
        )));
    }
    Ok(tags)
}

/// Prompt inputs that are home-wide. Workspace instructions come from the
/// selected runner, not from native filesystem paths in the document.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedPrompts {
    pub variant: HostedPromptVariant,
}

/// Reviewed family base to use at line construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedPromptVariant {
    Parity,
    Legacy,
}

/// Effective optional tool settings with no MCP transports, credentials,
/// or host-local fetch configuration.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostedToolPolicy {
    pub web_search_max_uses: u8,
    pub web_search_allowed_domains: Vec<String>,
    pub web_search_blocked_domains: Vec<String>,
    pub x_search_allowed_handles: Vec<String>,
}

#[cfg(test)]
mod tests;
