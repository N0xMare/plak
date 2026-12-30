//! Project reads (spec 01 §8.4): the clones below the machine's roots, the
//! state of one folder, and where a new clone goes. Every path that is
//! opened or answered lies inside the roots; what a checkout points to
//! outside them is not followed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use plakd_wire_types::projects::{
    CheckoutKind, CloneListing, CloneTarget, FolderState, FoundClone, LinkedCheckout,
    MAX_CHECKOUTS, MAX_CLONES, ProjectsRead, Repository,
};

use super::{NOISY_DIRECTORIES, WorkspaceCatalog, WorkspaceRefusal, utf8};
use crate::workspace::occupancy_vcs::contained::{self, Checkout, Listing};
use crate::workspace::occupancy_vcs::{clone, folder};

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "isolated repository fixtures")]
mod tests;

/// Levels below a root that a search for clones reaches.
const CLONE_DEPTH: usize = 4;
/// Directory entries one search examines.
const CLONE_VISITS: usize = 50_000;
/// How long one search takes.
const CLONE_DEADLINE: Duration = Duration::from_secs(10);

impl WorkspaceCatalog {
    /// Answers one read in the seam's schema.
    pub(super) fn projects(&self, read: &ProjectsRead) -> serde_json::Result<serde_json::Value> {
        match read {
            ProjectsRead::Clones => serde_json::to_value(Ok::<_, WorkspaceRefusal>(self.clones())),
            ProjectsRead::Folder { path } => serde_json::to_value(self.folder(path, true)),
            ProjectsRead::MainFolder { path } => serde_json::to_value(self.folder(path, false)),
            ProjectsRead::CloneTarget { repository } => {
                serde_json::to_value(self.clone_target(repository))
            }
            ProjectsRead::Repositories => {
                serde_json::to_value(Ok::<_, WorkspaceRefusal>(super::github::repositories()))
            }
        }
    }

