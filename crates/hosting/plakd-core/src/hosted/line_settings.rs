//! Resolve hosted line inputs from the exported settings, without TOML,
//! discovery, local files, or a credential lookup.

use crate::hosted::account::VerticalRoute as _;
use plakd_wire_types::HostedSettings;
use plakd_wire_types::hosted_settings::{
    HostedLineTools, HostedOpenAiCompat, HostedPromptVariant, HostedTemplate, HostedToolPolicy,
};
use plakd_wire_types::topology::{TemplateName, WorkingSet};
use plakous::agent::HarnessProfileSpec;
use plakous::model::{ModelId, ProcessingTierDisposition, ProviderServiceTierId, ReasoningEffort};
use plakous::prompts::{bases::PromptVariant, identity::PromptWorkspace};
use plakous::subscriptions::NativeToolMode;
use plakous::tools::CompiledSurface;

use super::account::{AccountRef, Vertical};
use super::binding::{CompositionSelection, ResolvedProtocol, TargetSelection, WireBinding};
use super::tool_plan::{OptionalTool, TemplateToolSelection};

/// A refusal to admit hosted settings or construct a line from them.
#[derive(Debug, Eq, PartialEq)]
pub enum HostedSettingsError {
    /// The exact profile id was not exported.
    UnknownProfile(String),
    /// The referenced template was not exported.
    UnknownTemplate(String),
    /// The selected account is not on the template's route.
    RouteMismatch,
    /// The hosted preview or the exact route cannot serve this feature.
    Unsupported {
        /// Feature or tool refused.
        feature: String,
    },
    /// A malformed value or an inconsistent settings field.
    InvalidInput(String),
}

impl std::fmt::Display for HostedSettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownProfile(id) => write!(f, "unknown profile `{id}`"),
            Self::UnknownTemplate(name) => write!(f, "unknown template `{name}`"),
            Self::RouteMismatch => {
                f.write_str("gateway account does not match the template's route")
            }
            Self::Unsupported { feature } => {
                write!(f, "{feature} is unsupported on this hosted route")
            }
            Self::InvalidInput(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for HostedSettingsError {}

impl From<String> for HostedSettingsError {
    fn from(message: String) -> Self {
        Self::InvalidInput(message)
    }
}

/// Completion tokens an `openai-compat` route reserves and requests when the
/// settings name no `max_output_tokens`.
pub const OPENAI_COMPAT_DEFAULT_OUTPUT_TOKENS: u32 = 4096;

/// The home's compatible Chat endpoint, validated: the exact endpoint the
/// gateway must pin, and the operator-declared bounds every model literal on
/// it is configured with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenAiCompatRoute {
    /// The endpoint, sealed to its one Chat Completions resource.
    pub endpoint: plakous::openai_compat::Endpoint,
    /// Declared context window, in tokens.
    pub context_window: u64,
    /// Completion tokens reserved and requested at most.
    pub max_output_tokens: std::num::NonZeroU32,
    /// Optional wire features of the server.
    pub profile: plakous::openai_compat::ChatProfile,
}

/// Validates the settings' `openai_compat` table.
///
/// # Errors
/// Refuses a base URL that is not HTTPS or HTTP to a loopback or private
/// address literal, a zero output bound, and a context window that leaves no
/// input after the output reservation.
pub fn openai_compat_route(
    compat: &HostedOpenAiCompat,
) -> Result<OpenAiCompatRoute, HostedSettingsError> {
    use HostedSettingsError::InvalidInput;
    let endpoint = plakous::openai_compat::Endpoint::parse(&compat.base_url)
        .map_err(|error| InvalidInput(format!("openai_compat {error}")))?;
    let max_output_tokens = std::num::NonZeroU32::new(
        compat
            .max_output_tokens
            .unwrap_or(OPENAI_COMPAT_DEFAULT_OUTPUT_TOKENS),
    )
    .ok_or_else(|| InvalidInput("openai_compat max_output_tokens must be positive".into()))?;
    if compat.context_window <= u64::from(max_output_tokens.get()) {
        return Err(InvalidInput(format!(
            "openai_compat context_window must exceed max_output_tokens ({max_output_tokens})"
        )));
    }
    Ok(OpenAiCompatRoute {
        endpoint,
        context_window: compat.context_window,
        max_output_tokens,
        profile: plakous::openai_compat::ChatProfile {
            reasoning_field: compat.reasoning_field,
            strict_tool_schemas: compat.strict_tool_schemas,
        },
    })
}

