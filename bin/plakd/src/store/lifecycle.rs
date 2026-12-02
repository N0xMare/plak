//! Operator metadata is independent of resident runtime-record projections.

use rusqlite::OptionalExtension as _;

use crate::commands::session::lifecycle::{LifecycleError, LifecycleRefusal};
use crate::hosted::error::CliFailure;

use super::ProductStore;

#[cfg(test)]
pub(crate) fn crash_cut(point: &str) {
    if std::env::var("PLAK_LIFECYCLE_CRASH_CUT").as_deref() == Ok(point) {
        std::process::exit(91);
    }
}

#[cfg(test)]
fn commit_pause_fixture() -> Result<(), LifecycleError> {
    if std::env::var("PLAK_LIFECYCLE_RENEWAL_LOSS_AT").as_deref() == Ok("commit") {
        let path = std::env::var("PLAK_LIFECYCLE_RENEWAL_LOSS_FILE")
            .map_err(|error| CliFailure::new(error.to_string()))?;
        std::fs::write(path, b"renewal failed")
            .map_err(|error| CliFailure::new(error.to_string()))?;
    }
    if let Ok(milliseconds) = std::env::var("PLAK_LIFECYCLE_COMMIT_PAUSE_MS") {
        let milliseconds = milliseconds
            .parse::<u64>()
            .map_err(|_| CliFailure::new("invalid commit pause fixture"))?;
        std::thread::sleep(std::time::Duration::from_millis(milliseconds));
    }
    Ok(())
}

