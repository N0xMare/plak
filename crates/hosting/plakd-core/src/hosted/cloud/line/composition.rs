//! The composition a line resolved when it was first built. A line keeps it
//! for its life, so a catalog, settings or build change never changes a
//! live line's tools.
//!
//! The record is one row of a table outside the line store's revisions, as
//! the host's cell journal is: a build that does not read it ignores it. A
//! line whose session exists without a record was built before lines
//! recorded one, when `plakous-default` always resolved to Direct.

use std::collections::BTreeMap;

use serde_json::Value;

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

/// Records `composition` and whether the line defers optional tools in one
/// transaction, keeping whichever values the line recorded first.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error for a record this build
/// cannot read.
pub fn pin_with_discovery<D: Database>(
    database: &D,
    composition: CompositionSelection,
    deferring: bool,
) -> Result<(CompositionSelection, bool), Error> {
    let exposure = if deferring { "deferred" } else { "eager" };
    let (stored_comp, stored_deferring) = database.transaction(|tx| {
        tx.run(TABLE, &[])?;
        tx.run(DISCOVERY, &[])?;
        tx.run(
            "INSERT OR IGNORE INTO line_composition VALUES('line',?1)",
            &[Bind::Text(composition.as_str())],
        )?;
        tx.run(
            "INSERT OR IGNORE INTO line_discovery VALUES('line',?1)",
            &[Bind::Text(exposure)],
        )?;
        let stored_comp = tx.optional(
            "SELECT composition FROM line_composition WHERE singleton='line'",
            &[],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        let stored_deferring = tx.optional(
            "SELECT exposure FROM line_discovery WHERE singleton='line'",
            &[],
            |row| Ok(row.text(0)? == "deferred"),
        )?;
        Ok::<_, Error>((stored_comp, stored_deferring))
    })?;
    let composition = stored_comp
        .ok_or(Error::Shape)
        .and_then(|text| CompositionSelection::parse(&text).map_err(|_| Error::Shape))?;
    let deferring = stored_deferring.ok_or(Error::Shape)?;
    Ok((composition, deferring))
}

const MCP_LISTINGS: &str = "CREATE TABLE IF NOT EXISTS line_mcp(\
    singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'), \
    listings TEXT NOT NULL) STRICT";

/// The MCP server tool listings this line pinned at creation, if it pinned
/// them. Reopen rebuilds its bound MCP tools from this map so a later
/// transient server outage, settings save or upstream listing change cannot
/// alter the line's bound tool surface and permanently refuse the session.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error if the stored JSON does
/// not decode.
pub fn pinned_mcp<D: Database>(database: &D) -> Result<Option<BTreeMap<String, Value>>, Error> {
    let stored = database.transaction(|tx| {
        tx.run(MCP_LISTINGS, &[])?;
        tx.optional(
            "SELECT listings FROM line_mcp WHERE singleton='line'",
            &[],
            |row| Ok(row.text(0)?.to_owned()),
        )
    })?;
    stored
        .map(|text| serde_json::from_str(&text).map_err(|_| Error::Shape))
        .transpose()
}

/// Most bytes of the pinned listings' JSON: half the platform's 2 MiB row
/// bound, with room for the row and its escapes.
pub const MAX_PINNED_MCP_BYTES: usize = 1024 * 1024;

/// Adds server `name`'s `listing` to the listings a new line pins, unless
/// they would then pass [`MAX_PINNED_MCP_BYTES`].
///
/// # Errors
/// Refuses, naming the server, a listing that does not fit or encode;
/// `pinned` is unchanged.
pub fn pin_listing(
    pinned: &mut BTreeMap<String, Value>,
    name: &str,
    listing: Value,
) -> Result<(), String> {
    pinned.insert(name.to_owned(), listing);
    let fits = serde_json::to_vec(pinned).is_ok_and(|json| json.len() <= MAX_PINNED_MCP_BYTES);
    if !fits {
        pinned.remove(name);
        return Err(format!(
            "mcp server {name}'s tool listing does not fit the {MAX_PINNED_MCP_BYTES} bytes a \
             line pins; allowlist fewer of its tools"
        ));
    }
    Ok(())
}

/// Records the MCP server tool listings resolved while creating this line.
/// Call only before the session is created so the bound set is frozen once
/// the session exists.
///
/// # Errors
/// Returns a failed SQL or JSON encoding operation, or [`Error::Limit`] for
/// listings past [`MAX_PINNED_MCP_BYTES`].
pub fn set_mcp<D: Database>(database: &D, listings: &BTreeMap<String, Value>) -> Result<(), Error> {
    let encoded = serde_json::to_string(listings).map_err(|_| Error::Shape)?;
    if encoded.len() > MAX_PINNED_MCP_BYTES {
        return Err(Error::Limit);
    }
    database.transaction(|tx| {
        tx.run(MCP_LISTINGS, &[])?;
        tx.run(
            "INSERT OR REPLACE INTO line_mcp VALUES('line',?1)",
            &[Bind::Text(&encoded)],
        )?;
        Ok::<_, Error>(())
    })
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

    /// A new line pins composition and deferred discovery together; an older
    /// line keeps its first recorded pair for life.
    #[test]
    fn a_line_keeps_the_first_discovery_it_records() -> Result<(), Box<dyn std::error::Error>> {
        let fresh = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        assert_eq!(
            pin_with_discovery(&fresh, CompositionSelection::CodeModeJs, true)?,
            (CompositionSelection::CodeModeJs, true)
        );
        assert_eq!(
            pin_with_discovery(&fresh, CompositionSelection::Direct, false)?,
            (CompositionSelection::CodeModeJs, true)
        );
        let older = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        assert_eq!(
            pin_with_discovery(&older, CompositionSelection::Direct, false)?,
            (CompositionSelection::Direct, false)
        );
        assert_eq!(
            pin_with_discovery(&older, CompositionSelection::CodeModeJs, true)?,
            (CompositionSelection::Direct, false)
        );
        Ok(())
    }

    /// A line pins its bound MCP server listings so reopen keeps the exact
    /// tool surface it created the session with.
    #[test]
    fn a_line_round_trips_pinned_mcp_listings() -> Result<(), Box<dyn std::error::Error>> {
        let db = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        assert_eq!(pinned_mcp(&db)?, None);
        let mut listings = BTreeMap::new();
        listings.insert("lebop".to_owned(), serde_json::json!([{"name": "search"}]));
        set_mcp(&db, &listings)?;
        assert_eq!(pinned_mcp(&db)?, Some(listings));
        Ok(())
    }

    /// Listings pin while their JSON fits the bound; the one that would
    /// pass it is refused by name and the others stay pinned.
    #[test]
    fn pinned_mcp_listings_stay_under_the_row_bound() -> Result<(), Box<dyn std::error::Error>> {
        let tool =
            |bytes: usize| serde_json::json!([{"name": "t", "description": "d".repeat(bytes)}]);
        let mut pinned = BTreeMap::new();
        pin_listing(&mut pinned, "small", tool(1024))?;
        pin_listing(&mut pinned, "half", tool(MAX_PINNED_MCP_BYTES / 2))?;
        let refused = pin_listing(&mut pinned, "huge", tool(MAX_PINNED_MCP_BYTES / 2)).unwrap_err();
        assert!(refused.contains("mcp server huge"), "{refused}");
        assert_eq!(pinned.keys().collect::<Vec<_>>(), ["half", "small"]);
        let db = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        set_mcp(&db, &pinned)?;
        pinned.insert("huge".to_owned(), tool(MAX_PINNED_MCP_BYTES));
        assert!(matches!(set_mcp(&db, &pinned), Err(Error::Limit)));
        assert_eq!(pinned_mcp(&db)?.map(|kept| kept.len()), Some(2));
        Ok(())
    }
}