/// The native and hosted home bounds for a web search call.
pub const WEB_SEARCH_MAX_USES: std::ops::RangeInclusive<i64> = 1..=20;
pub(crate) const MAX_MODEL_ROUNDS_CEILING: usize = 1_024;

/// Validate a decoded settings document before publishing it to a home.
///
/// # Errors
/// Refuses invalid tool policy, turn bounds, compaction thresholds or principals.
pub fn admit_hosted_settings(settings: &HostedSettings) -> Result<(), HostedSettingsError> {
    use HostedSettingsError::InvalidInput;

    let tools = &settings.tools;
    if !tools.web_search_allowed_domains.is_empty() && !tools.web_search_blocked_domains.is_empty()
    {
        return Err(InvalidInput(
            "web_search allowed_domains and blocked_domains cannot both be set".into(),
        ));
    }
    if !WEB_SEARCH_MAX_USES.contains(&i64::from(tools.web_search_max_uses)) {
        return Err(InvalidInput("web_search max_uses is out of range".into()));
    }
    if !(1..=MAX_MODEL_ROUNDS_CEILING).contains(&usize::from(settings.max_model_rounds)) {
        return Err(InvalidInput("max_model_rounds is out of range".into()));
    }
    if settings
        .compaction_trigger_percent
        .is_some_and(|percent| !(1..=100).contains(&percent))
    {
        return Err(InvalidInput(
            "compaction trigger_percent must be in 1..=100".into(),
        ));
    }
    if let Some(compat) = &settings.openai_compat {
        openai_compat_route(compat)?;
    }
    settings.orchestration.validate().map_err(InvalidInput)?;
    if let Some(tools) = &settings.line_tools {
        admit_line_tools(settings, tools)?;
    }
    for (name, template) in &settings.templates {
        if let Err(error) = TemplateName::parse(name) {
            return Err(InvalidInput(format!("template `{name}`: {error}")));
        }
        // A template names a provider kind; an unknown kind is refused when
        // a line binds it.
        if template
            .account
            .parse::<AccountRef>()
            .is_ok_and(|account| account.is_named())
        {
            template_kind(template)
                .map_err(|error| InvalidInput(format!("template `{name}`: {error}")))?;
        }
        if template.max_turns == Some(0) {
            return Err(InvalidInput(format!(
                "template `{name}` max_turns must be positive"
            )));
        }
        if template
            .compaction_trigger_percent
            .is_some_and(|percent| !(1..=100).contains(&percent))
        {
            return Err(InvalidInput(format!(
                "template `{name}` compaction trigger_percent must be in 1..=100"
            )));
        }
    }
    for (index, principal) in settings.principals.iter().enumerate() {
        if principal.is_empty()
            || principal.len() > 256
            || !principal.bytes().all(|byte| byte.is_ascii_graphic())
            || settings.principals[..index].contains(principal)
        {
            return Err(InvalidInput(format!(
                "invalid or duplicate principal at index {index}"
            )));
        }
    }
    Ok(())
}

/// Header names a `line_tools` server may not set literally: a credential
/// is named by `bearer_secret` and stays in the deployment.
const CREDENTIAL_HEADERS: [&str; 2] = ["authorization", "proxy-authorization"];

/// Header names the MCP transport owns, which a `line_tools` server may not
/// set either.
const TRANSPORT_HEADERS: [&str; 6] = [
    "accept",
    "content-length",
    "content-type",
    "host",
    "mcp-session-id",
    "mcp-protocol-version",
];