pub(super) fn admit_work(
    connection: &rusqlite::Connection,
    id: &str,
) -> Result<(), super::RecordStoreError> {
    let archived: bool = connection
        .query_row("SELECT archived FROM sessions WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .map_err(|error| super::write_error(error, "could not read session admission"))?;
    if archived {
        return Err("session_archived: unarchive this session before admitting work".into());
    }
    Ok(())
}

impl ProductStore {
    pub(super) fn load_admission_archived(&self, id: &str) -> Result<bool, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let tx = connection
            .unchecked_transaction()
            .map_err(|_| "could not start product store read".to_owned())?;
        let (archived, operation): (bool, String) = tx
            .query_row(
                "SELECT archived,create_operation_id FROM sessions WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| "product session admission metadata is invalid".to_owned())?
            .ok_or_else(|| "session not found".to_owned())?;
        super::validate_create_binding(&tx, id, &operation)?;
        let identities = super::query_collect(
            &tx,
            "SELECT item_id,revision,submitted_at FROM queue_items WHERE session_id=?1 ORDER BY position",
            id,
            |row| {
                super::from_i64(row.get(1)?)?;
                super::from_i64(row.get(2)?)?;
                row.get::<_, String>(0)
            },
        )?;
        for item in identities {
            super::validate_queue_binding(&tx, id, &item)?;
        }
        tx.commit()
            .map_err(|_| "could not finish product store read".to_owned())?;
        Ok(archived)
    }

    pub(crate) fn lifecycle_metadata(
        &self,
        id: &str,
    ) -> Result<(Option<String>, bool), LifecycleError> {
        let writer = self.connection.clone();
        let connection = writer.lock().map_err(CliFailure::new)?;
        connection
            .query_row(
                "SELECT title_override,archived FROM sessions WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| CliFailure::new(error.to_string()))?
            .ok_or(LifecycleError::Refused(LifecycleRefusal::NotFound))
    }

    pub(crate) fn set_title_override(
        &mut self,
        id: &str,
        title: Option<&str>,
    ) -> Result<Option<String>, LifecycleError> {
        self.write_lifecycle(id, title, None, false, &|| Ok(()))
    }

    pub(crate) fn set_archived(&mut self, id: &str, archived: bool) -> Result<(), LifecycleError> {
        self.write_lifecycle(id, None, Some(archived), false, &|| Ok(()))
            .map(|_| ())
    }

    pub(crate) fn set_archived_checked(
        &mut self,
        id: &str,
        archived: bool,
        verify: &dyn Fn() -> Result<(), LifecycleError>,
    ) -> Result<(), LifecycleError> {
        self.write_lifecycle(id, None, Some(archived), true, verify)
            .map(|_| ())
    }

    fn write_lifecycle(
        &mut self,
        id: &str,
        title: Option<&str>,
        archived: Option<bool>,
        guard_work: bool,
        verify: &dyn Fn() -> Result<(), LifecycleError>,
    ) -> Result<Option<String>, LifecycleError> {
        let writer = self.connection.clone();
        let mut connection = writer.lock().map_err(CliFailure::new)?;
        connection.durability(true).map_err(CliFailure::new)?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| CliFailure::new(error.to_string()))?;
        let revision: Option<i64> = transaction
            .query_row("SELECT revision FROM sessions WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| CliFailure::new(error.to_string()))?;
        let revision = revision.ok_or(LifecycleError::Refused(LifecycleRefusal::NotFound))?;
        if guard_work && archived == Some(true) {
            refuse_pending_work(&transaction, &mut self.verified_submissions, id)?;
        }
        // Runtime CAS revisions fence runtime projections, not these disjoint
        // operator columns. Keeping that token avoids aborting a busy turn's
        // next save; every runtime UPDATE deliberately excludes both columns.
        let changed = match archived {
            Some(archived) => transaction.execute(
                "UPDATE sessions SET archived=?2 WHERE id=?1 AND revision=?3",
                (id, archived, revision),
            ),
            None => transaction.execute(
                "UPDATE sessions SET title_override=?2 WHERE id=?1 AND revision=?3",
                (id, title, revision),
            ),
        }
        .map_err(|error| CliFailure::new(error.to_string()))?;
        if changed != 1 {
            return Err(CliFailure::new("session changed concurrently").into());
        }
        #[cfg(test)]
        crash_cut("metadata_before_commit");
        #[cfg(test)]
        commit_pause_fixture()?;
        let title = transaction
            .query_row(
                "SELECT COALESCE(title_override,title) FROM sessions WHERE id=?1",
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(|error| CliFailure::new(error.to_string()))?;
        verify()?;
        transaction
            .commit()
            .map_err(|error| CliFailure::new(error.to_string()))?;
        #[cfg(test)]
        crash_cut("metadata_after_commit");
        drop(connection);
        self.session_changed(id);
        Ok(title)
    }
}

fn refuse_pending_work(
    connection: &rusqlite::Connection,
    verified: &mut super::views::VerifiedSubmissions,
    id: &str,
) -> Result<(), LifecycleError> {
    let intents = super::views::intents_of(connection, verified, id).map_err(CliFailure::new)?;
    let views = super::views::views_of(connection, id)
        .map_err(CliFailure::new)?
        .unwrap_or_else(crate::hosted::sessions::projector::SessionViews::empty);
    let commands = crate::hosted::sessions::QueueCommands::from_join(&intents, Some(&views));
    let queued = super::load_queue(connection, id)
        .map_err(CliFailure::new)?
        .iter()
        .any(|item| !commands.is_consumed(item));
    let standing = crate::hosted::runtime::root_standing_from_intents(&intents, &views);
    if standing.is_continuing() || queued || commands.has_pending() {
        return Err(LifecycleError::Refused(LifecycleRefusal::Busy {
            turn: true,
            children: Vec::new(),
            children_truncated: false,
            processes: Vec::new(),
            processes_truncated: false,
            state_unknown: false,
        }));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "lifecycle store contract tests")]
mod tests {
    use super::*;
    use crate::home::paths::PlakPaths;
    use crate::store::sessions::SessionRecord;

    #[test]
    fn admission_validates_identity_without_reading_collection_payloads() {
        use crate::hosted::sessions::{NoticeScope, QueueItem, TranscriptRow};

        let (_home, paths) = PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut record = SessionRecord::new(paths.home().to_owned());
        record.pending_queue.push(QueueItem::new("queued"));
        record.record_prompt("remembered prompt".into());
        record.record_notice(TranscriptRow::info(NoticeScope::Session, "notice"));
        store.commit(&mut record).unwrap();
        store
            .connection.lock().unwrap()
            .execute(
                r#"UPDATE operator_notices SET row='{"kind":"invalid_fixture"}' WHERE session_id=?1"#,
                [&record.id],
            )
            .unwrap();
        store
            .connection
            .lock()
            .unwrap()
            .execute(
                "UPDATE prompt_history SET prompt=CAST(x'FF' AS TEXT) WHERE session_id=?1",
                [&record.id],
            )
            .unwrap();
        assert!(
            super::super::load_prompt_history(&store.connection.lock().unwrap(), &record.id)
                .is_err()
        );
        store.baselines.clear();
        assert!(
            store.load(&record.id).is_err(),
            "a full load decodes the notice"
        );
        assert!(!store.load_admission_archived(&record.id).unwrap());
        assert!(store.baselines.is_empty());
        store.set_archived(&record.id, true).unwrap();
        assert!(store.load_admission_archived(&record.id).unwrap());
        assert!(admit_work(&store.connection.lock().unwrap(), &record.id).is_err());
        store
            .connection
            .lock()
            .unwrap()
            .execute(
                "UPDATE identity_bindings SET binding_digest='contradiction' WHERE identity=?1",
                [&record.pending_queue[0].id],
            )
            .unwrap();
        assert_eq!(
            store.load_admission_archived(&record.id).unwrap_err(),
            "active queue identity contradicts global registry"
        );
    }

    #[test]
    fn lifecycle_metadata_transaction_refuses_pending_work() {
        use crate::hosted::sessions::projector::{
            RootInterrupt, RootInterruptCause, RootLossIntent, RootStopAnchor,
        };
        for queued in [false, true] {
            let (_temporary, paths) = PlakPaths::isolated_test_home();
            let mut store = ProductStore::open(&paths).unwrap();
            let mut record = SessionRecord::new(paths.home().to_owned());
            if queued {
                record
                    .pending_queue
                    .push(crate::hosted::sessions::QueueItem::new("queued"));
            }
            store.commit(&mut record).unwrap();
            if !queued {
                store
                    .write_root_loss_at_cursor(
                        &record.id,
                        &RootLossIntent::Interrupt(RootInterrupt {
                            anchor: RootStopAnchor::Turn {
                                turn_id: "handoff-turn".into(),
                            },
                            cause: RootInterruptCause::Handoff,
                        }),
                    )
                    .unwrap();
            }
            assert!(matches!(
                store.set_archived_checked(&record.id, true, &|| Ok(())),
                Err(LifecycleError::Refused(LifecycleRefusal::Busy {
                    turn: true,
                    ..
                }))
            ));
            assert!(!store.lifecycle_metadata(&record.id).unwrap().1);
        }
    }

    #[test]
    fn archived_read_only_inspection_never_reads_runtime_or_drains_work() {
        let (_home, paths) = PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut record = SessionRecord::new(paths.home().to_owned());
        record.archived = true;
        record.title = Some("generated".into());
        record.title_override = Some("operator".into());
        record
            .pending_queue
            .push(crate::store::sessions::QueueItem::new("do not run"));
        store.commit(&mut record).unwrap();
        let revision = record.store_revision;
        std::fs::write(paths.runtime_database(), b"deliberately unreadable runtime").unwrap();
        let inspected = ProductStore::inspect_session_read_only(&paths, &record.id).unwrap();
        assert!(inspected.archived);
        assert_eq!(inspected.title_override.as_deref(), Some("operator"));
        assert_eq!(inspected.pending_queue, record.pending_queue);
        assert_eq!(inspected.store_revision, revision);
        assert_eq!(
            std::fs::read(paths.runtime_database()).unwrap(),
            b"deliberately unreadable runtime"
        );
    }

    #[test]
    fn concurrent_renames_and_resident_save_share_the_revision_fence() {
        let (_home, paths) = PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut resident = SessionRecord::new(paths.home().to_owned());
        store.commit(&mut resident).unwrap();
        let before_revision = resident.store_revision;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let writers: Vec<_> = ["first label", "second label"]
            .into_iter()
            .map(|title| {
                let paths = paths.clone();
                let id = resident.id.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut store = ProductStore::open(&paths).unwrap();
                    barrier.wait();
                    store.set_title_override(&id, Some(title)).unwrap();
                })
            })
            .collect();
        barrier.wait();
        resident.title = Some("resident generated title".into());
        store.commit(&mut resident).unwrap();
        for writer in writers {
            writer.join().unwrap();
        }
        let loaded = store.load(&resident.id).unwrap();
        assert_eq!(loaded.store_revision, before_revision + 1);
        assert_eq!(loaded.title.as_deref(), Some("resident generated title"));
        assert!(matches!(
            loaded.title_override.as_deref(),
            Some("first label" | "second label")
        ));
    }

    #[test]
    fn metadata_survives_stale_resident_projection_and_restart() {
        let (_home, paths) = PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut record = SessionRecord::new(paths.home().to_owned());
        store.commit(&mut record).unwrap();
        let mut metadata = ProductStore::open(&paths).unwrap();
        let busy_revision = record.store_revision;
        metadata
            .set_title_override(&record.id, Some("chosen"))
            .unwrap();
        assert_eq!(
            store.load(&record.id).unwrap().store_revision,
            busy_revision
        );
        metadata.set_archived(&record.id, true).unwrap();
        record.title = Some("generated during turn".into());
        store.commit(&mut record).unwrap();
        assert_eq!(record.title_override.as_deref(), Some("chosen"));
        assert!(record.archived);
        drop(store);
        drop(metadata);
        let mut store = ProductStore::open(&paths).unwrap();
        let loaded = store.load(&record.id).unwrap();
        assert_eq!(loaded.title_override.as_deref(), Some("chosen"));
        assert!(loaded.archived);
        assert!(admit_work(&store.connection.lock().unwrap(), &record.id).is_err());
        store.set_archived(&record.id, false).unwrap();
        admit_work(&store.connection.lock().unwrap(), &record.id).unwrap();
    }

    #[test]
    fn directory_archive_filter_precedes_row_limit() {
        let (_home, paths) = PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut visible = SessionRecord::new(paths.home().to_owned());
        visible.updated_at_unix = 1;
        store.commit(&mut visible).unwrap();
        for _ in 0..super::super::directory::MAX_DIRECTORY_ROWS {
            let mut hidden = SessionRecord::new(paths.home().to_owned());
            hidden.archived = true;
            store.commit(&mut hidden).unwrap();
        }
        assert_eq!(
            store
                .directory(None)
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [visible.id]
        );
    }

    #[test]
    fn lifecycle_crash_worker() {
        let Ok(home) = std::env::var("PLAK_LIFECYCLE_CRASH_HOME") else {
            return;
        };
        let paths = PlakPaths::explicit(home.into());
        let id = std::env::var("PLAK_LIFECYCLE_CRASH_SESSION").unwrap();
        let operation = std::env::var("PLAK_LIFECYCLE_CRASH_OPERATION").unwrap();
        let mut store = ProductStore::open(&paths).unwrap();
        match operation.as_str() {
            "rename" => {
                store
                    .set_title_override(&id, Some("committed title"))
                    .unwrap();
            }
            "archive" => store.set_archived(&id, true).unwrap(),
            "delete" => {
                let revision = store.load(&id).unwrap().store_revision;
                store.delete_session(&id, revision).unwrap();
            }
            _ => panic!("unknown crash operation"),
        }
        panic!("crash hook did not run");
    }

    #[test]
    fn lifecycle_commit_crash_cuts_reopen_exactly_before_or_after() {
        for operation in ["rename", "archive", "delete"] {
            for after in [false, true] {
                let (_home, paths) = PlakPaths::isolated_test_home();
                let mut store = ProductStore::open(&paths).unwrap();
                let mut record = SessionRecord::new(paths.home().to_owned());
                store.commit(&mut record).unwrap();
                drop(store);
                let point = match (operation, after) {
                    ("delete", false) => "delete_before_commit",
                    ("delete", true) => "delete_after_commit",
                    (_, false) => "metadata_before_commit",
                    (_, true) => "metadata_after_commit",
                };
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "store::lifecycle::tests::lifecycle_crash_worker",
                        "--nocapture",
                    ])
                    .env("PLAK_LIFECYCLE_CRASH_HOME", paths.home())
                    .env("PLAK_LIFECYCLE_CRASH_SESSION", &record.id)
                    .env("PLAK_LIFECYCLE_CRASH_OPERATION", operation)
                    .env("PLAK_LIFECYCLE_CRASH_CUT", point)
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(91),
                    "{}",
                    String::from_utf8_lossy(&output.stdout)
                );
                let mut store = ProductStore::open(&paths).unwrap();
                let loaded = store.load(&record.id);
                if operation == "delete" && after {
                    assert!(loaded.is_err());
                    continue;
                }
                let loaded = loaded.unwrap();
                assert_eq!(
                    loaded.title_override.as_deref(),
                    (operation == "rename" && after).then_some("committed title")
                );
                assert_eq!(loaded.archived, operation == "archive" && after);
            }
        }
    }
}
