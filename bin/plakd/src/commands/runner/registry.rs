//! Home-scoped pairing pins and shared runner placement preparation.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::hosted::error::{CliFailure, CliResult};
use plakous::runner::{
    ConfiguredRunner, MachineOverlapGuard, PlacementFailure, RunnerPin, WorkspaceCatalog,
};

use crate::shell::services::Services;

#[derive(Clone)]
pub(crate) struct Remote {
    pub(crate) id: String,
    /// The configured name, which `[runners.<name>]` keys.
    pub(crate) name: String,
    pub(crate) config: crate::product_config::RunnerConfig,
    pub(crate) pin: super::PairedRunner,
}

pub(crate) struct Prepared {
    pub(crate) services: Services,
    pub(crate) local: Arc<WorkspaceCatalog>,
}

fn configured_runners(paths: &crate::home::paths::PlakPaths) -> CliResult<Vec<ConfiguredRunner>> {
    let config = crate::product_config::ProductConfig::load_user(paths).map_err(CliFailure::new)?;
    let mut aliases = BTreeMap::<String, Vec<String>>::new();
    aliases.insert("local".into(), vec!["local".into()]);
    for name in config.runners.keys() {
        let id =
            read_pin(paths, name).map_or_else(|| format!("unpaired-{name}"), |pin| pin.runner_id);
        aliases.entry(id).or_default().push(name.clone());
    }
    Ok(aliases
        .into_iter()
        .map(|(runner_id, names)| ConfiguredRunner { runner_id, names })
        .collect())
}

