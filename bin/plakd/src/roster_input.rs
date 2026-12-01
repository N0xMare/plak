//! The product's half of one tree epoch: `ProductConfig` -> `RosterInput`.
//!
//!
//! `plakous-recursive-subagents` freezes a `RosterInput` and reads nothing
//! else — not a `ProductConfig`, not a template file, not a rendered card. It
//! is the product that knows what a template file is, how it renders, and
//! which of them the working set names, so resolving one into the other is
//! the product's job and lives here.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use plakous::model::sha256_hex;

use crate::home::paths::PlakPaths;
use crate::product_config::metadata::{ConfigSources, config_sources};
use crate::product_config::{
    AgentTemplate, ProductConfig, no_native_protocol_accounts, template_accounts,
};
use plakous_hosted::agent_tree_protocol::{Delegation, TemplateName};
use plakous_hosted::orchestration::{
    BindHints, EpochBounds, OrchestrationSnapshot, RootBind, RosterBinding, RosterInput,
};
use plakous_hosted::{CliFailure, CliResult};

/// Freezes one template file's contents into the epoch's card.
#[must_use]
pub fn roster_binding_from_template(
    template_name: &str,
    template: &AgentTemplate,
) -> RosterBinding {
    RosterBinding {
        template: template_name.to_owned(),
        account: template.account.clone(),
        tuple_id: template.model.clone(),
        effort: template.effort.clone(),
        // The epoch freezes the neutral selection vocabulary; the
        // product's own enums are its parsing and CLI face.
        composition: template.composition.map(Into::into),
        protocol: template.protocol.map(Into::into),
        processing_tier: template.processing_tier(),
        description: template.description.clone(),
        max_tier: template.max_tier,
        tools: template
            .tools
            .entries()
            .iter()
            .map(ToString::to_string)
            .collect(),
        spawns: template.spawns.clone(),
        may_adopt: template.may_adopt,
        delegation: template.delegation,
        cost_tier: template.cost_tier,
        max_turns: template.max_turns,
        on_mint: template.on_mint.clone(),
        env: template.env.clone(),
        show_model: template.show_model,
        runner: template.runner.clone(),
    }
}

/// The product-side convenience: [`roster_input_from_config`] then
/// `OrchestrationSnapshot::freeze`.
pub fn snapshot_from_config(
    config: &ProductConfig,
    root_account: impl Into<String>,
    root_tuple: impl Into<String>,
    root_effort: Option<String>,
) -> OrchestrationSnapshot {
    OrchestrationSnapshot::freeze(roster_input_from_config(
        config,
        root_account,
        root_tuple,
        root_effort,
    ))
}

/// Resolves a loaded `ProductConfig` into the epoch the tree freezes:
/// the cards of the working set and of every template reachable from it
/// through `spawns` lists, the root bind, the `[orchestration]` bounds as
/// written, and the digest over the rendered templates.
#[must_use]
pub fn roster_input_from_config(
    config: &ProductConfig,
    root_account: impl Into<String>,
    root_tuple: impl Into<String>,
    root_effort: Option<String>,
) -> RosterInput {
    roster_input_with_root(config, root_account, root_tuple, root_effort, None)
}

