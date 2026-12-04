//! Product-side tree port, over the shared product database.

use std::sync::Arc;

use crate::orchestration::store::{SqliteTreeStore, TreeInspection};
use crate::orchestration::tree::{PersistedTree, ProductAgentTree, TreeStore, TreeStoreError};

use crate::home::paths::PlakPaths;
use crate::hosted::runtime::TreeWriteError;
use crate::hosted::{CliFailure, CliResult};

pub(super) fn record_store_error(
    error: TreeStoreError,
) -> crate::hosted::session_store::RecordStoreError {
    use crate::hosted::error::StoreRefusal;
    use crate::hosted::session_store::RecordStoreError;
    use crate::orchestration::tree::TreeStoreErrorKind;

    match error.kind {
        TreeStoreErrorKind::StorageFull => {
            RecordStoreError::refused(StoreRefusal::StorageFull, error.detail)
        }
        TreeStoreErrorKind::HostedElsewhere(refusal) => {
            RecordStoreError::refused(StoreRefusal::HostedElsewhere, refusal.to_string())
        }
        _ => error.detail.into(),
    }
}

/// Names this process's custody host before its first take: the home's
/// stable host id (`<home>/host-id`, created on first use, the identity
/// runners pair with), this machine, and this binary's build id when it is
/// known without hashing the image (an install manifest or the home's
/// identity cache names it), so opening the tree store never pays for a hash.
/// Every process of a home presents the same host id; the custody instance
/// tells them apart, and liveness compares only the machine and the
/// instance. A process binds the host id of the first home it opens a tree
/// store for.
///
/// # Errors
///
/// A host id that cannot be read or created, with its remedy; the process
/// then has no host to take custody as, so its tree store does not open. A
/// process that already took custody as the unbound default `local` (a take
/// through a store opened some other way) keeps it, since the identity is
/// fixed for its life, and says so in the log.
pub(crate) fn bind_custody_host(paths: &PlakPaths) -> Result<(), String> {
    static BOUND: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if BOUND.get().is_some() {
        return Ok(());
    }
    let file = paths.home().join("host-id");
    let host_id = crate::commands::runner::host_id(paths).map_err(|error| {
        format!(
            "{}; fix or remove {} (a new host id is made at the next use), then pair this \
             home's runners again with `plakd runner pair`",
            error.message(),
            file.display()
        )
    })?;
    let bound = crate::orchestration::tree::bind_custody_host(
        host_id.clone(),
        crate::orchestration::tree::machine_name(),
        crate::build_identity::known_binary_id().filter(|binary| !binary.is_empty()),
    );
    match bound {
        // Another home's id bound first: the first home this process opens
        // a tree store for names its host.
        Ok(()) => {}
        Err(bound) if bound.host_id != UNBOUND_HOST_ID => {}
        Err(_) => {
            tracing::warn!(
                target: "plak::custody",
                host_id = %host_id,
                "tree custody was taken as `local` before this process bound the home's host id"
            );
        }
    }
    let _ = BOUND.set(());
    Ok(())
}

/// The custody host id a take uses when nothing bound one.
const UNBOUND_HOST_ID: &str = "local";

/// Host-start repair of settled child views that still hold an open turn
/// (spec 03 section 14): the count cleared, or `None` when the store
/// refused. The views are disposable, so a refusal is logged and the host
/// starts anyway.
pub(crate) fn discard_settled_child_views(paths: &PlakPaths) -> Option<usize> {
    match open_tree_store(paths).and_then(|store| {
        store
            .discard_settled_child_views()
            .map_err(|error| error.detail)
    }) {
        Ok(cleared) => {
            if cleared != 0 {
                tracing::info!(
                    target: "plak::host",
                    cleared,
                    "discarded settled child views that still held an open turn"
                );
            }
            Some(cleared)
        }
        Err(error) => {
            tracing::warn!(
                target: "plak::host",
                %error,
                "could not discard settled child views that still hold an open turn"
            );
            None
        }
    }
}

/// The tree port into this home's product database.
pub fn open_tree_store(paths: &PlakPaths) -> Result<SqliteTreeStore, String> {
    if paths.probing_stores() {
        return Err("the rehearsal tree store is read-only".to_owned());
    }
    crate::home::state::refuse_unqualified_cut(paths)?;
    paths.ensure_layout()?;
    bind_custody_host(paths)?;
    let store = SqliteTreeStore::open(&paths.product_database())
        .map_err(|error| error.message().to_owned())?;
    let paths = paths.clone();
    Ok(store.with_commit_notice(move |id, change| {
        super::directory_notice::tree(&paths, id, change);
    }))
}

/// The tree store as the port, for a caller that holds it for a runtime's
/// life.
pub fn tree_store(paths: &PlakPaths) -> Result<Arc<dyn TreeStore>, String> {
    Ok(Arc::new(open_tree_store(paths)?))
}

/// Every persisted tree id. A headless `plakd config set` fences a roster or
/// orchestration edit against all of them, because no session names one.
pub fn tree_ids(paths: &PlakPaths) -> Result<Vec<String>, String> {
    open_tree_store(paths)?
        .ids()
        .map_err(|error| error.detail.clone())
}

/// Whether the tree is persisted at all.
pub fn tree_exists(paths: &PlakPaths, tree_id: &str) -> Result<bool, String> {
    open_tree_store(paths)?
        .exists(tree_id)
        .map_err(|error| error.detail.clone())
}

/// The tree's rows with the reopen law applied.
pub fn load_tree(paths: &PlakPaths, tree_id: &str) -> Result<Option<ProductAgentTree>, String> {
    Ok(open_tree_store(paths)?
        .load(tree_id)
        .map_err(|error| error.detail.clone())?
        .map(ProductAgentTree::reopen))
}

/// A whole-tree publish through the port's compare-and-swap.
pub fn save_tree(paths: &PlakPaths, tree: &mut ProductAgentTree) -> Result<(), TreeWriteError> {
    let store = open_tree_store(paths).map_err(TreeStoreError::unavailable)?;
    let acknowledged = store.save_in_custody(tree)?;
    tree.acknowledge_revision(acknowledged);
    Ok(())
}

/// Plak's tree store under one product home.
///
/// The product side of `agent::TreeStoreFactory`; the roots hold the port and
/// never learn where the file is.
pub(crate) struct ProductTreeStoreFactory {
    paths: PlakPaths,
}

impl ProductTreeStoreFactory {
    pub(crate) const fn new(paths: PlakPaths) -> Self {
        Self { paths }
    }
}

impl crate::hosted::agent::TreeStoreFactory for ProductTreeStoreFactory {
    fn open(&self) -> CliResult<Arc<dyn TreeStore>> {
        tree_store(&self.paths).map_err(CliFailure::new)
    }

    fn inspect(&self, tree_id: &str) -> CliResult<Option<PersistedTree>> {
        let tree = SqliteTreeStore::inspect(&self.paths.product_database(), tree_id)
            .map_err(|error| CliFailure::new(error.message().to_owned()))?;
        Ok(match tree {
            TreeInspection::Tree(rows) => Some(*rows),
            TreeInspection::TreeAbsent | TreeInspection::StoreAbsent => None,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;