pub(crate) fn read_pin(
    paths: &crate::home::paths::PlakPaths,
    name: &str,
) -> Option<super::PairedRunner> {
    let path = paths.home().join("runners").join(name).join("runner.json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<super::PairedRunner>(&bytes).ok())
        .filter(|pin| !pin.machine_id.is_empty() && !pin.runner_id.is_empty())
}

/// A missing or unreadable pairing pin cannot prove a configured runner was removed.
pub(crate) fn configured_id(paths: &crate::home::paths::PlakPaths, id: &str) -> CliResult<bool> {
    if id == "local" {
        return Ok(true);
    }
    let config = crate::product_config::ProductConfig::load(paths).map_err(CliFailure::new)?;
    for name in config.runners.keys() {
        let pin =
            read_pin(paths, name).ok_or_else(|| CliFailure::new("runner pairing unavailable"))?;
        if pin.runner_id == id {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn remote(services: &Services, id: &str) -> Result<Remote, PlacementFailure> {
    let remote = paired_remote(
        services
            .paths()
            .map_err(|_| PlacementFailure::RunnerNotPaired)?,
        id,
    )?;
    services.runner_overlap().admit_pin(RunnerPin {
        runner_id: id.into(),
        machine_id: remote.pin.machine_id.clone(),
        roots: remote.pin.roots.clone(),
    })?;
    Ok(remote)
}

/// Configuration/pin lookup only: no occupancy admission, pin repair or store open.
pub(crate) fn paired_remote(
    paths: &crate::home::paths::PlakPaths,
    id: &str,
) -> Result<Remote, PlacementFailure> {
    let config = crate::product_config::ProductConfig::load(paths)
        .map_err(|_| PlacementFailure::RunnerNotPaired)?;
    for (name, config) in config.runners {
        if let Some(pin) = read_pin(paths, &name)
            && pin.runner_id == id
        {
            return Ok(Remote {
                id: id.into(),
                name,
                config,
                pin,
            });
        }
    }
    if id.starts_with("unpaired-") {
        Err(PlacementFailure::RunnerNotPaired)
    } else {
        Err(PlacementFailure::RunnerNotConfigured {
            saved_id: id.into(),
        })
    }
}

pub(crate) async fn dial(
    services: &Services,
    remote: &Remote,
) -> Result<super::dial::Dialed, PlacementFailure> {
    super::dial::dial_placed(
        services
            .paths()
            .map_err(|_| PlacementFailure::RunnerNotPaired)?,
        &remote.id,
        super::dial::Target::paired(remote),
        false,
    )
    .await
}

/// The shared lock covers the durable snapshot read and admission commit,
/// including standalone pairing while the host admits a local workspace.
pub(crate) fn overlap_guard(
    paths: &crate::home::paths::PlakPaths,
) -> CliResult<MachineOverlapGuard> {
    let directory = paths.home().join("runners");
    super::private_directory(&directory)?;
    let saved = paths.clone();
    Ok(
        MachineOverlapGuard::new(plakous::runner::machine_id().ok(), []).with_admission_store(
            directory.join("admission.lock"),
            move || {
                admission_snapshot(&saved).map_err(|_| PlacementFailure::RunnerUnreachable {
                    phase: plakous::runner::ProbePhase::Reconcile,
                    timed_out: false,
                })
            },
        ),
    )
}

fn admission_snapshot(
    paths: &crate::home::paths::PlakPaths,
) -> CliResult<plakous::runner::AdmissionSnapshot> {
    let product = crate::store::ProductStore::open(paths)
        .map_err(|error| CliFailure::new(error.to_string()))?;
    let mut local = BTreeSet::new();
    for row in product.runner_placement_rows().map_err(CliFailure::new)? {
        if row.runner_id == "local" {
            local.insert(row.workspace);
        }
        if let Some(tree) =
            crate::store::tree::load_tree(paths, &row.tree_id).map_err(CliFailure::new)?
        {
            for workspace in tree.workspaces().values() {
                if tree.node(&workspace.owner_agent_id).is_ok_and(|node| {
                    node.placement
                        .runner_id
                        .as_deref()
                        .is_none_or(|id| id == "local")
                }) {
                    local.insert(workspace.path.clone());
                }
            }
        }
    }
    let config = crate::product_config::ProductConfig::load_user(paths).map_err(CliFailure::new)?;
    let mut pins = BTreeMap::<String, RunnerPin>::new();
    for name in config.runners.keys() {
        let path = paths.home().join("runners").join(name).join("runner.json");
        if let Some(pin) = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<super::PairedRunner>(&bytes).ok())
            .filter(|pin| !pin.machine_id.is_empty() && !pin.runner_id.is_empty())
        {
            let saved = pins
                .entry(pin.runner_id.clone())
                .or_insert_with(|| RunnerPin {
                    runner_id: pin.runner_id.clone(),
                    machine_id: pin.machine_id.clone(),
                    roots: Vec::new(),
                });
            if saved.machine_id != pin.machine_id {
                return Err(CliFailure::new(
                    "runner aliases disagree on machine identity; re-pair the aliases",
                ));
            }
            saved.roots.extend(pin.roots);
            saved.roots.sort();
            saved.roots.dedup();
        }
    }
    Ok(plakous::runner::AdmissionSnapshot {
        local,
        pins: pins.into_values().collect(),
    })
}

/// Restores offline pin evidence before any bind or local workspace admission.
pub(crate) fn prepare(
    services: &Services,
    startup: Option<&std::path::Path>,
) -> CliResult<Prepared> {
    let services = configure(services)?;
    let local = inventory(&services, startup)?;
    Ok(Prepared { services, local })
}

/// The configured runners and the machine-overlap guard: cheap reads of the
/// configuration and pins, before any session or placement admission.
pub(crate) fn configure(services: &Services) -> CliResult<Services> {
    let paths = services.paths()?;
    let services = services.with_runner_overlap(overlap_guard(paths)?);
    for runner in configured_runners(paths)? {
        services.runners().configure(runner);
    }
    let configured_paths = paths.clone();
    services.runners().configured_with(Arc::new(move || {
        configured_runners(&configured_paths).map_err(|_| PlacementFailure::RunnerUnreachable {
            phase: plakous::runner::ProbePhase::Options,
            timed_out: false,
        })
    }));
    Ok(services)
}

/// The persisted placement and process-stop inventory: requires a
/// connection to every runner with recorded stop debt, and returns the local
/// workspace catalog of the recent local placements. It reads every placed
/// tree, so a serving host runs it off its startup critical path, before
/// any runner probe.
pub(crate) fn inventory(
    services: &Services,
    startup: Option<&std::path::Path>,
) -> CliResult<Arc<WorkspaceCatalog>> {
    let paths = services.paths()?;
    let product = crate::store::ProductStore::open(paths)
        .map_err(|error| CliFailure::new(error.to_string()))?;
    let mut recents = Vec::new();
    let mut required = BTreeSet::new();
    for row in product.runner_placement_rows().map_err(CliFailure::new)? {
        if row.recorded_stop {
            required.insert(row.runner_id.clone());
        }
        if row.runner_id == "local" {
            recents.push((row.updated_at, row.workspace));
        }
        if let Some(tree) =
            crate::store::tree::load_tree(paths, &row.tree_id).map_err(CliFailure::new)?
        {
            for (locator, _) in tree.recorded_process_stops() {
                if let Some(node) = tree
                    .nodes()
                    .values()
                    .find(|node| node.session_locator.as_deref() == Some(locator.as_str()))
                {
                    required.insert(
                        node.placement
                            .runner_id
                            .as_deref()
                            .unwrap_or("local")
                            .to_owned(),
                    );
                }
            }
        }
    }
    recents.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    let mut seen = BTreeSet::new();
    let recents = recents
        .into_iter()
        .filter_map(|(_, path)| seen.insert(path.clone()).then_some(path))
        .collect::<Vec<_>>();
    let local = WorkspaceCatalog::local(startup, &recents, paths.home()).map_err(|_| {
        CliFailure::new("the product home is unavailable for local workspace discovery")
    })?;
    let omitted = recents
        .iter()
        .filter(|path| {
            path.to_str()
                .is_none_or(|path| local.validate(path, true).is_err())
        })
        .count();
    if omitted != 0 {
        tracing::warn!(target: "plak.runner", omitted, "inadmissible recent workspaces omitted from local catalog");
    }
    for id in required {
        services.runners().require_connection(&id, true);
    }
    Ok(Arc::new(local))
}

/// Reconfirm identity and roots before publishing a bound connection. An
/// older pin cannot acquire authority just because its endpoint answers.
pub(crate) fn confirm(
    services: &Services,
    remote: &Remote,
    hello: &plakous::runner::protocol::Hello,
    options: &plakous::runner::WorkspaceOptions,
) -> Result<(), PlacementFailure> {
    if hello.runner_id != remote.id {
        return Err(PlacementFailure::RunnerIdentityMismatch {
            expected: remote.id.clone(),
            actual: hello.runner_id.clone(),
        });
    }
    if hello.machine_id.as_deref() != Some(&remote.pin.machine_id) {
        return Err(PlacementFailure::RunnerNotPaired);
    }
    let roots = options
        .roots
        .clone()
        .ok_or(PlacementFailure::RunnerNotPaired)?;
    services.runner_overlap().with_pin_admission(
        RunnerPin {
            runner_id: remote.id.clone(),
            machine_id: remote.pin.machine_id.clone(),
            roots: roots.clone(),
        },
        || {
            let paths = services
                .paths()
                .map_err(|_| PlacementFailure::RunnerNotPaired)?;
            let config = crate::product_config::ProductConfig::load(paths)
                .map_err(|_| PlacementFailure::RunnerNotPaired)?;
            for name in config.runners.keys() {
                let Some(mut pin) = read_pin(paths, name).filter(|pin| pin.runner_id == remote.id)
                else {
                    continue;
                };
                if pin.roots == roots {
                    continue;
                }
                pin.roots.clone_from(&roots);
                let path = paths.home().join("runners").join(name).join("runner.json");
                let bytes = serde_json::to_vec_pretty(&pin)
                    .map_err(|_| PlacementFailure::RunnerNotPaired)?;
                super::home::write_private(&path, &bytes)
                    .map_err(|_| PlacementFailure::RunnerNotPaired)?;
            }
            Ok(())
        },
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "isolated alias pin fixtures")]
mod tests {
    use super::*;

    #[test]
    fn confirmation_repairs_every_alias_even_when_the_selected_pin_is_current() {
        use plakous::runner::protocol::VersionTriple;
        use plakous::runner::{RunnerIdentity, RunnerOptions, RunnerService};
        use plakous::tools::{
            ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
        };
        let (temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let roots = ["old", "new", "other"].map(|name| {
            let path = temporary.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        });
        std::fs::write(paths.home().join("config.toml"), "[runners.alpha]\nssh='fixture'\ncommand='/bin/false'\n[runners.beta]\nssh='fixture'\ncommand='/bin/false'\n[runners.gamma]\nssh='fixture'\ncommand='/bin/false'\n").unwrap();
        let machine = "fixture-machine".to_owned();
        for (name, id, root) in [
            ("alpha", "runner", &roots[1]),
            ("beta", "runner", &roots[0]),
            ("gamma", "other", &roots[2]),
        ] {
            let directory = paths.home().join("runners").join(name);
            super::super::private_directory(&directory).unwrap();
            let pin = super::super::PairedRunner {
                runner_id: id.into(),
                source_revision: "review".into(),
                flavor: "test".into(),
                binary_id: None,
                edge: None,
                machine_id: machine.clone(),
                roots: vec![root.to_str().unwrap().into()],
            };
            super::super::home::write_private(
                &directory.join("runner.json"),
                &serde_json::to_vec(&pin).unwrap(),
            )
            .unwrap();
        }
        let services = Services::for_home(paths.clone())
            .with_runner_overlap(MachineOverlapGuard::new(Some(machine.clone()), []));
        let config = crate::product_config::ProductConfig::load(&paths).unwrap();
        let remote = Remote {
            id: "runner".into(),
            name: "alpha".into(),
            config: config.runners["alpha"].clone(),
            pin: read_pin(&paths, "alpha").unwrap(),
        };
        let catalog =
            WorkspaceCatalog::machine(vec![roots[1].clone()], paths.home(), false).unwrap();
        let service = RunnerService::with_options(
            ExecutionEnvironment::host(
                ExecutionEnvironmentScope::Run(
                    "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                ),
                &roots[1],
                ".",
                ExecutionEnvironmentConfig::default(),
            )
            .unwrap(),
            RunnerIdentity {
                runner_id: RunnerId::new("runner").unwrap(),
                version: VersionTriple::current("review", "test"),
                boot_id: "boot".into(),
                binary_id: None,
            },
            RunnerOptions {
                machine_id: Some(machine),
                ..RunnerOptions::default()
            },
        )
        .unwrap();
        confirm(&services, &remote, service.hello(), &catalog.options()).unwrap();
        for name in ["alpha", "beta"] {
            assert_eq!(
                read_pin(&paths, name).unwrap().roots,
                vec![roots[1].to_str().unwrap()]
            );
        }
        assert_eq!(
            read_pin(&paths, "gamma").unwrap().roots,
            vec![roots[2].to_str().unwrap()]
        );
    }
}
