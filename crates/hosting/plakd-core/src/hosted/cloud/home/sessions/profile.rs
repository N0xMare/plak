use std::collections::{BTreeMap, BTreeSet};

use plakd_wire_types::HostedSettings;
use plakd_wire_types::topology::TemplateName;
use plakous::model::{ProcessingTierDisposition, ProviderServiceTierId};

use super::NewSession;
use crate::hosted::account::AccountRef;
use crate::hosted::binding::CompositionSelection;
use crate::hosted::line_settings::{HostedSettingsError, resolve_profile};
use crate::orchestration::epoch::{
    BindHints, OrchestrationSnapshot, RootBind, RosterBinding, RosterInput,
};

/// The native config parser already resolved the template/profile inputs.
/// Freeze only the root and reachable templates, using the core epoch codec.
/// The request's inline root template, root account and model, and
/// per-kind accounts replace the profile's before the epoch is frozen, so
/// the digest covers exactly what the session binds.
pub(super) fn freeze_profile(
    settings: &HostedSettings,
    request: &NewSession,
    runner: &str,
) -> Result<(OrchestrationSnapshot, CompositionSelection), HostedSettingsError> {
    let resolved = resolve_profile(settings, request.profile.as_deref())?;
    let (name, root, profile_composition) = if let Some(name) = request.template.as_deref() {
        TemplateName::parse(name)?;
        let root = settings
            .templates
            .get(name)
            .ok_or_else(|| HostedSettingsError::UnknownTemplate(name.to_owned()))?;
        (name, root, None)
    } else {
        let (name, root) = resolved
            .root
            .ok_or_else(|| "hosted profile requires a root template".to_owned())?;
        (name, root, resolved.root_composition)
    };
    if root
        .runner
        .as_deref()
        .is_some_and(|configured| configured != runner)
    {
        return Err("selected runner differs from the root template"
            .to_owned()
            .into());
    }
    let accounts = account_choices(request)?;
    let choose = |account: &str| {
        account
            .parse::<AccountRef>()
            .ok()
            .and_then(|parsed| accounts.get(parsed.vertical().as_str()).cloned())
            .unwrap_or_else(|| account.to_owned())
    };
    let root_account = match &request.model {
        // A hosted line binds its template's model; only the account is free.
        Some(model) if model.model != root.model => {
            return Err(HostedSettingsError::Unsupported {
                feature: format!(
                    "root model `{}` on template `{name}`, which binds `{}`",
                    model.model, root.model
                ),
            });
        }
        // A line binds only an account of its template's kind.
        Some(model) => {
            let account = parse(&model.account)?;
            if account.vertical() != parse(&root.account)?.vertical() {
                return Err(format!(
                    "account `{}` is not of template `{name}`'s kind",
                    model.account
                )
                .into());
            }
            account.as_str().to_owned()
        }
        None => choose(&root.account),
    };
    let mut input = RosterInput::unpinned(&root.model);
    // Admitted settings hold every bound in range; freeze clamps the tree
    // bounds to their ceilings again.
    let orchestration = &settings.orchestration;
    let bound = |value: u32| u16::try_from(value).unwrap_or(u16::MAX);
    input.bounds.max_depth = bound(orchestration.max_depth);
    input.bounds.max_children = bound(orchestration.max_children);
    input.bounds.max_nodes = bound(orchestration.max_nodes);
    input.workspace_idle_seconds = bound(orchestration.workspace_idle_seconds);
    input.workspace_budget_mib = bound(orchestration.workspace_budget_mib);
    input.root = RootBind {
        template: Some(name.to_owned()),
        account: root_account.clone(),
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
                account: choose(&template.account),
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
                requires_native_mint: template.requires_native_mint,
            },
        );
    }
    input.bind_hints = BindHints::new(
        input
            .templates
            .values()
            .map(|card| card.account.clone())
            .chain([root_account])
            .collect(),
        BTreeSet::new(),
    );
    let composition = profile_composition.unwrap_or_else(|| root.composition.into());
    Ok((OrchestrationSnapshot::freeze(input), composition))
}

/// The request's account per provider kind, each a canonical reference of
/// that kind, at most one per kind.
fn account_choices(request: &NewSession) -> Result<BTreeMap<String, String>, HostedSettingsError> {
    let mut chosen = BTreeMap::new();
    for choice in &request.accounts {
        let account = parse(&choice.account)?;
        if account.vertical().as_str() != choice.kind {
            return Err(format!(
                "account `{}` is not of kind `{}`",
                choice.account, choice.kind
            )
            .into());
        }
        if chosen
            .insert(choice.kind.clone(), account.as_str().to_owned())
            .is_some()
        {
            return Err(format!("more than one account of kind `{}`", choice.kind).into());
        }
    }
    Ok(chosen)
}

fn parse(account: &str) -> Result<AccountRef, HostedSettingsError> {
    account
        .parse()
        .map_err(|_| HostedSettingsError::InvalidInput(format!("unknown account `{account}`")))
}
