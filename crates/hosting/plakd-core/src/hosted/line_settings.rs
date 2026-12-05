//! Resolve hosted line inputs from the exported settings, without TOML,
//! discovery, local files, or a credential lookup.

use plakd_wire_types::HostedSettings;
use plakd_wire_types::hosted_settings::{HostedPromptVariant, HostedTemplate, HostedToolPolicy};
use plakous::agent::HarnessProfileSpec;
use plakous::model::{ModelId, ReasoningEffort};
use plakous::prompts::{bases::PromptVariant, identity::PromptWorkspace};
use plakous::tools::CompiledSurface;
use plakous_host_protocol::topology::{TemplateName, WorkingSet};

use super::account::{AccountRef, Vertical};
use super::binding::{CompositionSelection, ResolvedProtocol, TargetSelection, WireBinding};
use super::tool_plan::{OptionalTool, TemplateToolSelection};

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

/// Look up the default profile or one exact named profile. Profile aliases
/// and filesystem precedence have already been handled by the native export.
///
/// # Errors
/// Refuses unknown profiles, missing templates and an invalid working set.
pub fn resolve_profile<'a>(
    settings: &'a HostedSettings,
    id: Option<&str>,
) -> Result<ResolvedProfile<'a>, String> {
    let profile = match id {
        None => &settings.default_profile,
        Some(id) => settings
            .profiles
            .get(id)
            .ok_or_else(|| format!("unknown profile `{id}`"))?,
    };
    let template = |name: &str| {
        settings
            .templates
            .get(name)
            .ok_or_else(|| format!("unknown template `{name}`"))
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
            return Err(format!("working-set template `{name}` needs a description"));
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
    /// Optional tools to append to the product core tools, in bind order.
    pub optional_tools: Vec<OptionalTool>,
    /// Resolved options for the optional tool adapters.
    pub tool_policy: &'a HostedToolPolicy,
}

impl LineSettings<'_> {
    /// Compiles the Direct prompt against the line's real tool surface.
    ///
    /// # Errors
    /// Refuses a profile that does not validate.
    pub fn prompt_profile(
        &self,
        subagents: bool,
        surface: &CompiledSurface,
        workspace: PromptWorkspace<'_>,
    ) -> Result<HarnessProfileSpec, String> {
        if let Some(provider) = self.account.vertical().capability().native_provider() {
            super::line_profile::subscription_profile(
                provider,
                &self.model,
                self.effort,
                None,
                subagents,
                CompositionSelection::Direct,
                surface,
                workspace,
                self.prompt_variant,
            )
        } else {
            super::line_profile::api_product_profile(
                &self.account,
                CompositionSelection::Direct,
                self.effort,
                self.protocol,
                self.model.as_str(),
                subagents,
                workspace,
                surface,
                self.prompt_variant,
                &[],
            )
        }
    }
}

/// Bind one template to the selected gateway account and runner reference.
/// The caller verifies runner pairing and supplies the exact model's catalog
/// composition and qualified optional tools from the gateway.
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
    catalog_composition: CompositionSelection,
    available_tools: &[OptionalTool],
) -> Result<LineSettings<'a>, String> {
    if runner.is_empty() || runner == "local" {
        return Err("a hosted line requires a paired runner".to_owned());
    }
    if spawned_child && template.requires_native_mint {
        return Err("this template uses native-only mint configuration".to_owned());
    }
    let kind: AccountRef = template
        .account
        .parse()
        .map_err(|_| "unknown template account kind")?;
    let vertical = account.vertical();
    if kind.is_named() || kind.vertical() != vertical {
        return Err("gateway account does not match the template's route".to_owned());
    }
    if vertical == Vertical::OpenAiCompat {
        return Err("openai-compat has no hosted gateway route".to_owned());
    }
    let configured = if spawned_child {
        template.composition.into()
    } else {
        root_composition.unwrap_or_else(|| template.composition.into())
    };
    let composition = if configured == CompositionSelection::FollowCatalog {
        catalog_composition
    } else {
        configured
    };
    if composition != CompositionSelection::Direct {
        return Err(format!(
            "{} composition is unsupported on hosted lines",
            composition.as_str()
        ));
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
    let selection =
        TemplateToolSelection::parse(&template.tools).map_err(|error| error.to_string())?;
    let optional_tools = selection
        .hosted_plan(available_tools)
        .map_err(|tool| format!("{tool} is unsupported on this hosted route"))?;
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
        optional_tools,
        tool_policy: &settings.tools,
    })
}

fn line_target(
    template: &HostedTemplate,
    account: &AccountRef,
) -> Result<(ResolvedProtocol, TargetSelection), String> {
    use super::binding::{OpenRouterRoutingSelection, ProtocolSelection};
    let capability = account.vertical().capability();
    let selection: ProtocolSelection = template.protocol.into();
    let tier = template.processing_tier.as_deref();
    let target = if let Some(provider) = capability.platform_provider() {
        TargetSelection::Platform { provider }
    } else if account.vertical() == Vertical::OpenRouter {
        if tier.is_some() {
            return Err("processing tier is not configurable on this route".to_owned());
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
        TargetSelection::for_native_service_tier(tier).ok_or("unsupported processing tier")?
    };
    if selection != ProtocolSelection::Auto || (tier.is_some() && target.is_api()) {
        return Err("template wire or tier is not configurable on this route".to_owned());
    }
    target
        .validate_account(account)
        .map_err(|error| error.to_string())?;
    Ok((
        capability
            .protocol()
            .ok_or("hosted route has no fixed wire")?,
        target,
    ))
}

#[cfg(test)]
mod tests;
