//! The composition and MCP listings a line resolved when it was first
//! built. A line keeps them for its life, so a catalog, settings or build
//! change never changes a live line's tools.

use std::collections::BTreeMap;

use serde_json::Value;

use super::super::sql::{Bind, Database, Error, Sql};
use plakd_wire_types::CompositionSelection;

fn stored(
    tx: &impl Sql,
    initial: Option<CompositionSelection>,
) -> Result<Option<CompositionSelection>, Error> {
    if let Some(composition) = initial {
        tx.run(
            "INSERT OR IGNORE INTO line_composition VALUES('line',?1)",
            &[Bind::Text(composition.as_str())],
        )?;
    }
    tx.optional(
        "SELECT composition FROM line_composition WHERE singleton='line'",
        &[],
        |row| CompositionSelection::parse(row.text(0)?).ok_or(Error::Shape),
    )
}

/// The composition this line recorded, if it recorded one.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error for a record this build
/// cannot read.
pub fn pinned<D: Database>(database: &D) -> Result<Option<CompositionSelection>, Error> {
    database.transaction(|tx| stored(tx, None))
}

/// Records `composition` unless the line recorded one already, and returns
/// the one it keeps.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error for a record this build
/// cannot read.
pub fn pin<D: Database>(
    database: &D,
    composition: CompositionSelection,
) -> Result<CompositionSelection, Error> {
    database.transaction(|tx| stored(tx, Some(composition))?.ok_or(Error::Shape))
}

/// The MCP server tool listings this line pinned at creation, if it pinned
/// them. Reopen rebuilds its bound MCP tools from this map so a later
/// transient server outage, settings save or upstream listing change cannot
/// alter the line's bound tool surface and permanently refuse the session.
///
/// # Errors
/// Returns a failed SQL operation, or a shape error if the stored JSON does
/// not decode.
pub fn pinned_mcp<D: Database>(database: &D) -> Result<Option<BTreeMap<String, Value>>, Error> {
    database.transaction(|tx| {
        tx.optional(
            "SELECT listings FROM line_mcp WHERE singleton='line'",
            &[],
            |row| serde_json::from_str(row.text(0)?).map_err(|_| Error::Shape),
        )
    })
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

    /// A database admitted as a line, so it holds the line's tables.
    fn line() -> Result<NativeDatabase, Box<dyn std::error::Error>> {
        let database = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        database.transaction(|tx| super::super::admit(tx, "line:test".to_owned(), 0))?;
        Ok(database)
    }

    /// The first recorded composition stays, read back as text through the
    /// adapter that refuses raw integer cells.
    #[test]
    fn a_line_keeps_the_first_composition_it_records() -> Result<(), Box<dyn std::error::Error>> {
        let database = line()?;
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

    /// A line pins its bound MCP server listings so reopen keeps the exact
    /// tool surface it created the session with.
    #[test]
    fn a_line_round_trips_pinned_mcp_listings() -> Result<(), Box<dyn std::error::Error>> {
        let db = line()?;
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
        let db = line()?;
        set_mcp(&db, &pinned)?;
        pinned.insert("huge".to_owned(), tool(MAX_PINNED_MCP_BYTES));
        assert!(matches!(set_mcp(&db, &pinned), Err(Error::Limit)));
        assert_eq!(pinned_mcp(&db)?.map(|kept| kept.len()), Some(2));
        Ok(())
    }
}
