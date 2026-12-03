//! Read-only physical checks over decoded product workspace and runner evidence.

use std::path::{Component, Path};

use plakous_host_protocol::topology::{NodeStatus, WorkspaceMode, WorkspaceStatus};
use serde::Serialize;

use super::{CliResult, refuse};
use crate::home::paths::PlakPaths;
use crate::hosted::sessions::SessionRecord;
use crate::orchestration::tree::{NodeWorkspace, ProductAgentTree};
use plakd_core::workspace::occupancy_vcs::maintenance;

#[derive(Default, Serialize)]
pub(super) struct Inventory {
    local_checkouts: u64,
    paired_placements: u64,
    deferred_runner_pairings: u64,
    exact_pins: u64,
    historical_missing_pins: u64,
    deferred_remote_pins: u64,
}

impl Inventory {
    pub(super) fn root(&mut self, paths: &PlakPaths, record: &SessionRecord) -> CliResult<()> {
        if record.archived || record.plakous_locator.is_none() {
            return Ok(());
        }
        if let Some(runner) = &record.runner {
            self.paired(
                paths,
                &runner.runner_id,
                &runner.workspace_root,
                &runner.workspace_cwd,
            )
        } else {
            self.local(&record.workspace_root)
        }
    }

    pub(super) fn tree(&mut self, paths: &PlakPaths, tree: &ProductAgentTree) -> CliResult<()> {
        let namespace = maintenance::digest_text(&tree.tree_id);
        for node in tree.nodes().values() {
            let Some(workspace) = tree.workspace(&node.workspace_id) else {
                return Err(refuse("agent binding cannot find its workspace"));
            };
            if workspace.status != WorkspaceStatus::Active || node.status == NodeStatus::Closed {
                continue;
            }
            if let Some(runner) = &node.placement.runner_id {
                let inherited = workspace.mode == WorkspaceMode::Inherit
                    && node.parent_agent_id.as_ref().is_some_and(|id| {
                        tree.nodes().get(id).is_some_and(|parent| {
                            parent.workspace_id == node.workspace_id
                                && parent.placement.runner_id.as_ref() == Some(runner)
                        })
                    });
                let (root, cwd) = paired_scope(
                    node.placement.workspace.as_ref(),
                    &node.path,
                    inherited.then_some(workspace.path.as_path()),
                )?;
                self.paired(paths, runner, root, cwd)?;
            } else {
                self.local(&node.path)?;
                if workspace.mode != WorkspaceMode::Inherit
                    && workspace.owner_agent_id == node.agent_id
                {
                    let base = workspace
                        .base_commit
                        .as_deref()
                        .ok_or_else(|| refuse("minted workspace has no recorded base"))?;
                    self.pin(
                        &tree.launch_checkout,
                        &maintenance::copy_base_ref(&namespace, &node.agent_id),
                        base,
                        true,
                    )?;
                }
            }
        }
        for candidate in tree.candidates().values() {
            let names = maintenance::candidate_refs(&namespace, candidate.candidate_id.as_str());
            let targets = [
                Some(candidate.commit.as_str()),
                Some(candidate.base_commit.as_str()),
                candidate.target_before.as_deref(),
                candidate.merged_at.as_deref(),
            ];
            let remote = tree
                .nodes()
                .get(&candidate.producing_agent_id)
                .and_then(|node| node.placement.runner_id.as_ref())
                .is_some();
            if remote {
                self.deferred_remote_pins += targets.iter().flatten().count() as u64;
                continue;
            }
            let unadopted = candidate.adopted_by.is_none() && candidate.adopted_via.is_none();
            for (slot, (name, target)) in names.iter().zip(targets).enumerate() {
                if let Some(target) = target {
                    self.pin(&tree.launch_checkout, name, target, slot < 2 && unadopted)?;
                }
            }
        }
        Ok(())
    }

    fn local(&mut self, path: &Path) -> CliResult<()> {
        if !absolute_scope(path) || !std::fs::metadata(path).is_ok_and(|meta| meta.is_dir()) {
            return Err(refuse("retained local workspace is unavailable"));
        }
        self.local_checkouts += 1;
        Ok(())
    }

    fn paired(&mut self, paths: &PlakPaths, id: &str, root: &Path, cwd: &Path) -> CliResult<()> {
        if !absolute_scope(root) || !absolute_scope(cwd) || !cwd.starts_with(root) {
            return Err(refuse("retained runner has an invalid workspace scope"));
        }
        let Ok(runner) = crate::commands::runner::registry::paired_remote(paths, id) else {
            let config = crate::product_config::ProductConfig::load(paths)
                .map_err(|_| refuse("retained runner has no matching pairing"))?;
            if !config.runners.is_empty()
                || id.is_empty()
                || id == "local"
                || id.starts_with("unpaired-")
            {
                return Err(refuse("retained runner has no matching pairing"));
            }
            // A runner-free copy can preserve the saved scope, but cannot
            // attest the actual placement or admit work on it.
            self.deferred_runner_pairings += 1;
            return Ok(());
        };
        if !runner
            .pin
            .roots
            .iter()
            .map(Path::new)
            .any(|allowed| absolute_scope(allowed) && root.starts_with(allowed))
        {
            return Err(refuse(
                "retained runner workspace is outside its paired roots",
            ));
        }
        self.paired_placements += 1;
        Ok(())
    }