fn roster_input_with_root(
    config: &ProductConfig,
    root_account: impl Into<String>,
    root_tuple: impl Into<String>,
    root_effort: Option<String>,
    saved_root_template: Option<&str>,
) -> RosterInput {
    let root_account = root_account.into();
    let root_tuple = root_tuple.into();
    let mut templates = BTreeMap::new();
    for name in spawn_closure(config) {
        let Some(template) = config.templates.get(name.as_str()) else {
            continue;
        };
        templates.insert(
            name.clone(),
            roster_binding_from_template(name.as_str(), template),
        );
    }
    // A saved selection keeps its root name even when its frozen binding
    // differs from today's template. Never rewrite that template's card body:
    // it may also be reachable as a child with a different binding.
    let root_template = saved_root_template.map(str::to_owned).or_else(|| {
        config.root_agent.clone().filter(|_| {
            config.root_template().is_some_and(|template| {
                plakous_hosted::binding::account_runs_template(&template.account, &root_account)
                    && template.model == root_tuple
            })
        })
    });
    let tool_sections = reached_tool_sections(
        config,
        templates.keys().map(TemplateName::as_str),
        root_template.as_deref(),
    );
    let templates_digest = templates_digest(
        config,
        templates.keys().map(TemplateName::as_str),
        root_template.as_deref(),
        &tool_sections,
    );
    let bind_hints =
        bind_hints_for_accounts(templates.values().map(|template| template.account.as_str()));
    RosterInput {
        workspace_idle_seconds: config.workspace_idle_seconds,
        workspace_budget_mib: config.workspace_budget_mib,
        child_retention_days: config.child_retention_days,
        child_retention_count: config.child_retention_count,
        root: RootBind {
            delegation: config
                .root_template()
                .map_or_else(Delegation::default, |template| template.delegation),
            template: root_template,
            account: root_account,
            tuple_id: root_tuple,
            effort: root_effort,
        },
        writer_mode: config.occupancy,
        bounds: EpochBounds {
            max_depth: config.max_depth,
            max_children: config.max_children,
            max_nodes: config.max_nodes,
            max_attempts: config.max_attempts,
            max_agents_per_cell: config.max_agents_per_cell,
        },
        require_review_evidence: config.require_review_evidence,
        transient_resumes: config.transient_resumes.min(2) as u8,
        working_set: config.working_set.names().iter().cloned().collect(),
        templates,
        templates_digest,
        bind_hints,
        tool_sections,
    }
}

/// The canonical `[tools.*]` / `[mcp_servers.*]` tables the closure and the
/// root template reach. An unreferenced table is not frozen, so editing it
/// leaves the epoch alone.
fn reached_tool_sections<'a>(
    config: &ProductConfig,
    closure: impl Iterator<Item = &'a str>,
    root_template: Option<&'a str>,
) -> BTreeMap<String, String> {
    let mut reached = BTreeMap::new();
    for name in closure.chain(root_template) {
        if let Some(template) = config.templates.get(name) {
            reached.extend(config.tool_sections.reached(&template.tools));
        }
    }
    reached
}

/// The product's account roster as the two membership sets the tree checks.
/// Frozen into the epoch so the tree spells no account name.
#[must_use]
pub fn product_bind_hints() -> BindHints {
    BindHints::new(
        template_accounts().map(str::to_owned).collect(),
        no_native_protocol_accounts().map(str::to_owned).collect(),
    )
}

fn bind_hints_for_accounts<'a>(accounts: impl Iterator<Item = &'a str>) -> BindHints {
    let mut pinnable: BTreeSet<_> = template_accounts().map(str::to_owned).collect();
    let mut no_native: BTreeSet<_> = no_native_protocol_accounts().map(str::to_owned).collect();
    for account in accounts {
        let Ok(selected) = account.parse::<plakous_hosted::account::AccountRef>() else {
            continue;
        };
        if !selected.is_named() {
            continue;
        }
        if no_native.contains(selected.vertical().as_str()) {
            no_native.insert(selected.to_string());
        }
        pinnable.insert(selected.to_string());
    }
    BindHints::new(pinnable, no_native)
}

/// The working set plus every template reachable from it through `spawns`
/// lists, each once, in discovery order. Cycles end where a name repeats;
/// the depth bounds, not this walk, stop a recursive tree. A working-set
/// name shown again as a profile-box reference is not a second member.
#[must_use]
pub fn spawn_closure(config: &ProductConfig) -> Vec<TemplateName> {
    let mut seen = BTreeSet::new();
    nested_spawns(config.working_set.names(), |name| {
        config
            .templates
            .get(name.as_str())
            .map_or_default(|template| template.spawns.clone())
    })
    .into_iter()
    .filter_map(|(_, name)| seen.insert(name.clone()).then_some(name))
    .collect()
}

