#[cfg(not(target_arch = "wasm32"))]
use super::error::store_path_error;
use super::registry::DriverRegistry;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
use super::store::MemoryStoreLimits;
#[cfg(not(target_arch = "wasm32"))]
use super::store::SqliteRowStore;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
use super::{AgentSessionsError, error::store_error};
use plakous_agent::internal::RuntimeDurability;
use plakous_agent::internal::rows::RowStore;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::{fmt, sync::Arc};

/// Opaque crate-owned semantic-session backend.
///
/// This value is the construction seam for [`AgentSessions`](super::AgentSessions). It intentionally
/// exposes no store trait, row, receipt, fence, SQL
/// connection, or compare-and-swap operation.
#[derive(Clone)]
pub struct SessionBackend {
    pub(super) store: Arc<dyn RowStore>,
    pub(super) durability: RuntimeDurability,
    pub(super) drivers: Arc<DriverRegistry>,
    pub(super) feed: Arc<super::feed::FeedNotifier>,
    #[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
    pub(super) hosted_line_seed: Option<String>,
}

impl SessionBackend {
    /// Opens the Durable Object SQLite session store behind `host`, the
    /// object's synchronous SQL function. Each open starts a new durable
    /// generation and fences every handle of earlier ones. The connection,
    /// registry handle, and SQL value types stay private.
    ///
    /// # Errors
    /// Returns a redacted refusal if the object's SQL store cannot be admitted.
    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    pub fn open_wasm_sql(host: js_sys::Function) -> Result<Self, AgentSessionsError> {
        Self::open_wasm_line(host, None)
    }

    /// [`Self::open_wasm_sql`] for a new line reserved for the commitment
    /// already recorded by the owning tree, or a reopen of a line with that
    /// exact reservation. Only the trusted host supplies this argument, never
    /// the history sender.
    ///
    /// # Errors
    /// Refuses an invalid/conflicting reservation or a store that cannot open.
    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    pub fn open_seeded_wasm_sql(
        host: js_sys::Function,
        recorded_seed: &str,
    ) -> Result<Self, AgentSessionsError> {
        Self::open_wasm_line(host, Some(recorded_seed))
    }

    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    fn open_wasm_line(
        host: js_sys::Function,
        seed: Option<&str>,
    ) -> Result<Self, AgentSessionsError> {
        let (store, hosted_line_seed) =
            super::store::open_wasm_rows(host, seed, MemoryStoreLimits::DURABLE_OBJECT)
                .map_err(store_error)?;
        let mut backend = Self::from_store(Arc::new(store), RuntimeDurability::Required);
        backend.hosted_line_seed = hosted_line_seed;
        Ok(backend)
    }

    /// Opens a hosted-line SQLite session store at `path` with hosted line
    /// bounds (one session, one branch, 256 MiB). Each open starts a new
    /// durable generation and fences every handle of earlier ones.
    ///
    /// # Errors
    /// Refuses a store that is already owned, incompatible or unavailable.
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn open_hosted_sqlite(path: impl AsRef<Path>) -> Result<Self, AgentSessionsError> {
        Self::open_hosted_sqlite_line(path.as_ref(), None)
    }

    /// [`Self::open_hosted_sqlite`] for a new line reserved for the commitment
    /// already recorded by the owning tree, or a reopen of a line with that
    /// exact reservation. Only the trusted host supplies this argument, never
    /// the history sender.
    ///
    /// # Errors
    /// Refuses an invalid/conflicting reservation or a store that cannot open.
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn open_seeded_hosted_sqlite(
        path: impl AsRef<Path>,
        recorded_seed: &str,
    ) -> Result<Self, AgentSessionsError> {
        Self::open_hosted_sqlite_line(path.as_ref(), Some(recorded_seed))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_hosted_sqlite_line(
        path: &Path,
        seed: Option<&str>,
    ) -> Result<Self, AgentSessionsError> {
        let (store, hosted_line_seed) =
            SqliteRowStore::open_hosted(path, seed, MemoryStoreLimits::DURABLE_OBJECT)
                .map_err(|error| store_path_error(path, error))?;
        let mut backend = Self::from_store(Arc::new(store), RuntimeDurability::Required);
        backend.hosted_line_seed = hosted_line_seed;
        Ok(backend)
    }

    /// Creates one bounded process-memory backend: the SQLite engine on a
    /// private `:memory:` database.
    ///
    /// Its exact session semantics match the durable backend, but its
    /// checkpoints cannot survive the backend, and it admits only sessions
    /// without local durability.
    ///
    /// # Errors
    ///
    /// Returns a storage failure when the database cannot be initialized.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn memory() -> Result<Self, AgentSessionsError> {
        let store = SqliteRowStore::in_memory(MemoryStoreLimits::default()).map_err(store_error)?;
        Ok(Self::from_store(
            Arc::new(store),
            RuntimeDurability::Disabled,
        ))
    }

    /// Opens or creates one required-durability SQLite backend. Clone this
    /// handle to share its writer generation across session workflows.
    ///
    /// # Errors
    /// Refuses a store that is already owned, incompatible or unavailable.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn sqlite(path: impl AsRef<Path>) -> Result<Self, AgentSessionsError> {
        let path = path.as_ref();
        let store = SqliteRowStore::open(path, MemoryStoreLimits::default())
            .map_err(|error| store_path_error(path, error))?;
        Ok(Self::from_store(
            Arc::new(store),
            RuntimeDurability::Required,
        ))
    }
}

#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
impl SessionBackend {
    pub(super) fn from_store(store: Arc<dyn RowStore>, durability: RuntimeDurability) -> Self {
        Self {
            store,
            durability,
            drivers: Arc::new(DriverRegistry::default()),
            feed: Arc::new(super::feed::FeedNotifier::default()),
            #[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
            hosted_line_seed: None,
        }
    }
}

impl fmt::Debug for SessionBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionBackend")
            .field("store", &"<semantic session store>")
            .field("durability", &self.durability)
            .finish_non_exhaustive()
    }
}

/// Which aggregate retention bound a usage reading or refusal is for.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionStoreBound {
    /// Retained checkpoints across every session.
    Checkpoints,
    /// Retained history parts.
    Objects,
    /// Accounted bytes of retained history parts.
    ObjectBytes,
}

impl fmt::Display for SessionStoreBound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Checkpoints => "checkpoints",
            Self::Objects => "objects",
            Self::ObjectBytes => "object bytes",
        })
    }
}