/// The hosted deployment's own bindings, secrets and variables. A
/// `line_tools` server's `binding` or `bearer_secret` may not name one: a
/// bearer secret is sent to the server, and a binding is called with the
/// server's requests.
pub const DEPLOYMENT_NAMES: [&str; 24] = [
    "ACCESS_ADMIN_AUD",
    "ACCESS_ADMIN_CLIENT_ID",
    "ACCESS_BROWSER_AUD",
    "ACCESS_BROWSER_SERVICE_CLIENT_ID",
    "ACCESS_ISSUER",
    "ASSETS",
    "CODE_MODE_HEAP_MIB",
    "GATEWAY",
    "GATEWAY_KEY",
    "HOME",
    "HOME_ID",
    "HOME_TEST_HOOKS",
    "LINE",
    "LINE_TEST_HOOKS",
    "LINE_TOOLS",
    "LOCAL_ADMIN_TOKEN",
    "LOCAL_BROWSER_TOKEN",
    "LOCAL_PRINCIPAL",
    "PLAK_LOCAL_MODE",
    "RUNNERS",
    "RUNNER_EDGE_KEY",
    "RUNNER_LINK",
    "TREE",
    "WEB_ORIGIN",
];

/// Refuses an MCP server URL other than an absolute `https://` URL with a
/// host and no credentials, fragment, whitespace or control characters.
fn admit_mcp_url(id: &str, url: &str) -> Result<(), HostedSettingsError> {
    let invalid = |reason: &str| {
        HostedSettingsError::InvalidInput(format!("line_tools mcp server `{id}` url {reason}"))
    };
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| invalid("must be https://"))?;
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(invalid("is not a valid URL"));
    }
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err(invalid("cannot carry credentials"));
    }
    if url.contains('#') {
        return Err(invalid("cannot carry a fragment"));
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, "")) => (host, None),
            Some((host, tail)) => (host, Some(tail.strip_prefix(':').unwrap_or(""))),
            None => ("", None),
        },
        None => authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port))),
    };
    if host.is_empty() || port.is_some_and(|port| port.parse::<u16>().is_err()) {
        return Err(invalid("is not a valid URL"));
    }
    Ok(())
}

/// The settings' line tools name only settings templates and configured
/// servers, reach each server over HTTPS, and carry no credential value or
/// deployment name.
fn admit_line_tools(
    settings: &HostedSettings,
    tools: &HostedLineTools,
) -> Result<(), HostedSettingsError> {
    use HostedSettingsError::InvalidInput;
    if tools
        .external_agent_default_mode
        .as_deref()
        .is_some_and(|mode| mode.trim().is_empty())
    {
        return Err(InvalidInput(
            "line_tools external_agent_default_mode must not be empty".into(),
        ));
    }
    for (name, enabled) in &tools.templates {
        if !settings.templates.contains_key(name) {
            return Err(InvalidInput(format!(
                "line_tools template `{name}` is not a settings template"
            )));
        }
        if let Some(server) = enabled
            .mcp
            .iter()
            .find(|server| !tools.mcp.contains_key(*server))
        {
            return Err(InvalidInput(format!(
                "line_tools template `{name}` names unconfigured mcp server `{server}`"
            )));
        }
    }
    for (id, server) in &tools.mcp {
        plakous::tools::McpServerName::new(id)
            .map_err(|_| InvalidInput(format!("line_tools mcp server id `{id}` is invalid")))?;
        admit_mcp_url(id, &server.url)?;
        if server.bearer_secret.as_deref().is_some_and(str::is_empty) {
            return Err(InvalidInput(format!(
                "line_tools mcp server `{id}` bearer_secret must name a secret"
            )));
        }
        if let Some(reserved) = [
            Some(server.binding.as_str()),
            server.bearer_secret.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|named| DEPLOYMENT_NAMES.contains(named))
        {
            return Err(InvalidInput(format!(
                "line_tools mcp server `{id}` names the deployment's own `{reserved}`"
            )));
        }
        let named = |header: &String, names: &[&str]| {
            names.iter().any(|name| header.eq_ignore_ascii_case(name))
        };
        if let Some(header) = server
            .headers
            .keys()
            .find(|header| named(header, &CREDENTIAL_HEADERS))
        {
            return Err(InvalidInput(format!(
                "line_tools mcp server `{id}` header `{header}` carries a credential; \
                 name its secret with bearer_secret"
            )));
        }
        if let Some(header) = server
            .headers
            .keys()
            .find(|header| named(header, &TRANSPORT_HEADERS))
        {
            return Err(InvalidInput(format!(
                "line_tools mcp server `{id}` header `{header}` is set by the transport"
            )));
        }
    }
    Ok(())
}

