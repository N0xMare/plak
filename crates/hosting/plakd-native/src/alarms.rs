//! Durable in-process alarm wheel for `Home`, `Tree`, and `Line` actors.
//!
//! On host boot, [`AlarmWheel::scan_persisted`] inspects every persisted
//! `Tree` and `Line` SQLite store read-only via [`ActorStoreManager`] so any
//! durable timers, unacknowledged outbound frames, owed directory
//! publications, or unfinished deletions are armed immediately without forcing
//! every cold actor open at startup. Whenever any active actor updates its
//! alarm, the wheel adjusts its wakeup timer and dispatches an alarm message
//! to the owning actor shard when due.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use tokio::sync::{Notify, watch};

use crate::storage::{ActorStoreManager, StorageError};

/// Target actor for a scheduled durable alarm.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ActorTarget {
    /// Singleton Home actor.
    Home,
    /// Tree actor identified by its validated `tree_id` (without `tree:` prefix).
    Tree(String),
    /// Line actor identified by its validated `line_id` (without `line:` prefix).
    Line(String),
}

/// Default retry backoff in milliseconds when an alarm cannot be dispatched
/// immediately (for example, because the target actor mailbox is full).
pub const DEFAULT_ALARM_RETRY_MS: i64 = 1_000;

/// How long the wheel sleeps before it looks at the wall clock again: a timer
/// stands still while the machine sleeps, and deadlines do not.
const LONGEST_SLEEP: Duration = Duration::from_secs(30);

/// Shared alarm wheel tracking the earliest pending deadline per actor.
pub struct AlarmWheel {
    deadlines: Mutex<BTreeMap<ActorTarget, i64>>,
    notify: Notify,
    retry_ms: i64,
}

impl Default for AlarmWheel {
    fn default() -> Self {
        Self::new()
    }
}

impl AlarmWheel {
    /// Creates an empty alarm wheel with [`DEFAULT_ALARM_RETRY_MS`] retry backoff.
    #[must_use]
    pub fn new() -> Self {
        Self::with_retry_ms(DEFAULT_ALARM_RETRY_MS)
    }

    /// Creates an empty alarm wheel with an explicit retry backoff in milliseconds.
    #[must_use]
    pub fn with_retry_ms(retry_ms: i64) -> Self {
        Self {
            deadlines: Mutex::new(BTreeMap::new()),
            notify: Notify::new(),
            retry_ms: retry_ms.max(1),
        }
    }

    /// Reads the currently scheduled Unix-millisecond deadline for `target`.
    pub fn get_alarm(&self, target: &ActorTarget) -> Option<i64> {
        self.deadlines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(target)
            .copied()
    }

    /// Sets (`Some(at_ms)`) or clears (`None`) the alarm for `target`.
    pub fn set_alarm(&self, target: ActorTarget, at_ms: Option<i64>) {
        let changed = {
            let mut map = self
                .deadlines
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match at_ms {
                Some(at) => map.insert(target, at) != Some(at),
                None => map.remove(&target).is_some(),
            }
        };
        if changed {
            self.notify.notify_one();
        }
    }

    /// Arms `target` for `at_ms` only if no alarm exists or `at_ms` is earlier.
    pub fn arm_earliest(&self, target: ActorTarget, at_ms: i64) {
        let changed = {
            let mut map = self
                .deadlines
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match map.get_mut(&target) {
                Some(existing) if *existing <= at_ms => false,
                Some(existing) => {
                    *existing = at_ms;
                    true
                }
                None => {
                    map.insert(target, at_ms);
                    true
                }
            }
        };
        if changed {
            self.notify.notify_one();
        }
    }

