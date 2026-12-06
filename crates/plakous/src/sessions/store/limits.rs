//! Retained-state bounds and lease-time helpers shared by the SQLite engine's
//! native and Durable Object stores.

use std::num::{NonZeroU64, NonZeroUsize};

use plakous_agent::internal::{
    BranchLease, FeedRecord, LeaseClock, LeaseDomain, LeaseInstant, MAX_FEED_BYTES_PER_SESSION,
    MAX_FEED_RECORD_BYTES, MAX_FEED_RECORDS_PER_SESSION, MAX_FEED_TRIM_BATCH, SessionStoreError,
    StoreCapacityBound,
};

/// Default maximum retained sessions.
pub const DEFAULT_MAX_SESSIONS: usize = 1_024;
/// Default maximum branches in one session.
pub const DEFAULT_MAX_BRANCHES_PER_SESSION: usize = 1_024;
/// Default maximum retained immutable checkpoints.
pub const DEFAULT_MAX_CHECKPOINTS: usize = 131_072;
/// Default maximum unique content-addressed objects.
pub const DEFAULT_MAX_OBJECTS: usize = 1_048_576;
/// Default maximum aggregate unique object bytes.
pub const DEFAULT_MAX_OBJECT_BYTES: usize = 1024 * 1024 * 1024;
/// Default maximum listing page size.
pub const DEFAULT_MAX_PAGE_SIZE: usize = 256;

/// Hard retained-state bounds of one session store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryStoreLimits {
    sessions: NonZeroUsize,
    branches_per_session: NonZeroUsize,
    checkpoints: NonZeroUsize,
    objects: NonZeroUsize,
    object_bytes: NonZeroUsize,
    page_size: NonZeroUsize,
    feed: MemoryFeedLimits,
}

impl Default for MemoryStoreLimits {
    fn default() -> Self {
        Self::new(
            nonzero(DEFAULT_MAX_SESSIONS),
            nonzero(DEFAULT_MAX_BRANCHES_PER_SESSION),
            nonzero(DEFAULT_MAX_CHECKPOINTS),
            nonzero(DEFAULT_MAX_OBJECTS),
            nonzero(DEFAULT_MAX_OBJECT_BYTES),
            nonzero(DEFAULT_MAX_PAGE_SIZE),
        )
    }
}

impl MemoryStoreLimits {
    /// Creates explicit nonzero semantic/object bounds.
    #[must_use]
    pub const fn new(
        sessions: NonZeroUsize,
        branches_per_session: NonZeroUsize,
        checkpoints: NonZeroUsize,
        objects: NonZeroUsize,
        object_bytes: NonZeroUsize,
        page_size: NonZeroUsize,
    ) -> Self {
        Self {
            sessions,
            branches_per_session,
            checkpoints,
            objects,
            object_bytes,
            page_size,
            feed: MemoryFeedLimits::STANDARD,
        }
    }

    pub(crate) const fn feed_limits(self) -> MemoryFeedLimits {
        self.feed
    }

    /// Replaces the per-session feed retention bounds.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub const fn with_feed_limits(mut self, feed: MemoryFeedLimits) -> Self {
        self.feed = feed;
        self
    }

    /// Returns the retained-session bound.
    #[must_use]
    pub const fn max_sessions(self) -> NonZeroUsize {
        self.sessions
    }

    /// Returns the per-session branch bound.
    #[must_use]
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn max_branches_per_session(self) -> NonZeroUsize {
        self.branches_per_session
    }

    /// Returns the retained-checkpoint bound.
    #[must_use]
    pub const fn max_checkpoints(self) -> NonZeroUsize {
        self.checkpoints
    }

    /// Returns the unique-object bound.
    #[must_use]
    pub const fn max_objects(self) -> NonZeroUsize {
        self.objects
    }

    /// Returns the aggregate unique-object byte bound.
    #[must_use]
    pub const fn max_object_bytes(self) -> NonZeroUsize {
        self.object_bytes
    }

    /// Returns the listing page-size bound.
    #[must_use]
    pub const fn max_page_size(self) -> NonZeroUsize {
        self.page_size
    }
}