    fn pin(
        &mut self,
        launch: &Path,
        reference: &str,
        expected: &str,
        required: bool,
    ) -> CliResult<()> {
        match maintenance::reference_target(launch, reference)
            .map_err(|_| refuse("retained workspace pin could not be resolved"))?
        {
            Some(target) if target == expected => self.exact_pins += 1,
            None if !required => self.historical_missing_pins += 1,
            Some(_) => return Err(refuse("retained workspace pin names a different commit")),
            None => {
                return Err(refuse(
                    "retained live workspace or candidate pin is missing",
                ));
            }
        }
        Ok(())
    }
}

fn absolute_scope(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn paired_scope<'a>(
    explicit: Option<&'a NodeWorkspace>,
    path: &'a Path,
    inherited: Option<&Path>,
) -> CliResult<(&'a Path, &'a Path)> {
    if let Some(workspace) = explicit {
        return Ok((&workspace.root, &workspace.cwd));
    }
    // 9p's spawn stores an inherited child's runner and path, but no
    // separate NodeWorkspace. The shared checkout is the recorded scope.
    if inherited == Some(path) {
        return Ok((path, path));
    }
    Err(refuse("paired node has no recorded workspace scope"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn only_a_runner_free_copy_defers_missing_pairings() {
        let home = tempfile::tempdir().unwrap();
        let paths = PlakPaths::explicit(home.path().to_path_buf());
        let root = Path::new("/fixture");
        let cwd = root.join("child");
        let mut inventory = Inventory::default();
        inventory.paired(&paths, "fixture-id", root, &cwd).unwrap();
        assert_eq!(inventory.deferred_runner_pairings, 1);
        assert_eq!(inventory.paired_placements, 0);
        assert!(
            inventory
                .paired(&paths, "fixture-id", root, Path::new("/outside"))
                .is_err()
        );
        for id in ["", "local", "unpaired-fixture"] {
            let failure = inventory.paired(&paths, id, root, &cwd).expect_err(id);
            assert!(
                failure
                    .message()
                    .contains("retained runner has no matching pairing")
            );
        }
        std::fs::write(
            paths.home().join("config.toml"),
            "[runners.fixture]\nssh='fixture'\ncommand='/bin/false'\n",
        )
        .unwrap();
        assert!(inventory.paired(&paths, "fixture-id", root, &cwd).is_err());
        assert_eq!(inventory.deferred_runner_pairings, 1);
    }

    #[test]
    fn missing_paired_scope_requires_the_exact_shared_inherited_path() {
        let path = Path::new("/fixture");
        assert_eq!(paired_scope(None, path, Some(path)).unwrap(), (path, path));
        assert!(paired_scope(None, path, Some(Path::new("/other"))).is_err());
        assert!(paired_scope(None, path, None).is_err());
    }

    #[test]
    fn a_paired_child_with_implicit_scope_requires_the_same_inherited_workspace() {
        use crate::orchestration::tree::NodePlacement;
        use plakd_core::orchestration::hub::test_support::bootstrap;

        let home = tempfile::tempdir().unwrap();
        let paths = PlakPaths::explicit(home.path().to_path_buf());
        let path = home.path().join("workspace");
        let seed = bootstrap("fixture-tree", path.clone());
        for (case, same_workspace, same_runner, mode) in [
            ("exact inherited scope", true, true, WorkspaceMode::Inherit),
            ("different workspace", false, true, WorkspaceMode::Inherit),
            (
                "different parent runner",
                true,
                false,
                WorkspaceMode::Inherit,
            ),
            ("copy workspace", true, true, WorkspaceMode::Fork),
        ] {
            let mut root = seed.nodes()["root"].clone();
            root.placement = NodePlacement {
                runner_id: Some(
                    if same_runner {
                        "fixture-runner"
                    } else {
                        "other-runner"
                    }
                    .into(),
                ),
                workspace: Some(NodeWorkspace {
                    root: path.clone(),
                    cwd: path.clone(),
                }),
            };
            let mut child = root.clone();
            child.agent_id = "c1".into();
            child.parent_agent_id = Some("root".into());
            child.depth = 1;
            child.placement = NodePlacement {
                runner_id: Some("fixture-runner".into()),
                workspace: None,
            };
            if !same_workspace {
                child.workspace_id = "other-workspace".into();
            }
            let mut workspaces = seed.workspaces().clone();
            let mut workspace = workspaces[&root.workspace_id].clone();
            workspace.workspace_id.clone_from(&child.workspace_id);
            workspace.mode = mode;
            workspaces.insert(workspace.workspace_id.clone(), workspace);
            let tree = ProductAgentTree::from_persisted(
                seed.tree_id.clone(),
                seed.root_agent_id.clone(),
                seed.revision,
                seed.host_generation,
                seed.state,
                seed.writer_mode,
                seed.selected_tuple.clone(),
                path.clone(),
                seed.current_epoch().clone(),
                [
                    (root.agent_id.clone(), root),
                    (child.agent_id.clone(), child),
                ]
                .into(),
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                workspaces,
                BTreeMap::new(),
                BTreeMap::new(),
            );
            let mut inventory = Inventory::default();
            let result = inventory.tree(&paths, &tree);
            if same_workspace && same_runner && mode == WorkspaceMode::Inherit {
                result.unwrap();
                assert_eq!(inventory.deferred_runner_pairings, 2);
            } else {
                let failure = result.expect_err(case);
                assert!(
                    failure
                        .message()
                        .contains("paired node has no recorded workspace scope")
                );
            }
        }
    }
}
