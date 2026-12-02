//! One writable SQLite connection per admitted physical product file.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};

use rusqlite::Connection;

use super::{admission::AdmissionError, schema::schema};

type ChangedRows = Mutex<BTreeSet<i64>>;
type Watchers = Arc<Mutex<Vec<Weak<ChangedRows>>>>;

#[derive(Debug)]
struct PhysicalWriter {
    connection: Mutex<WriterConnection>,
    submission_watchers: Option<Watchers>,
}

#[derive(Clone, Debug)]
pub struct SharedWriter(Arc<PhysicalWriter>);

impl SharedWriter {
    pub fn open(path: &Path) -> Result<Self, AdmissionError> {
        type Writers = BTreeMap<(u64, u64), Weak<PhysicalWriter>>;
        static WRITERS: LazyLock<Mutex<Writers>> = LazyLock::new(Mutex::default);
        let unavailable = |text: &str| AdmissionError::Unavailable(text.to_owned());
        let mut writers = WRITERS
            .lock()
            .map_err(|_| unavailable("product writer registry is poisoned"))?;
        writers.retain(|_, writer| writer.strong_count() != 0);
        let key = |metadata: std::fs::Metadata| (metadata.dev(), metadata.ino());
        if let Some(writer) = std::fs::symlink_metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|metadata| writers.get(&key(metadata)).and_then(Weak::upgrade))
        {
            let shared = Self(writer);
            let connection = shared.lock().map_err(AdmissionError::Unavailable)?;
            let tx = connection
                .unchecked_transaction()
                .map_err(|_| unavailable("could not readmit product writer"))?;
            schema().require_current(&tx)?;
            drop(tx);
            drop(connection);
            return Ok(shared);
        }
        let mut submission_watchers = None;
        let connection = schema().open_writer(path, |connection| {
            #[cfg(feature = "test-support")]
            if plakous::sessions::test_support::commit_trace::install(connection, "product")
                .map_err(|_| unavailable("could not install product commit trace"))?
            {
                return Ok(());
            }
            let watchers: Watchers = Arc::default();
            let updated = Arc::clone(&watchers);
            connection
                .update_hook(Some(move |_, database: &str, table: &str, rowid| {
                    if database == "main" && table == "submissions" {
                        updated
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .retain(|watcher| {
                                watcher.upgrade().is_some_and(|rows| {
                                    rows.lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .insert(rowid);
                                    true
                                })
                            });
                    }
                }))
                .map_err(|_| unavailable("could not track product submission changes"))?;
            submission_watchers = Some(watchers);
            Ok(())
        })?;
        let identity = std::fs::metadata(path)
            .map(key)
            .map_err(|_| unavailable("could not inspect product writer file identity"))?;
        let writer = Arc::new(PhysicalWriter {
            connection: Mutex::new(WriterConnection {
                connection,
                synchronous_full: true,
            }),
            submission_watchers,
        });
        writers.insert(identity, Arc::downgrade(&writer));
        Ok(Self(writer))
    }

    pub fn watch_submissions(&self) -> Option<Arc<ChangedRows>> {
        let watchers = self.0.submission_watchers.as_ref()?;
        let changes = Arc::default();
        let mut watchers = watchers.lock().unwrap_or_else(PoisonError::into_inner);
        watchers.retain(|watcher| watcher.strong_count() != 0);
        watchers.push(Arc::downgrade(&changes));
        Some(changes)
    }

    /// Hold through commit, never through runtime or workspace I/O.
    pub fn lock(&self) -> Result<MutexGuard<'_, WriterConnection>, String> {
        self.0
            .connection
            .lock()
            .map_err(|_| "product SQLite connection is poisoned".to_owned())
    }
}

#[derive(Debug)]
pub struct WriterConnection {
    connection: Connection,
    synchronous_full: bool,
}

impl WriterConnection {
    /// Restoring FULL also synchronizes prior NORMAL projection WAL frames.
    pub fn durability(&mut self, full: bool) -> Result<(), String> {
        if self.synchronous_full != full {
            let level = if full { "FULL" } else { "NORMAL" };
            self.connection
                .pragma_update(None, "synchronous", level)
                .map_err(|_| "could not set product store durability".to_owned())?;
            self.synchronous_full = full;
        }
        Ok(())
    }
}

impl Deref for WriterConnection {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl DerefMut for WriterConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }
}