    /// Number of currently armed actor deadlines.
    pub fn len(&self) -> usize {
        self.deadlines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// True when no alarms are armed.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Scans persisted `Tree` and `Line` stores read-only at boot and arms any
    /// durable alarms found. Returns the number of alarms armed.
    ///
    /// `Home` is admitted unconditionally at boot and publishes its own alarm
    /// via `HomeActor::publish_alarm`.
    pub fn scan_persisted(
        &self,
        stores: &ActorStoreManager,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        let persisted = stores.list_persisted_actors()?;
        let mut armed = 0_usize;

        for tree_id in persisted.trees {
            let path = stores.tree_db_path(&tree_id)?;
            if let Some(deadline) = probe_tree_next_alarm(&path, now_ms) {
                self.arm_earliest(ActorTarget::Tree(tree_id), deadline);
                armed += 1;
            }
        }

        for line_id in persisted.lines {
            let path = stores.line_db_path(&line_id)?;
            if path.exists()
                && let Some(deadline) = probe_line_next_alarm(&path, now_ms)
            {
                self.arm_earliest(ActorTarget::Line(line_id), deadline);
                armed += 1;
            }
        }

        Ok(armed)
    }

    /// Drains all alarms whose deadline is `<= now_ms` and returns `(due, next_deadline)`.
    fn take_due(&self, now_ms: i64) -> (Vec<ActorTarget>, Option<i64>) {
        let mut map = self
            .deadlines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut due = Vec::new();
        let mut next: Option<i64> = None;
        for (target, &deadline) in &*map {
            if deadline <= now_ms {
                due.push(target.clone());
            } else {
                next = Some(next.map_or(deadline, |cur| cur.min(deadline)));
            }
        }
        for target in &due {
            map.remove(target);
        }
        (due, next)
    }

    /// Runs the wheel loop until `shutdown` signals `true`, calling `fire` for
    /// every actor whose deadline becomes due.
    ///
    /// `fire` returns `true` when the alarm was accepted (or the target is
    /// shutting down) and `false` when dispatch was backpressured (e.g. a full
    /// mailbox), in which case the wheel automatically re-arms the alarm after
    /// its retry backoff so durable alarms are never dropped.
    pub async fn run<F>(self: Arc<Self>, mut fire: F, mut shutdown: watch::Receiver<bool>)
    where
        F: FnMut(ActorTarget) -> bool + Send + 'static,
    {
        loop {
            if *shutdown.borrow() {
                break;
            }
            let now = now_unix_ms();
            let (due, mut next) = self.take_due(now);
            for target in due {
                if !fire(target.clone()) {
                    let retry_at = now_unix_ms().saturating_add(self.retry_ms);
                    self.arm_earliest(target, retry_at);
                    next = Some(next.map_or(retry_at, |cur| cur.min(retry_at)));
                }
            }

            if *shutdown.borrow() {
                break;
            }
            match next {
                Some(deadline) => {
                    let wait_ms = deadline.saturating_sub(now_unix_ms()).max(0);
                    let wait = Duration::from_millis(u64::try_from(wait_ms).unwrap_or(u64::MAX))
                        .min(LONGEST_SLEEP);
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = self.notify.notified() => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                    }
                }
                None => {
                    tokio::select! {
                        () = self.notify.notified() => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Current Unix wall-clock time in milliseconds.
pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Inspects a persisted Tree SQLite store read-only for any durable alarm,
/// unacknowledged outbox frame, owed directory publication, or pending erase.
fn probe_tree_next_alarm(path: &Path, now_ms: i64) -> Option<i64> {
    let conn = open_ro(path)?;
    let mut earliest = query_protocol_alarm(&conn, now_ms);

    if has_table(&conn, "tree_publication_owed")
        && let Ok(due_at) = conn.query_row(
            "SELECT due_at FROM tree_publication_owed WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
    {
        earliest = Some(earliest.map_or(due_at, |cur| cur.min(due_at)));
    }

    if has_table(&conn, "coordinator_tree")
        && let Ok(deleted) = conn.query_row(
            "SELECT deleted FROM coordinator_tree WHERE singleton = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        && deleted == "yes"
    {
        earliest = Some(earliest.map_or(now_ms, |cur| cur.min(now_ms)));
    }

    earliest
}

/// Inspects a persisted Line SQLite store read-only for any durable alarm,
/// unacknowledged outbox frame, or unsettled work requiring a drive wakeup.
fn probe_line_next_alarm(path: &Path, now_ms: i64) -> Option<i64> {
    let conn = open_ro(path)?;
    let mut earliest = query_protocol_alarm(&conn, now_ms);

    if has_table(&conn, "line_turn")
        && let Ok(unsettled) = conn.query_row(
            "SELECT 1 FROM line_turn WHERE settled = 0 LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        && unsettled != 0
    {
        earliest = Some(earliest.map_or(now_ms, |cur| cur.min(now_ms)));
    }

    if has_table(&conn, "line_compact")
        && let Ok(pending) = conn.query_row(
            "SELECT 1 FROM line_compact WHERE outcome IS NULL LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        && pending != 0
    {
        earliest = Some(earliest.map_or(now_ms, |cur| cur.min(now_ms)));
    }

    earliest
}

fn open_ro(path: &Path) -> Option<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(1_000));
    Some(conn)
}

fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .is_ok()
}

fn query_protocol_alarm(conn: &Connection, now_ms: i64) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    if has_table(conn, "object_protocol_timer")
        && let Ok(Some(deadline)) = conn.query_row(
            "SELECT MIN(deadline) FROM object_protocol_timer",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
    {
        earliest = Some(deadline);
    }
    if has_table(conn, "object_protocol_outbound")
        && let Ok(pending) = conn.query_row(
            "SELECT 1 FROM object_protocol_outbound WHERE ack < last_seq LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        && pending != 0
    {
        earliest = Some(earliest.map_or(now_ms, |cur| cur.min(now_ms)));
    }
    earliest
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use plakd_core::sql::{Bind, Database as _, Sql as _};
    use tokio::sync::mpsc;

    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, canonical)
    }

    #[tokio::test]
    async fn wheel_fires_earliest_due_alarm_and_respects_updates() {
        let wheel = Arc::new(AlarmWheel::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (fired_tx, mut fired_rx) = mpsc::unbounded_channel();

        let driver = tokio::spawn(Arc::clone(&wheel).run(
            move |target| {
                let _ = fired_tx.send(target);
                true
            },
            shutdown_rx,
        ));

        let now = now_unix_ms();
        wheel.set_alarm(ActorTarget::Tree("t-late".to_owned()), Some(now + 60_000));
        wheel.set_alarm(ActorTarget::Line("l-soon".to_owned()), Some(now + 40));
        // Shorten t-late ahead of l-soon via arm_earliest.
        wheel.arm_earliest(ActorTarget::Tree("t-late".to_owned()), now + 15);

        let first = tokio::time::timeout(Duration::from_secs(2), fired_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, ActorTarget::Tree("t-late".to_owned()));

        let second = tokio::time::timeout(Duration::from_secs(2), fired_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, ActorTarget::Line("l-soon".to_owned()));

        assert!(wheel.is_empty());
        let _ = shutdown_tx.send(true);
        driver.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_alarm_that_came_due_while_the_machine_slept_fires_soon_after() {
        let wheel = Arc::new(AlarmWheel::new());
        let (_shutdown, shutdown) = watch::channel(false);
        let (fired_tx, mut fired) = mpsc::unbounded_channel();
        let target = ActorTarget::Tree("t".to_owned());
        let hours = now_unix_ms() + 5 * 3_600_000;
        wheel.set_alarm(target.clone(), Some(hours));
        tokio::spawn(Arc::clone(&wheel).run(move |target| fired_tx.send(target).is_ok(), shutdown));
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Timers stand still while a machine sleeps, so only the wall clock
        // passed the deadline. Nothing tells the wheel.
        wheel.deadlines.lock().unwrap().insert(target.clone(), 0);
        let fired = tokio::time::timeout(Duration::from_secs(60), fired.recv()).await;
        assert_eq!(fired, Ok(Some(target)));
    }

    #[test]
    fn scans_persisted_tree_and_line_alarms_read_only() {
        let (_dir, root) = private_tempdir();
        let stores = ActorStoreManager::new(root.join("state")).unwrap();

        let tree_db = stores.open_tree("tree-1").unwrap();
        tree_db
            .transaction::<_, plakd_core::sql::Error>(|tx| {
                tx.run(
                    "CREATE TABLE object_protocol_timer(
                        kind TEXT NOT NULL, key TEXT NOT NULL, generation BLOB NOT NULL,
                        deadline INTEGER NOT NULL, seq INTEGER, PRIMARY KEY(kind, key)
                    ) WITHOUT ROWID",
                    &[],
                )?;
                tx.run(
                    "INSERT INTO object_protocol_timer VALUES('local', 'k', ?1, ?2, NULL)",
                    &[Bind::U64(1), Bind::I64(5_000)],
                )?;
                Ok(())
            })
            .unwrap();
        drop(tree_db);

        let line_db = stores.open_line_state("line-1").unwrap();
        line_db
            .transaction::<_, plakd_core::sql::Error>(|tx| {
                tx.run(
                    "CREATE TABLE object_protocol_outbound(
                        dst TEXT PRIMARY KEY, ack INTEGER NOT NULL, last_seq INTEGER NOT NULL
                    )",
                    &[],
                )?;
                tx.run(
                    "INSERT INTO object_protocol_outbound VALUES('tree:tree-1', 0, 1)",
                    &[],
                )?;
                Ok(())
            })
            .unwrap();
        drop(line_db);

        let wheel = AlarmWheel::new();
        let count = wheel.scan_persisted(&stores, 10_000).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            wheel.get_alarm(&ActorTarget::Tree("tree-1".to_owned())),
            Some(5_000)
        );
        assert_eq!(
            wheel.get_alarm(&ActorTarget::Line("line-1".to_owned())),
            Some(10_000)
        );
    }

    #[tokio::test]
    async fn wheel_rearms_and_retries_when_fire_reports_backpressure() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let wheel = Arc::new(AlarmWheel::with_retry_ms(20));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let attempts = Arc::new(AtomicUsize::new(0));
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();

        let attempts_cb = Arc::clone(&attempts);
        let driver = tokio::spawn(Arc::clone(&wheel).run(
            move |target| {
                let n = attempts_cb.fetch_add(1, Ordering::AcqRel) + 1;
                if n < 3 {
                    false
                } else {
                    let _ = done_tx.send(target);
                    true
                }
            },
            shutdown_rx,
        ));

        let now = now_unix_ms();
        wheel.set_alarm(ActorTarget::Tree("t-busy".to_owned()), Some(now + 5));

        let delivered = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered, ActorTarget::Tree("t-busy".to_owned()));
        assert_eq!(attempts.load(Ordering::Acquire), 3);
        assert!(wheel.is_empty());

        let _ = shutdown_tx.send(true);
        driver.await.unwrap();
    }

    #[test]
    fn scans_deleted_text_yes_tree_and_ignores_deleted_no_tree() {
        let (_dir, root) = private_tempdir();
        let stores = ActorStoreManager::new(root.join("state")).unwrap();

        let deleted_tree = stores.open_tree("tree-deleted").unwrap();
        deleted_tree
            .transaction::<_, plakd_core::sql::Error>(|tx| {
                tx.run(
                    "CREATE TABLE coordinator_tree(
                        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                        deleted TEXT NOT NULL CHECK(deleted IN('no','yes'))
                    )",
                    &[],
                )?;
                tx.run("INSERT INTO coordinator_tree VALUES(1, 'yes')", &[])?;
                Ok(())
            })
            .unwrap();
        drop(deleted_tree);

        let live_tree = stores.open_tree("tree-live").unwrap();
        live_tree
            .transaction::<_, plakd_core::sql::Error>(|tx| {
                tx.run(
                    "CREATE TABLE coordinator_tree(
                        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                        deleted TEXT NOT NULL CHECK(deleted IN('no','yes'))
                    )",
                    &[],
                )?;
                tx.run("INSERT INTO coordinator_tree VALUES(1, 'no')", &[])?;
                Ok(())
            })
            .unwrap();
        drop(live_tree);

        let wheel = AlarmWheel::new();
        let count = wheel.scan_persisted(&stores, 12_345).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            wheel.get_alarm(&ActorTarget::Tree("tree-deleted".to_owned())),
            Some(12_345)
        );
        assert_eq!(
            wheel.get_alarm(&ActorTarget::Tree("tree-live".to_owned())),
            None
        );
    }
}
