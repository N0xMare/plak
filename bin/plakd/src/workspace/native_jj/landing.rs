use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use futures::StreamExt as _;
use jj_lib::backend::TreeValue;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merged_tree::MergedTree;

use super::handles::{Stamp, optional};
use super::{Result, git, protected, recovery};
use crate::workspace::occupancy_vcs::{ADOPT_RECEIPT_FILE_LIMIT, ChangeKind, ChangedPath};

const MAX_CHECKOUT_ENTRIES: usize = 100_000;

pub(super) struct Landing {
    pub(super) count: u32,
    pub(super) files: Vec<ChangedPath>,
    preconditions: BTreeMap<PathBuf, Option<Stamp>>,
}

impl Landing {
    pub(super) fn verify(&self, root: &Path) -> Result<()> {
        // Parents sort before descendants, so a replaced directory is
        // detected before inspecting any entry under it.
        for (path, expected) in &self.preconditions {
            let current = optional(root.join(path).symlink_metadata())?
                .as_ref()
                .map(Stamp::of);
            if current != *expected {
                return Err(recovery(
                    "working files changed before native checkout; files preserved",
                ));
            }
        }
        Ok(())
    }
}

pub(super) async fn plan(root: &Path, before: &MergedTree, after: &MergedTree) -> Result<Landing> {
    let mut plan = Landing {
        count: 0,
        files: Vec::new(),
        preconditions: BTreeMap::new(),
    };
    let mut case_paths = BTreeMap::new();
    let mut changes = before.diff(after, &EverythingMatcher);
    while let Some(entry) = changes.next().await {
        let values = entry.values?;
        if protected(&entry.path) {
            return Err("adoption refused a protected path".into());
        }
        let disk = entry.path.to_fs_path(Path::new(""))?;
        let name = entry.path.as_internal_file_string();
        if name.len() > 4096
            || name
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".jj"))
        {
            return Err("adoption found an unsupported or colliding path".into());
        }
        let status = if values.before.is_absent() {
            ChangeKind::Added
        } else if values.after.is_absent() {
            ChangeKind::Deleted
        } else {
            match (values.before.as_normal(), values.after.as_normal()) {
                (Some(a), Some(b)) if std::mem::discriminant(a) != std::mem::discriminant(b) => {
                    ChangeKind::TypeChanged
                }
                _ => ChangeKind::Modified,
            }
        };
        match values.after.as_normal() {
            Some(TreeValue::File { id, .. }) => {
                git::bound_blob(after.store(), id, 1024 * 1024 * 1024)?;
            }
            Some(TreeValue::Symlink(id)) => {
                git::bound_blob(after.store(), id, 4096)?;
                after.store().read_symlink(&entry.path, id).await?;
            }
            Some(TreeValue::GitSubmodule(_)) => {
                return Err("native JJ adoption does not materialize Git submodules".into());
            }
            _ => {}
        }
        let mut relative = PathBuf::new();
        let mut parent_exists = true;
        for part in disk.components() {
            relative.push(part);
            let folded = relative.to_string_lossy().to_lowercase();
            if let Some(prior) = case_paths.insert(folded, relative.clone())
                && prior != relative
            {
                return Err("adoption found paths whose spellings collide".into());
            }
            if plan.preconditions.len() >= MAX_CHECKOUT_ENTRIES {
                return Err("native JJ checkout proof exceeds its path budget".into());
            }
            let metadata = if parent_exists {
                optional(root.join(&relative).symlink_metadata())?
            } else {
                None
            };
            if relative != disk && metadata.as_ref().is_some_and(|metadata| !metadata.is_dir()) {
                return Err("native checkout would traverse a non-directory".into());
            }
            if relative == disk {
                if status == ChangeKind::Added && metadata.is_some() {
                    return Err(recovery(
                        "native checkout would overwrite an untracked or colliding entry",
                    ));
                }
                if metadata
                    .as_ref()
                    .is_some_and(|metadata| !metadata.is_file() && !metadata.is_symlink())
                {
                    return Err("native checkout path is not a regular file or symlink".into());
                }
            }
            parent_exists = metadata.is_some();
            let stamp = metadata.as_ref().map(Stamp::of);
            if let Some(prior) = plan.preconditions.insert(relative.clone(), stamp.clone())
                && prior != stamp
            {
                return Err(recovery(
                    "native checkout paths changed while evaluating the landing",
                ));
            }
        }
        plan.count = plan.count.saturating_add(1);
        if plan.files.len() <= ADOPT_RECEIPT_FILE_LIMIT {
            plan.files.push(ChangedPath {
                status,
                path: name.to_owned(),
                from: None,
            });
        }
    }
    Ok(plan)
}
