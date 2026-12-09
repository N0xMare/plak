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