/// Depth-first walk from `roots` through each template's `spawns`, each name
/// once, with its depth below the roots. The Agents box indents on it.
///
/// A working-set member named by another card is one reference line at that
/// depth and is not walked again. A card naming itself adds nothing: its menu
/// excludes its own template.
pub(crate) fn nested_spawns(
    roots: &[TemplateName],
    spawns: impl Fn(&TemplateName) -> Vec<TemplateName>,
) -> Vec<(usize, TemplateName)> {
    fn visit(
        name: &TemplateName,
        depth: usize,
        parent_is_self: bool,
        spawns: &dyn Fn(&TemplateName) -> Vec<TemplateName>,
        seen: &mut BTreeSet<TemplateName>,
        roots: &BTreeSet<TemplateName>,
        out: &mut Vec<(usize, TemplateName)>,
    ) {
        if !seen.insert(name.clone()) {
            if depth > 0 && !parent_is_self && roots.contains(name) {
                out.push((depth, name.clone()));
            }
            return;
        }
        out.push((depth, name.clone()));
        for child in spawns(name) {
            visit(
                &child,
                depth + 1,
                child.as_str() == name.as_str(),
                spawns,
                seen,
                roots,
                out,
            );
        }
    }
    let roots_set: BTreeSet<TemplateName> = roots.iter().cloned().collect();
    let mut seen = roots_set.clone();
    let mut out = Vec::new();
    for root in roots {
        out.push((0, root.clone()));
        for child in spawns(root) {
            visit(
                &child,
                1,
                child.as_str() == root.as_str(),
                &spawns,
                &mut seen,
                &roots_set,
                &mut out,
            );
        }
    }
    out
}

/// Digest over the resolved template contents this epoch depends on: every
/// template in the spawn closure plus the root template, in name order.
/// Canonical rendering, so a byte-identical semantic template produces the
/// same digest.
fn templates_digest<'a>(
    config: &ProductConfig,
    closure: impl Iterator<Item = &'a str>,
    root_template: Option<&'a str>,
    tool_sections: &BTreeMap<String, String>,
) -> String {
    let mut names: Vec<&str> = closure.collect();
    if let Some(root) = root_template
        && !names.contains(&root)
    {
        names.push(root);
    }
    names.sort_unstable();
    let mut body = String::new();
    for name in names {
        if let Some(template) = config.templates.get(name) {
            body.push_str(name);
            body.push('\n');
            body.push_str(&crate::product_config::render_template_for_digest(template));
            body.push('\n');
        }
    }
    // The tool tables those templates reach, so editing a referenced
    // `[mcp_servers.*]` entry rolls the digest a successor epoch compares.
    for (key, rendered) in tool_sections {
        body.push_str(key);
        body.push('\n');
        body.push_str(rendered);
        body.push('\n');
    }
    sha256_hex(&[body.as_bytes()])
}

/// C8: that snapshot is authority for the whole epoch, so a file
/// the host cannot read or parse must fail closed rather than silently freeze
/// `default_product()` — an empty roster and default policy — as if that were
/// what the operator configured. An *absent* file is not a failure:
/// `ProductConfig::load` returns the schema defaults for it, so every `Err`
/// here is a genuine read or parse error.
/// The `config.toml` a tree genesis freezes into its `OrchestrationSnapshot`.
///
/// Fails closed: a file the host cannot read or parse must not silently freeze
/// `default_product()` — an empty roster and default policy — as if that were
/// what the operator configured. An *absent* file is not a failure.
pub fn genesis_orchestration_config(paths: Option<&PlakPaths>) -> CliResult<ProductConfig> {
    let Some(paths) = paths else {
        return Ok(ProductConfig::default_product());
    };
    ProductConfig::load(paths).map_err(|error| {
        CliFailure::new(format!(
            "config.toml could not be loaded: {error}; refusing to freeze a tree epoch from defaults"
        ))
    })
}

/// Plak's roster and topology gate: `config.toml` under one product home.
///
/// The product side of `agent::RosterSource`. `None` is a session with no
/// product home: the schema defaults are the honest answer for a roster
/// nothing configured, and the topology gate is closed.
pub(crate) struct ProductRosterSource {
    paths: Option<PlakPaths>,
    compaction: Mutex<CompactionPolicyCache>,
    /// The process's latched credential custody, for the spawn fill's
    /// readiness read.
    custody: crate::gateway::HostCustody,
}

