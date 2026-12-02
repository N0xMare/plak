//! Repository-only product schema fixture, selected by the test harness.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    LazyLock, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};

#[cfg(any(test, feature = "test-support"))]
pub use crate::orchestration::store::admission::test_registry::check_revision_paths;
use crate::orchestration::store::admission::{Revision, Schema};

static ENABLED: AtomicBool = AtomicBool::new(false);
const DDL: &str = "CREATE INDEX product_revision_fixture ON product_schema(fingerprint)";

static TREE_LOADS: LazyLock<Mutex<BTreeMap<PathBuf, usize>>> = LazyLock::new(Mutex::default);

pub(super) fn record_tree_load(path: &Path) {
    *TREE_LOADS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(path.to_owned())
        .or_default() += 1;
}

/// Number of whole-tree reads against this test database.
#[must_use]
#[cfg(any(test, feature = "test-support"))]
pub fn tree_load_count(path: &Path) -> usize {
    TREE_LOADS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
        .copied()
        .unwrap_or(0)
}

/// Use the synthetic additive step in this process.
pub fn enable_store_revision_fixture() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub(super) fn schema(base: Schema) -> Schema {
    if ENABLED.load(Ordering::Relaxed) {
        Schema {
            revisions: &[Revision {
                sql: DDL,
                objects: &[("product_revision_fixture", DDL)],
                fingerprint: "7dff485b6ccf52a3fc7af31742668d913a9ecac5ca39a1b248c59426a855e687",
            }],
            ..base
        }
    } else {
        base
    }
}
