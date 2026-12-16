//! The composition a line resolved when it was first built. A line keeps it
//! for its life, so a catalog, settings or build change never changes a
//! live line's tools.
//!
//! The record is one row of a table outside the line store's revisions, as
//! the host's cell journal is: a build that does not read it ignores it. A
//! line whose session exists without a record was built before lines
//! recorded one, when `plakous-default` always resolved to Direct.

use super::super::sql::{Bind, Database, Error, Sql as _};
use crate::hosted::binding::CompositionSelection;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS line_composition(\
    singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'), \
    composition TEXT NOT NULL) STRICT";

/// The composition this line recorded, if it recorded one.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error for a record this build
/// cannot read.
pub fn pinned<D: Database>(database: &D) -> Result<Option<CompositionSelection>, Error> {
    let stored = database.transaction(|tx| {
        tx.run(TABLE, &[])?;
        tx.optional(
            "SELECT composition FROM line_composition WHERE singleton='line'",
            &[],
            |row| Ok(row.text(0)?.to_owned()),
        )
    })?;
    stored
        .map(|text| CompositionSelection::parse(&text).map_err(|_| Error::Shape))
        .transpose()
}

/// Records `composition` unless the line recorded one already, and returns
/// the recorded one.
///
/// # Errors
/// Returns a failed SQL operation.
pub fn pin<D: Database>(
    database: &D,
    composition: CompositionSelection,
) -> Result<CompositionSelection, Error> {
    database.transaction(|tx| {
        tx.run(TABLE, &[])?;
        tx.run(
            "INSERT OR IGNORE INTO line_composition VALUES('line',?1)",
            &[Bind::Text(composition.as_str())],
        )?;
        Ok::<_, Error>(())
    })?;
    pinned(database)?.ok_or(Error::Shape)
}

const DISCOVERY: &str = "CREATE TABLE IF NOT EXISTS line_discovery(\
    singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'), \
    exposure TEXT NOT NULL CHECK(exposure IN ('deferred','eager'))) STRICT";

/// Whether this line finds its optional tools through the deferred catalog,
/// recorded at its first configure that asks. A `first` configure (one that
/// records the line's composition) defers them; a line that recorded its
/// composition before it recorded this was built when every tool was
/// presented up front, and keeps them so for life, since a changed
/// presentation would refuse its session's reopen.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error for a record this build
/// cannot read.
pub fn pin_discovery<D: Database>(database: &D, first: bool) -> Result<bool, Error> {
    let exposure = if first { "deferred" } else { "eager" };
    let stored = database.transaction(|tx| {
        tx.run(DISCOVERY, &[])?;
        tx.run(
            "INSERT OR IGNORE INTO line_discovery VALUES('line',?1)",
            &[Bind::Text(exposure)],
        )?;
        tx.optional(
            "SELECT exposure FROM line_discovery WHERE singleton='line'",
            &[],
            |row| Ok(row.text(0)? == "deferred"),
        )
    })?;
    stored.ok_or(Error::Shape)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::cloud::sql::NativeDatabase;

    /// The first recorded composition stays, read back as text through the
    /// adapter that refuses raw integer cells.
    #[test]
    fn a_line_keeps_the_first_composition_it_records() -> Result<(), Box<dyn std::error::Error>> {
        let database = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        assert_eq!(pinned(&database)?, None);
        assert_eq!(
            pin(&database, CompositionSelection::Direct)?,
            CompositionSelection::Direct
        );
        assert_eq!(
            pin(&database, CompositionSelection::CodeModeJs)?,
            CompositionSelection::Direct
        );
        assert_eq!(pinned(&database)?, Some(CompositionSelection::Direct));
        Ok(())
    }

    /// A new line defers its optional tools for life; a line built before
    /// it recorded discovery keeps them eager for life.
    #[test]
    fn a_line_keeps_the_first_discovery_it_records() -> Result<(), Box<dyn std::error::Error>> {
        let fresh = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        assert!(pin_discovery(&fresh, true)?);
        assert!(pin_discovery(&fresh, false)?);
        let older = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        assert!(!pin_discovery(&older, false)?);
        assert!(!pin_discovery(&older, true)?);
        Ok(())
    }
}