/// Resolved references for a profile's root and ordered spawn menu.
#[derive(Debug)]
pub struct ResolvedProfile<'a> {
    /// Root template name and definition, if configured.
    pub root: Option<(&'a str, &'a HostedTemplate)>,
    /// Working-set template names in operator order.
    pub working_set: WorkingSet,
    /// Override that applies only to the root.
    pub root_composition: Option<CompositionSelection>,
}

/// The named profile the default profile is: the first, by name, with the
/// default's root, working set and root composition. `None` when the default
/// is no named profile. Presentation fields do not decide it.
#[must_use]
pub fn default_profile_name(settings: &HostedSettings) -> Option<&str> {
    let default = &settings.default_profile;
    settings
        .profiles
        .iter()
        .find(|(_, profile)| {
            profile.root == default.root
                && profile.working_set == default.working_set
                && profile.root_composition == default.root_composition
        })
        .map(|(name, _)| name.as_str())
}

/// Look up the default profile or one exact named profile. Profile aliases
/// and filesystem precedence have already been handled by the native export.
///
/// # Errors
/// Refuses unknown profiles, missing templates and an invalid working set.
pub fn resolve_profile<'a>(
    settings: &'a HostedSettings,
    id: Option<&str>,
) -> Result<ResolvedProfile<'a>, HostedSettingsError> {
    let profile = match id {
        None => &settings.default_profile,
        Some(id) => settings
            .profiles
            .get(id)
            .ok_or_else(|| HostedSettingsError::UnknownProfile(id.to_owned()))?,
    };
    let template = |name: &str| {
        settings
            .templates
            .get(name)
            .ok_or_else(|| HostedSettingsError::UnknownTemplate(name.to_owned()))
    };
    let root = profile
        .root
        .as_deref()
        .map(|name| {
            TemplateName::parse(name)?;
            template(name).map(|root| (name, root))
        })
        .transpose()?;
    let working_set = WorkingSet::parse(&profile.working_set)?;
    for name in working_set.names() {
        if template(name.as_str())?.description.trim().is_empty() {
            return Err(HostedSettingsError::InvalidInput(format!(
                "working-set template `{name}` needs a description"
            )));
        }
    }
    Ok(ResolvedProfile {
        root,
        working_set,
        root_composition: profile.root_composition.map(Into::into),
    })
}

/// Validated inputs to the shared prompt and tool builders. Account evidence
/// and model admission come from the gateway, not this snapshot.
#[derive(Debug)]
pub struct LineSettings<'a> {
    /// Exact gateway account. No default or alternate account is looked up.
    pub account: AccountRef,
    /// Exact model literal.
    pub model: ModelId,
    /// Explicit effort, including explicit `none`, or omission.
    pub effort: Option<ReasoningEffort>,
    /// Model's exact wire family.
    pub protocol: ResolvedProtocol,
    /// Portable target, including the wire binding or exact native tier.
    pub target: TargetSelection,
    /// Base prompt variant selected at export.
    pub prompt_variant: PromptVariant,
    /// The resolved composition: `direct`, `js-ptc`, `py-ptc` or
    /// `native-ptc`.
    pub composition: CompositionSelection,
    /// Optional tools to append to the product core tools, in bind order.
    pub optional_tools: Vec<OptionalTool>,
    /// Resolved options for the optional tool adapters.
    pub tool_policy: &'a HostedToolPolicy,
    /// The home's compatible Chat endpoint, on an `openai-compat` line only.
    pub openai_compat: Option<OpenAiCompatRoute>,
    /// Scheduled compaction trigger, as a percent of the context window: the
    /// template's override, else the home's. `None` keeps the route default.
    pub compaction_trigger_percent: Option<u8>,
    /// `[api] full_window`: a direct API line binds its model's full input
    /// window rather than its working window.
    pub full_window: bool,
}

