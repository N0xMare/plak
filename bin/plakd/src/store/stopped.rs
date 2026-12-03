//! SQLite inspection of checkpointed images under host and writer exclusion.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::{CliFailure, CliResult};

pub(crate) fn open(database: &Path) -> CliResult<Connection> {
    if !std::fs::symlink_metadata(database).is_ok_and(|metadata| metadata.is_file()) {
        return Err(CliFailure::new(
            "verification database is missing or not a regular file",
        ));
    }
    // Immutable does not consult a journal. Refuse even empty sidecars so
    // verification cannot mistake a partially inspected image for the seal.
    for extension in ["sqlite3-wal", "sqlite3-shm", "sqlite3-journal"] {
        if !matches!(std::fs::symlink_metadata(database.with_extension(extension)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(CliFailure::new(
                "verification requires checkpointed stores without SQLite sidecars",
            ));
        }
    }
    let mut uri = url::Url::from_file_path(database)
        .map_err(|()| CliFailure::new("could not form a stopped database inspection URI"))?;
    uri.query_pairs_mut().append_pair("immutable", "1");
    Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|_| CliFailure::new("could not inspect the stopped database"))
}