#[derive(Default)]
struct CompactionPolicyCache {
    checked: Option<(ConfigSources, Result<CompactionTriggers, String>)>,
}

struct CompactionTriggers {
    home: Option<u8>,
    templates: BTreeMap<String, u8>,
}

impl CompactionPolicyCache {
    fn read(
        &mut self,
        paths: &PlakPaths,
        template: Option<&str>,
        load: impl FnOnce(&PlakPaths) -> (Result<ProductConfig, String>, bool),
    ) -> Result<Option<u8>, String> {
        let select = |parsed: &Result<CompactionTriggers, String>| {
            parsed
                .as_ref()
                .map(|triggers| {
                    template
                        .and_then(|name| triggers.templates.get(name).copied())
                        .or(triggers.home)
                })
                .map_err(Clone::clone)
        };
        let stamps = config_sources(paths).ok();
        if let Some((prior, parsed)) = &self.checked
            && stamps.as_ref() == Some(prior)
        {
            return select(parsed);
        }
        let (config, cacheable) = load(paths);
        let parsed = config.map(|config| CompactionTriggers {
            home: config.compaction_trigger_percent,
            templates: config
                .templates
                .into_iter()
                .filter_map(|(name, template)| Some((name, template.compaction_trigger_percent?)))
                .collect(),
        });
        let result = select(&parsed);
        self.checked = stamps.filter(|_| cacheable).map(|stamps| (stamps, parsed));
        result
    }
}

impl ProductRosterSource {
    pub(crate) const fn new(
        paths: Option<PlakPaths>,
        custody: crate::gateway::HostCustody,
    ) -> Self {
        Self {
            paths,
            compaction: Mutex::new(CompactionPolicyCache { checked: None }),
            custody,
        }
    }
}

impl plakous_hosted::agent::RosterSource for ProductRosterSource {
    fn roster(
        &self,
        root_account: &str,
        root_tuple: &str,
        root_effort: Option<&str>,
        root_profile: Option<&plakous_hosted::sessions::RootProfile>,
    ) -> CliResult<RosterInput> {
        let mut config = genesis_orchestration_config(self.paths.as_ref())?;
        let saved = root_profile.map(|profile| crate::profiles::SessionSelection {
            root: profile.root_template.clone(),
            working_set: profile.working_set.clone(),
        });
        if let Some(selection) = saved.as_ref() {
            config =
                crate::profiles::selection_config(&config, selection).map_err(CliFailure::new)?;
        }
        Ok(roster_input_with_root(
            &config,
            root_account,
            root_tuple,
            root_effort.map(str::to_owned),
            saved
                .as_ref()
                .and_then(|selection| selection.root.as_deref()),
        ))
    }

    fn account_name(&self, provider: plakous::subscriptions::NativeProvider) -> &'static str {
        crate::oauth_ui::account_cli_name(provider)
    }

    fn fill_spawn_account(&self, kind: &str) -> Option<plakous_hosted::agent::SpawnAccountRead> {
        let paths = self.paths.clone()?;
        let custody = self.custody.clone();
        let kind = kind.to_owned();
        Some(Box::new(move || {
            let catalog = crate::account_choice::ready_catalog(&paths, &custody).ok()?;
            crate::account_choice::automatic(&kind, &catalog)
        }))
    }

    fn compaction_trigger_percent(&self, template: Option<&str>) -> CliResult<Option<u8>> {
        self.paths.as_ref().map_or(Ok(None), |paths| {
            self.compaction
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .read(paths, template, ProductConfig::load_with_cacheability)
                .map_err(CliFailure::new)
        })
    }

    fn topology_admitted(&self) -> CliResult<bool> {
        self.paths.as_ref().map_or(Ok(false), |paths| {
            crate::product_config::SessionPolicy::load(paths)
                .map(|policy| policy.topology_enabled)
                .map_err(CliFailure::new)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