impl LineSettings<'_> {
    /// The processing tier the line requests: the exact named Codex tier the
    /// template selected, else Standard.
    ///
    /// # Errors
    /// Refuses a tier id the model layer does not accept.
    pub fn processing_tier(&self) -> Result<ProcessingTierDisposition, HostedSettingsError> {
        let tier = match self.target {
            TargetSelection::NativePriority => "priority",
            TargetSelection::NativeUltrafast => "ultrafast",
            TargetSelection::Native
            | TargetSelection::OpenRouter { .. }
            | TargetSelection::Platform { .. } => return Ok(ProcessingTierDisposition::Standard),
        };
        ProviderServiceTierId::new(tier)
            .map(ProcessingTierDisposition::ProviderNamed)
            .map_err(|_| HostedSettingsError::InvalidInput("invalid processing tier".into()))
    }

    /// Compiles the line's prompt for its composition against `surface`:
    /// the line's own tools, or under a cell composition its cells' nested
    /// tools, which Codex Code Mode's base also lists by name.
    ///
    /// # Errors
    /// Refuses a profile that does not validate.
    pub fn prompt_profile(
        &self,
        subagents: bool,
        surface: &CompiledSurface,
        workspace: PromptWorkspace<'_>,
    ) -> Result<HarnessProfileSpec, HostedSettingsError> {
        let names = surface
            .exposed_names()
            .iter()
            .map(plakous::model::ToolName::as_str)
            .collect::<Vec<_>>();
        let nested =
            (self.composition == CompositionSelection::NativePtc).then_some(names.as_slice());
        let profile = if let Some(provider) = self.account.vertical().capability().native_provider()
        {
            super::line_profile::subscription_profile(
                provider,
                &self.model,
                self.effort,
                nested,
                subagents,
                self.composition,
                surface,
                workspace,
                self.prompt_variant,
            )
        } else {
            super::line_profile::api_product_profile(
                &self.account,
                self.composition,
                self.effort,
                self.protocol,
                self.model.as_str(),
                subagents,
                workspace,
                surface,
                self.prompt_variant,
                nested.unwrap_or_default(),
            )
        };
        profile.map_err(HostedSettingsError::InvalidInput)
    }
}

/// The OpenAI API models enrolled as Codex `CodeModeOnly`: the reviewed
/// API models, each `code_mode_only` in the Codex `rust-v0.177.3` reference
/// catalog. An API key reads no authenticated catalog, so this table is the
/// row's tool mode.
pub const OPENAI_API_CODE_MODE_ONLY: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6-luna",
    "gpt-6-sol",
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
];

/// The refusal of `native-ptc` on a row not enrolled for Codex Code Mode.
pub const NATIVE_PTC_REFUSAL: &str = "native-ptc composition on a model whose row is not \
     Codex CodeModeOnly; use direct, js-ptc or py-ptc";

/// The tool mode of `model`'s row on a route that reads no authenticated
/// catalog: the OpenAI API table's, else Direct. A Codex row's mode comes
/// from its live catalog.
#[must_use]
pub fn api_row_mode(vertical: Vertical, model: &str) -> NativeToolMode {
    if vertical == Vertical::OpenAi && OPENAI_API_CODE_MODE_ONLY.contains(&model) {
        NativeToolMode::CodeModeOnly
    } else {
        NativeToolMode::Direct
    }
}

/// What a line's `plakous-default` composition follows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Followed {
    /// The exact model row's tool mode, read when the line is first built.
    Row(NativeToolMode),
    /// The composition the line recorded when it was first built.
    Pinned(CompositionSelection),
}

