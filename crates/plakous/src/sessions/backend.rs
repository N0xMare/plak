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
use plakous_agent::internal::{StoreBoundUsage, StoreUsage};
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
    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    pub(super) wasm_line_seed: Option<String>,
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
    pub fn open_wasm_sql(
        runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
        host: js_sys::Function,
    ) -> Result<Self, AgentSessionsError> {
        Self::open_wasm_line(runtime, host, None)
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
        runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
        host: js_sys::Function,
        recorded_seed: &str,
    ) -> Result<Self, AgentSessionsError> {
        Self::open_wasm_line(runtime, host, Some(recorded_seed))
    }

    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    fn open_wasm_line(
        _runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
        host: js_sys::Function,
        seed: Option<&str>,
    ) -> Result<Self, AgentSessionsError> {
        let (store, wasm_line_seed) =
            super::store::open_wasm_rows(host, seed, MemoryStoreLimits::DURABLE_OBJECT)
                .map_err(store_error)?;
        let mut backend = Self::from_store(Arc::new(store), RuntimeDurability::Required);
        backend.wasm_line_seed = wasm_line_seed;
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
            #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
            wasm_line_seed: None,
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

/// Used and configured amount of one aggregate retention bound.
///
/// New work stops at [`Self::ordinary_threshold`]; recording the outcome of
/// running work stops at [`Self::settlement_threshold`]; only recovery may
/// fill the bound to [`Self::limit`]. Deletion is never refused for capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionStoreBoundUsage {
    bound: SessionStoreBound,
    usage: StoreBoundUsage,
}

impl SessionStoreBoundUsage {
    /// Every aggregate bound of `usage`: checkpoints, objects, object bytes.
    pub(super) const fn readings(usage: StoreUsage) -> [Self; 3] {
        let [checkpoints, objects, object_bytes] = usage.bounds();
        [
            Self {
                bound: SessionStoreBound::Checkpoints,
                usage: checkpoints,
            },
            Self {
                bound: SessionStoreBound::Objects,
                usage: objects,
            },
            Self {
                bound: SessionStoreBound::ObjectBytes,
                usage: object_bytes,
            },
        ]
    }

    /// Returns which bound this reading is for.
    #[must_use]
    pub const fn bound(&self) -> SessionStoreBound {
        self.bound
    }

    /// Returns the retained amount.
    #[must_use]
    pub const fn used(&self) -> u64 {
        self.usage.used()
    }

    /// Returns the configured bound.
    #[must_use]
    pub const fn limit(&self) -> u64 {
        self.usage.limit()
    }

    /// Returns the reserve kept for settlement and recovery.
    #[must_use]
    pub const fn reserve(&self) -> u64 {
        self.usage.reserve()
    }

    /// Returns the amount at which new work stops.
    #[must_use]
    pub const fn ordinary_threshold(&self) -> u64 {
        self.usage.ordinary_threshold()
    }

    /// Returns the amount at which settlement of running work stops.
    #[must_use]
    pub const fn settlement_threshold(&self) -> u64 {
        self.usage.settlement_threshold()
    }

    /// Whether new work is refused on this bound.
    #[must_use]
    pub const fn ordinary_exhausted(&self) -> bool {
        self.usage.ordinary_exhausted()
    }
}