/// Retention bounds of each session's feed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryFeedLimits {
    records: u64,
    bytes: u64,
    trim_batch: NonZeroUsize,
}

impl Default for MemoryFeedLimits {
    fn default() -> Self {
        Self::STANDARD
    }
}

impl MemoryFeedLimits {
    /// The bounds of spec 01 §5.11.
    pub const STANDARD: Self = Self {
        records: MAX_FEED_RECORDS_PER_SESSION,
        bytes: MAX_FEED_BYTES_PER_SESSION,
        trim_batch: nonzero(MAX_FEED_TRIM_BATCH),
    };

    /// Creates explicit per-session retention bounds and a trim batch size.
    /// Production stores use the defaults; smaller bounds exist so tests can
    /// reach them.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub const fn new(records: u64, bytes: u64, trim_batch: NonZeroUsize) -> Self {
        Self {
            records,
            bytes,
            trim_batch,
        }
    }

    /// The most records one trim transaction deletes.
    pub(crate) const fn trim_batch(self) -> NonZeroUsize {
        self.trim_batch
    }

    /// The retained counts a session over a bound trims down to: seven
    /// eighths of each exceeded bound, `u64::MAX` for one not exceeded.
    /// `None` when neither is exceeded.
    pub(crate) fn trim_target(self, records: u64, bytes: u64) -> Option<(u64, u64)> {
        let over_records = records > self.records;
        let over_bytes = bytes > self.bytes;
        (over_records || over_bytes).then(|| {
            (
                if over_records {
                    self.records / 8 * 7
                } else {
                    u64::MAX
                },
                if over_bytes {
                    self.bytes / 8 * 7
                } else {
                    u64::MAX
                },
            )
        })
    }
}

/// Encodes one feed record, refusing one above the record bound as a typed
/// capacity error.
pub(crate) fn encode_feed_record(record: &FeedRecord) -> Result<Vec<u8>, SessionStoreError> {
    match record.encode() {
        Ok(bytes) => Ok(bytes),
        Err(plakous_agent::internal::FeedCodecError::RecordTooLarge { bytes }) => {
            Err(SessionStoreError::capacity(
                StoreCapacityBound::FeedRecordBytes,
                u64::try_from(bytes).unwrap_or(u64::MAX),
                u64::try_from(MAX_FEED_RECORD_BYTES).unwrap_or(u64::MAX),
            ))
        }
        Err(_) => Err(SessionStoreError::corrupt()),
    }
}

pub(crate) fn sample_clock(
    clock: &dyn LeaseClock,
    domain: LeaseDomain,
) -> Result<LeaseInstant, SessionStoreError> {
    let now = clock.now()?;
    if now.domain() != domain {
        return Err(SessionStoreError::LeaseDomainMismatch);
    }
    Ok(now)
}

pub(crate) fn require_lease_domain(
    lease: &BranchLease,
    now: LeaseInstant,
) -> Result<(), SessionStoreError> {
    if lease.expires_at().domain().epoch() != now.domain().epoch() {
        return Err(SessionStoreError::FenceSuperseded);
    }
    lease.expires_at().same_domain_cmp(now)?;
    Ok(())
}

pub(crate) fn expiry(
    now: LeaseInstant,
    seconds: NonZeroU64,
) -> Result<LeaseInstant, SessionStoreError> {
    now.checked_add_seconds(seconds.get())
}

pub(crate) fn expired(lease: &BranchLease, now: LeaseInstant) -> Result<bool, SessionStoreError> {
    if lease.expires_at().domain().epoch() != now.domain().epoch() {
        return Ok(true);
    }
    Ok(now.same_domain_cmp(lease.expires_at())? != std::cmp::Ordering::Less)
}

const fn nonzero(value: usize) -> NonZeroUsize {
    match NonZeroUsize::new(value) {
        Some(value) => value,
        None => panic!("store default bounds are nonzero"),
    }
}
