//! Serializes writers to the product file across its session and tree ports.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

#[derive(Clone, Debug)]
pub struct WriterGate(Arc<Mutex<()>>);

impl WriterGate {
    /// Resolve the parent but not the leaf, which may not exist yet or may
    /// have been replaced. Exact SQLite admission still checks the leaf.
    pub fn for_path(path: &Path) -> Result<Self, String> {
        type Gates = BTreeMap<PathBuf, Weak<Mutex<()>>>;
        static GATES: LazyLock<Mutex<Gates>> = LazyLock::new(Mutex::default);
        let parent = path
            .parent()
            .ok_or("product database directory is missing")?
            .canonicalize()
            .map_err(|_| "product database directory is unavailable")?;
        let name = path.file_name().ok_or("product database name is missing")?;
        let mut gates = GATES
            .lock()
            .map_err(|_| "product writer registry is poisoned")?;
        gates.retain(|_, gate| gate.strong_count() != 0);
        let gate = gates.entry(parent.join(name)).or_default();
        if let Some(existing) = gate.upgrade() {
            return Ok(Self(existing));
        }
        let created = Arc::new(Mutex::new(()));
        *gate = Arc::downgrade(&created);
        Ok(Self(created))
    }

    /// Keep this guard through commit or rollback, but never through
    /// runtime, runner or workspace I/O.
    pub fn lock(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        self.0
            .lock()
            .map_err(|_| "product writer lock is poisoned".to_owned())
    }
}