    /// The clones below the roots, nearest first, each with the worktrees
    /// and workspaces that belong to it. Links and hidden or build
    /// directories are not entered, nor is anything inside a checkout. One
    /// that is refused is left out.
    fn clones(&self) -> CloneListing {
        let started = Instant::now();
        let mut visits = CLONE_VISITS;
        let mut truncated = false;
        let mut listing = Listing::default();
        let mut mains = BTreeMap::new();
        let mut linked = BTreeMap::<PathBuf, BTreeMap<PathBuf, CheckoutKind>>::new();
        let mut level = self.roots.clone();
        'walk: for depth in 0..=CLONE_DEPTH {
            let mut next = Vec::new();
            for directory in std::mem::take(&mut level) {
                if started.elapsed() >= CLONE_DEADLINE || mains.len() == MAX_CLONES {
                    truncated = true;
                    break 'walk;
                }
                // One replaced by a link since it was named is not entered.
                let Some(directory) = self
                    .metadata_path(&directory)
                    .filter(|real| *real == directory)
                else {
                    continue;
                };
                match listing.checkout(&self.roots, &directory) {
                    Err(_) => continue,
                    Ok(Some(Checkout {
                        main,
                        kind: Some(kind),
                        ..
                    })) => {
                        linked.entry(main).or_default().insert(directory, kind);
                        continue;
                    }
                    Ok(Some(checkout)) => {
                        mains.insert(directory, checkout);
                        continue;
                    }
                    Ok(None) if depth == CLONE_DEPTH => continue,
                    Ok(None) => {}
                }
                let Ok(entries) = std::fs::read_dir(&directory) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if visits == 0 {
                        truncated = true;
                        break 'walk;
                    }
                    visits -= 1;
                    let enter = entry.file_type().is_ok_and(|kind| kind.is_dir())
                        && entry.file_name().to_str().is_some_and(|name| {
                            !name.starts_with('.') && !NOISY_DIRECTORIES.contains(&name)
                        });
                    if enter {
                        next.push(entry.path());
                    }
                }
            }
            next.sort_unstable();
            level = next;
        }
        let mut clones = Vec::new();
        for (path, checkout) in mains {
            if started.elapsed() >= CLONE_DEADLINE {
                truncated = true;
                break;
            }
            let Ok(text) = utf8(&path) else {
                continue;
            };
            let mut checkouts = linked.remove(&path).unwrap_or_default();
            truncated |= !self.recorded(&path, &checkout, &mut checkouts, &mut listing, started);
            truncated |= checkouts.len() > MAX_CHECKOUTS;
            clones.push(FoundClone {
                path: text,
                remotes: checkout.remotes,
                checkouts: checkouts
                    .into_iter()
                    .filter_map(|(path, kind)| {
                        Some(LinkedCheckout {
                            path: utf8(&path).ok()?,
                            kind,
                        })
                    })
                    .take(MAX_CHECKOUTS)
                    .collect(),
                project: None,
            });
        }
        CloneListing { clones, truncated }
    }

    /// Adds the worktrees git records for `main`, and the copies Plak made
    /// for agents inside it. A record whose folder is gone, is refused, or
    /// now belongs to another clone, is left out. `false` if time ran out.
    fn recorded(
        &self,
        main: &Path,
        checkout: &Checkout,
        found: &mut BTreeMap<PathBuf, CheckoutKind>,
        listing: &mut Listing,
        started: Instant,
    ) -> bool {
        let list = |directory: PathBuf| {
            self.metadata_path(&directory)
                .and_then(|directory| std::fs::read_dir(directory).ok())
                .into_iter()
                .flatten()
                .flatten()
                .take(4 * MAX_CHECKOUTS)
                .map(|entry| entry.path())
                .collect::<Vec<_>>()
        };
        let worktrees = list(checkout.common.join("worktrees"))
            .into_iter()
            .filter_map(|record| {
                let record = record.join("gitdir");
                let git = contained::pointer(&self.roots, &record, "", contained::GIT_ENDS)?;
                git.parent().map(Path::to_path_buf)
            });
        for path in worktrees.chain(list(main.join(".plak").join("workspaces"))) {
            if started.elapsed() >= CLONE_DEADLINE {
                return false;
            }
            if let Some(path) = self.metadata_path(&path)
                && !found.contains_key(&path)
                && let Ok(Some(linked)) = listing.checkout(&self.roots, &path)
                && linked.main == main
                && let Some(kind) = linked.kind
            {
                found.insert(path, kind);
            }
        }
        true
    }

    /// The top folder of the nearest checkout that holds `path`, and that
    /// checkout, so a folder inside one is described by it.
    fn holding<'a>(&self, path: &'a str) -> Result<Option<(&'a Path, Checkout)>, WorkspaceRefusal> {
        let top = Path::new(path)
            .ancestors()
            .take_while(|top| self.in_roots(top))
            .find(|top| {
                [".git", ".jj"]
                    .iter()
                    .any(|name| top.join(name).symlink_metadata().is_ok())
            });
        let Some(top) = top else {
            return Ok(None);
        };
        Ok(contained::checkout(&self.roots, top)?.map(|checkout| (top, checkout)))
    }

    /// The folder `path`, with what git makes of its files if `observe`.
    fn folder(&self, path: &str, observe: bool) -> Result<FolderState, WorkspaceRefusal> {
        let path = self.validate(path, false)?;
        let Some((top, checkout)) = self.holding(&path)? else {
            return Ok(FolderState {
                path,
                main: None,
                remotes: Vec::new(),
                branch: None,
                uncommitted: None,
                remote: None,
            });
        };
        let observed = match (observe, checkout.jj) {
            (false, _) => folder::Observed::default(),
            (true, false) => folder::observe_git(top, &checkout.common),
            (true, true) => folder::observe_jj(top, &checkout.common),
        };
        Ok(FolderState {
            main: Some(utf8(&checkout.main)?),
            remotes: checkout.remotes,
            branch: observed.branch,
            uncommitted: observed.uncommitted,
            remote: observed.remote,
            path,
        })
    }

    fn clone_target(&self, repository: &Repository) -> Result<CloneTarget, WorkspaceRefusal> {
        let root = self.roots.first().ok_or(WorkspaceRefusal::OutsideRoots)?;
        // Replaced or removed since the daemon started.
        self.validate(&utf8(root)?, true)?;
        let path = root.join(repository.directory());
        Ok(CloneTarget {
            exists: clone::occupied(&path) && !clone::cloned_before(repository, &path),
            path: utf8(&path)?,
        })
    }
}
