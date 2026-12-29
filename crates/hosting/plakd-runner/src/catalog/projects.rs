//! Project reads (spec 01 §8.4): the clones below the machine's roots, the
//! state of one folder, and where a new clone goes. Every path that is
//! opened or answered lies inside the roots; what a checkout points to
//! outside them is not followed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use plakd_wire_types::projects::{
    CheckoutKind, CloneListing, CloneRemote, CloneTarget, FolderState, FoundClone, LinkedCheckout,
    MAX_CHECKOUTS, MAX_CLONES, ProjectsRead, Repository,
};

use super::{NOISY_DIRECTORIES, WorkspaceCatalog, WorkspaceRefusal, utf8};
use crate::workspace::occupancy_vcs::{clone, contained, folder};

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "isolated repository fixtures")]
mod tests;

/// Levels below a root that a search for clones reaches.
const CLONE_DEPTH: usize = 4;
/// Directory entries one search examines.
const CLONE_VISITS: usize = 50_000;
/// How long one search takes.
const CLONE_DEADLINE: Duration = Duration::from_secs(10);

/// A folder with a `.git` or `.jj`, and what it belongs to.
struct Checkout {
    /// The main folder; the folder itself unless `kind` links it to another.
    main: PathBuf,
    kind: Option<CheckoutKind>,
    /// The git directory all its worktrees share, and its own.
    common: PathBuf,
    own: PathBuf,
}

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
    /// directories are not entered, nor is anything inside a checkout.
    fn clones(&self) -> CloneListing {
        let started = Instant::now();
        let mut visits = CLONE_VISITS;
        let mut truncated = false;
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
                match self.checkout(&directory) {
                    Some(Checkout {
                        main,
                        kind: Some(kind),
                        ..
                    }) => {
                        linked.entry(main).or_default().insert(directory, kind);
                        continue;
                    }
                    Some(checkout) => {
                        mains.insert(directory, checkout);
                        continue;
                    }
                    None if depth == CLONE_DEPTH => continue,
                    None => {}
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
            self.recorded(&path, &checkout, &mut checkouts);
            truncated |= checkouts.len() > MAX_CHECKOUTS;
            clones.push(FoundClone {
                path: text,
                remotes: Self::remotes(&checkout),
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
    /// for agents inside it. A record whose folder is gone, or now belongs
    /// to another clone, is left out.
    fn recorded(
        &self,
        main: &Path,
        checkout: &Checkout,
        found: &mut BTreeMap<PathBuf, CheckoutKind>,
    ) {
        let list = |directory: PathBuf| {
            std::fs::read_dir(directory)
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
                let git = self.read_metadata(&record.join("gitdir"))?;
                record.join(git.trim_end()).parent().map(Path::to_path_buf)
            });
        for path in worktrees.chain(list(main.join(".plak").join("workspaces"))) {
            if let Some(path) = self.metadata_path(&path)
                && let Some(linked) = self.checkout(&path)
                && linked.main == main
                && let Some(kind) = linked.kind
            {
                found.insert(path, kind);
            }
        }
    }

    /// The checkout whose top folder is `path`.
    fn checkout(&self, path: &Path) -> Option<Checkout> {
        self.linked(path)
            .filter(|checkout| contained::is_git_directory(&checkout.common))
    }

    /// What the files at the top of `path` say it is. JJ's record decides
    /// where both exist, as it does for a session.
    fn linked(&self, path: &Path) -> Option<Checkout> {
        let jj = path.join(".jj");
        if jj.symlink_metadata().is_ok_and(|kind| kind.is_dir()) {
            let pointer = jj.join("repo");
            let linked = pointer.symlink_metadata().ok()?.is_file();
            let repo = if linked {
                self.metadata_path(&jj.join(self.read_metadata(&pointer)?.trim_end()))?
            } else {
                self.metadata_path(&pointer)?
            };
            let store = repo.join("store");
            let common = self.metadata_path(
                &store.join(self.read_metadata(&store.join("git_target"))?.trim_end()),
            )?;
            return Some(Checkout {
                main: repo
                    .ends_with(".jj/repo")
                    .then(|| repo.parent()?.parent().map(Path::to_path_buf))??,
                kind: linked.then_some(CheckoutKind::Workspace),
                own: common.clone(),
                common,
            });
        }
        let git = self.metadata_path(&path.join(".git"))?;
        if git.is_dir() {
            return Some(Checkout {
                main: path.to_path_buf(),
                kind: None,
                own: git.clone(),
                common: git,
            });
        }
        let pointer = self.read_metadata(&git)?;
        let own = self.metadata_path(&path.join(pointer.trim_end().strip_prefix("gitdir: ")?))?;
        let Some(common) = self.read_metadata(&own.join("commondir")) else {
            // A git directory kept apart is still this folder's own.
            return Some(Checkout {
                main: path.to_path_buf(),
                kind: None,
                common: own.clone(),
                own,
            });
        };
        let common = self.metadata_path(&own.join(common.trim_end()))?;
        // A worktree of a bare repository has no main folder.
        let main = common
            .ends_with(".git")
            .then(|| common.parent().map(Path::to_path_buf))??;
        Some(Checkout {
            main,
            kind: Some(CheckoutKind::Worktree),
            common,
            own,
        })
    }

    /// The top folder of the nearest checkout that holds `path`, and that
    /// checkout, so a folder inside one is described by it.
    fn holding<'a>(&self, path: &'a str) -> Option<(&'a Path, Checkout)> {
        Path::new(path)
            .ancestors()
            .take_while(|top| self.in_roots(top))
            .find(|top| {
                [".git", ".jj"]
                    .iter()
                    .any(|name| top.join(name).symlink_metadata().is_ok())
            })
            .and_then(|top| Some((top, self.checkout(top)?)))
    }

    fn remotes(checkout: &Checkout) -> Vec<CloneRemote> {
        let config = checkout.common.join("config");
        if config.symlink_metadata().is_ok_and(|kind| kind.is_file()) {
            folder::remotes(&config)
        } else {
            Vec::new()
        }
    }

    /// Refuses `checkout`, found at `top`, unless its git directory lies where
    /// `git` or `jj` puts it and neither tool is led elsewhere from there.
    fn ordinary(top: &Path, checkout: &Checkout) -> Result<(), WorkspaceRefusal> {
        let Checkout {
            main, common, own, ..
        } = checkout;
        let git = main.join(".git");
        if top.join(".jj").is_dir() {
            let jj = main.join(".jj");
            if *common != git && *common != jj.join("repo/store/git") {
                return Err(WorkspaceRefusal::LinkedGit);
            }
            for folder in [&jj, &top.join(".jj")] {
                contained::links(folder, &common.join("hooks"))?;
            }
            return contained::git_directory(common, own);
        }
        let worktrees = common.join("worktrees");
        if *common != git || own != common && own.parent() != Some(&worktrees) {
            return Err(WorkspaceRefusal::LinkedGit);
        }
        contained::git_directory(common, own)?;
        contained::checkout(top, common)
    }

    /// The folder `path`, with what git makes of its files if `observe`. A
    /// checkout whose git data leads elsewhere is refused.
    fn folder(&self, path: &str, observe: bool) -> Result<FolderState, WorkspaceRefusal> {
        let path = self.validate(path, false)?;
        let Some((top, checkout)) = self.holding(&path) else {
            return Ok(FolderState {
                path,
                main: None,
                remotes: Vec::new(),
                branch: None,
                uncommitted: None,
                remote: None,
            });
        };
        Self::ordinary(top, &checkout)?;
        let observed = if observe {
            folder::observe(top, &checkout.common)
        } else {
            folder::Observed::default()
        };
        Ok(FolderState {
            main: Some(utf8(&checkout.main)?),
            remotes: Self::remotes(&checkout),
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