/// What `plakous-default` follows, and whether the line enables
/// `code_mode`, which keeps it Direct.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogFollow {
    /// The row or the recorded composition.
    pub followed: Followed,
    /// The line also enables `code_mode`, whose `code_js` and `code_py` a
    /// cell does not nest. Every other line tool, the external agent tools
    /// among them, a cell calls.
    pub code_mode: bool,
}

/// Bind one template to the selected gateway account and runner reference.
/// The caller verifies runner pairing and supplies what `plakous-default`
/// follows; the route's qualification decides the optional tools.
///
/// `plakous-default` binds Codex Code Mode (`native-ptc`) on a
/// `CodeModeOnly` row unless the line enables `code_mode` or selects
/// `image_gen`, which a cell cannot call, and Direct otherwise. `native-ptc` named explicitly needs that row.
///
/// # Errors
/// Refuses a wrong route, unsupported composition or tool, missing runner,
/// invalid saved input, or native mint configuration on a child.
pub fn resolve_line<'a>(
    settings: &'a HostedSettings,
    template: &HostedTemplate,
    account: AccountRef,
    runner: &str,
    root_composition: Option<CompositionSelection>,
    spawned_child: bool,
    follow: CatalogFollow,
) -> Result<LineSettings<'a>, HostedSettingsError> {
    use HostedSettingsError::{InvalidInput, RouteMismatch, Unsupported};
    if runner.is_empty() || runner == "local" {
        return Err(InvalidInput(
            "a hosted line requires a paired runner".into(),
        ));
    }
    if spawned_child && template.requires_native_mint {
        return Err(Unsupported {
            feature: "native mint configuration".into(),
        });
    }
    // The template names a provider kind; the binding holds the session's
    // exact account of that kind, bare or named (`<kind>/<name>`).
    let kind = template_kind(template)?;
    let vertical = account.vertical();
    if kind != vertical {
        return Err(RouteMismatch);
    }
    let configured = if spawned_child {
        template.composition.into()
    } else {
        root_composition.unwrap_or_else(|| template.composition.into())
    };
    // An operator-configured endpoint has no catalog: its template binds a
    // model literal without an effort, and `plakous-default` binds direct.
    let openai_compat = if vertical == Vertical::OpenAiCompat {
        let compat = settings.openai_compat.as_ref().ok_or_else(|| Unsupported {
            feature: "openai-compat without a configured openai_compat endpoint".into(),
        })?;
        if template.model.trim().is_empty() {
            return Err(InvalidInput(
                "an openai-compat template requires a model".into(),
            ));
        }
        if template.effort.is_some() {
            return Err(InvalidInput(
                "an openai-compat template does not accept an effort".into(),
            ));
        }
        if !matches!(
            configured,
            CompositionSelection::Direct | CompositionSelection::FollowCatalog
        ) {
            return Err(InvalidInput(
                "an openai-compat template accepts only direct or plakous-default composition"
                    .into(),
            ));
        }
        Some(openai_compat_route(compat)?)
    } else {
        None
    };
    let selection =
        TemplateToolSelection::parse(&template.tools).map_err(|error| error.to_string())?;
    let optional_tools = selection
        .hosted_plan(vertical)
        .map_err(|tool| Unsupported {
            feature: tool.to_string(),
        })?;
    let cells_serve = !follow.code_mode && !optional_tools.contains(&OptionalTool::ImageGen);
    let composition = match (configured, follow.followed) {
        (CompositionSelection::FollowCatalog, _) if openai_compat.is_some() => {
            CompositionSelection::Direct
        }
        (CompositionSelection::FollowCatalog, Followed::Pinned(pinned)) => pinned,
        (CompositionSelection::FollowCatalog, Followed::Row(NativeToolMode::CodeModeOnly))
            if cells_serve =>
        {
            CompositionSelection::NativePtc
        }
        (CompositionSelection::FollowCatalog, Followed::Row(_)) => CompositionSelection::Direct,
        (CompositionSelection::NativePtc, Followed::Row(mode))
            if mode != NativeToolMode::CodeModeOnly =>
        {
            return Err(Unsupported {
                feature: NATIVE_PTC_REFUSAL.to_owned(),
            });
        }
        (configured, _) => configured,
    };
    // The harness PTC compositions run on every vertical, and Codex Code
    // Mode on a CodeModeOnly row. The typed Python SDK is not hosted.
    if !matches!(
        composition,
        CompositionSelection::Direct
            | CompositionSelection::JsPtc
            | CompositionSelection::PyPtc
            | CompositionSelection::NativePtc
    ) {
        return Err(Unsupported {
            feature: format!("{} composition", composition.as_str()),
        });
    }
    let (protocol, target) = line_target(template, &account)?;
    let model = ModelId::new(&template.model).map_err(|error| error.to_string())?;
    let effort = template
        .effort
        .as_deref()
        .map(|value| {
            super::effort::reasoning_effort(value)
                .ok_or_else(|| "unsupported template effort".to_owned())
        })
        .transpose()?;
    if optional_tools.contains(&OptionalTool::WebSearch)
        && let Some((option, _)) = super::tool_plan::unsupported_web_search_option(
            vertical,
            &settings.tools.web_search_blocked_domains,
            settings.tools.web_search_max_uses,
        )
    {
        return Err(Unsupported {
            feature: format!("web_search {option}"),
        });
    }
    Ok(LineSettings {
        account,
        model,
        effort,
        protocol,
        target,
        prompt_variant: match settings.prompts.variant {
            HostedPromptVariant::Parity => PromptVariant::Parity,
            HostedPromptVariant::Legacy => PromptVariant::Legacy,
        },
        composition,
        optional_tools,
        tool_policy: &settings.tools,
        openai_compat,
        compaction_trigger_percent: template
            .compaction_trigger_percent
            .or(settings.compaction_trigger_percent),
        full_window: settings.api.full_window,
    })
}

