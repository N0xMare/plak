use std::collections::{BTreeMap, BTreeSet};

use plakd_wire_types::HostedSettings;
use plakous::model::{ProcessingTierDisposition, ProviderServiceTierId};
use plakous_host_protocol::topology::TemplateName;

use crate::hosted::binding::CompositionSelection;
use crate::hosted::line_settings::{HostedSettingsError, resolve_profile};
use crate::orchestration::epoch::{
    BindHints, OrchestrationSnapshot, RootBind, RosterBinding, RosterInput,
};

/// The native config parser already resolved the template/profile inputs.
/// Freeze only the root and reachable templates, using the core epoch codec.
pub(super) fn freeze_profile(
    settings: &HostedSettings,
    profile: Option<&str>,
    runner: &str,
) -> Result<(OrchestrationSnapshot, CompositionSelection), HostedSettingsError> {
    let resolved = resolve_profile(settings, profile)?;
    let (name, root) = resolved
        .root
        .ok_or_else(|| "hosted profile requires a root template".to_owned())?;
    if root
        .runner
        .as_deref()
        .is_some_and(|configured| configured != runner)
    {
        return Err("selected runner differs from the root template"
            .to_owned()
            .into());
    }
    let mut input = RosterInput::unpinned(&root.model);
    input.root = RootBind {
        template: Some(name.to_owned()),
        account: root.account.clone(),
        tuple_id: root.model.clone(),
        effort: root.effort.clone(),
        delegation: root.delegation,
    };
    input.working_set = resolved.working_set.names().iter().cloned().collect();
    let mut pending: Vec<_> = input.working_set.iter().cloned().collect();
    pending.push(TemplateName::parse(name)?);
    while let Some(name) = pending.pop() {
        if input.templates.contains_key(&name) {
            continue;
        }
        let template = settings
            .templates
            .get(name.as_str())
            .ok_or_else(|| HostedSettingsError::UnknownTemplate(name.as_str().to_owned()))?;
        let spawns = template
            .spawns
            .iter()
            .map(|name| TemplateName::parse(name))
            .collect::<Result<Vec<_>, _>>()?;
        pending.extend(spawns.iter().cloned());
        let tier = template
            .processing_tier
            .as_deref()
            .map(ProviderServiceTierId::new)
            .transpose()
            .map_err(|error| error.to_string())?;
        input.templates.insert(
            name.clone(),
            RosterBinding {
                template: name.to_string(),
                account: template.account.clone(),
                tuple_id: template.model.clone(),
                effort: template.effort.clone(),
                composition: Some(template.composition),
                protocol: Some(template.protocol),
                processing_tier: tier.map_or(
                    ProcessingTierDisposition::Standard,
                    ProcessingTierDisposition::ProviderNamed,
                ),
                description: template.description.clone(),
                max_tier: template.max_tier,
                tools: template.tools.clone(),
                spawns,
                may_adopt: template.may_adopt,
                delegation: template.delegation,
                cost_tier: template.cost_tier,
                max_turns: template.max_turns,
                on_mint: None,
                env: BTreeMap::new(),
                show_model: template.show_model,
                runner: template.runner.clone(),
            },
        );
    }
    input.bind_hints = BindHints::new(
        input
            .templates
            .values()
            .map(|card| card.account.clone())
            .collect(),
        BTreeSet::new(),
    );
    let composition = resolved
        .root_composition
        .unwrap_or_else(|| root.composition.into());
    Ok((OrchestrationSnapshot::freeze(input), composition))
}
