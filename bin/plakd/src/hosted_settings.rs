//! Native export of a resolved home for the hosted host.

use std::collections::BTreeMap;

use plakd_wire_types::hosted_settings::{
    HostedProfile, HostedPromptVariant, HostedPrompts, HostedSettings, HostedSettingsRevision,
    HostedTemplate, HostedToolPolicy,
};
use plakous::prompts::bases::PromptVariant;

use crate::home::paths::PlakPaths;
use crate::hosted::account::AccountRef;
use crate::product_config::{AgentTemplate, ProductConfig};

/// Export the global home and its exact named profiles without reading
/// credentials, discovering live accounts, or applying project overlays.
///
/// # Errors
/// Returns the native config loader's refusal or an invalid template account.
pub fn export_hosted_settings(paths: &PlakPaths) -> Result<HostedSettings, String> {
    let config = ProductConfig::load_user(paths)?;
    let default_profile = profile(&config);
    let mut templates = config
        .templates
        .iter()
        .map(|(name, template)| Ok((name.clone(), export_template(template)?)))
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    let mut profiles = BTreeMap::new();
    for (_, prepared) in crate::profiles::prepared_catalog(&config, paths.home()) {
        profiles.insert(prepared.id, profile(&prepared.config));
        for (name, template) in &prepared.config.templates {
            if let std::collections::btree_map::Entry::Vacant(entry) = templates.entry(name.clone())
            {
                entry.insert(export_template(template)?);
            }
        }
    }
    let web = config.tool_sections.web_search.unwrap_or_default();
    let x = config.tool_sections.x_search.unwrap_or_default();
    Ok(HostedSettings {
        revision: HostedSettingsRevision,
        default_profile,
        profiles,
        templates,
        prompts: HostedPrompts {
            variant: match PromptVariant::from_env() {
                PromptVariant::Parity => HostedPromptVariant::Parity,
                PromptVariant::Legacy => HostedPromptVariant::Legacy,
            },
        },
        tools: HostedToolPolicy {
            web_search_max_uses: web.max_uses,
            web_search_allowed_domains: web.allowed_domains,
            web_search_blocked_domains: web.blocked_domains,
            x_search_allowed_handles: x.allowed_x_handles,
        },
        principals: config.web_allow,
        subagents: config.subagents,
        max_model_rounds: config.max_model_rounds,
        compaction_enabled: config.compaction_enabled,
        compaction_trigger_percent: config.compaction_trigger_percent,
    })
}

fn profile(config: &ProductConfig) -> HostedProfile {
    HostedProfile {
        root: config.root_agent.clone(),
        working_set: config
            .working_set
            .names()
            .iter()
            .map(ToString::to_string)
            .collect(),
        root_composition: config.root_composition.map(Into::into),
    }
}

fn export_template(template: &AgentTemplate) -> Result<HostedTemplate, String> {
    let account: AccountRef = template
        .account
        .parse()
        .map_err(|_| "invalid template account")?;
    Ok(HostedTemplate {
        account: account.to_string(),
        model: template.model.clone(),
        effort: template.effort.clone(),
        processing_tier: template.extra.clone(),
        composition: template.composition_or_default().into(),
        protocol: template.protocol_or_default().into(),
        description: template.description.clone(),
        max_tier: template.max_tier,
        tools: template
            .tools
            .entries()
            .iter()
            .map(ToString::to_string)
            .collect(),
        spawns: template.spawns.iter().map(ToString::to_string).collect(),
        runner: template.runner.clone(),
        may_adopt: template.may_adopt,
        delegation: template.delegation,
        cost_tier: template.cost_tier,
        max_turns: template.max_turns,
        compaction_trigger_percent: template.compaction_trigger_percent,
        requires_native_mint: template.on_mint.is_some(),
        show_model: template.show_model,
    })
}

#[cfg(test)]
mod tests;