/// The provider kind a template runs on. A template names a kind, never a
/// named account: the session binds its own account of that kind.
fn template_kind(template: &HostedTemplate) -> Result<Vertical, HostedSettingsError> {
    let kind: AccountRef = template.account.parse().map_err(|_| {
        HostedSettingsError::InvalidInput(format!(
            "unknown template account kind `{}`",
            template.account
        ))
    })?;
    if kind.is_named() {
        return Err(HostedSettingsError::InvalidInput(format!(
            "template account `{}` names an account; name its provider kind `{}`",
            template.account,
            kind.vertical().as_str()
        )));
    }
    Ok(kind.vertical())
}

fn line_target(
    template: &HostedTemplate,
    account: &AccountRef,
) -> Result<(ResolvedProtocol, TargetSelection), HostedSettingsError> {
    use super::binding::{OpenRouterRoutingSelection, ProtocolSelection};
    use HostedSettingsError::InvalidInput;
    let capability = account.vertical().capability();
    let selection: ProtocolSelection = template.protocol.into();
    let tier = template.processing_tier.as_deref();
    let target = if let Some(provider) = capability.platform_provider() {
        TargetSelection::Platform { provider }
    } else if account.vertical() == Vertical::OpenRouter {
        if tier.is_some() {
            return Err(InvalidInput(
                "processing tier is not configurable on this route".into(),
            ));
        }
        let wire = WireBinding::resolve(selection);
        return Ok((
            wire.resolved,
            TargetSelection::OpenRouter {
                wire,
                routing: OpenRouterRoutingSelection::GatewayManaged,
            },
        ));
    } else {
        TargetSelection::for_native_service_tier(tier)
            .ok_or_else(|| InvalidInput("unsupported processing tier".into()))?
    };
    if selection != ProtocolSelection::Auto || (tier.is_some() && target.is_api()) {
        return Err(InvalidInput(
            "template wire or tier is not configurable on this route".into(),
        ));
    }
    target
        .validate_account(account)
        .map_err(|_| HostedSettingsError::RouteMismatch)?;
    Ok((
        capability
            .protocol()
            .ok_or_else(|| InvalidInput("hosted route has no fixed wire".into()))?,
        target,
    ))
}

#[cfg(test)]
mod tests;
