//! Durable per-destination redelivery failure counters shared by Home and Tree.
//!
//! Each counter survives eviction so exponential redelivery backoff continues
//! across activations and resets atomically when a delivery settles.

use std::collections::BTreeMap;

use super::sql::Bind::Text;
use super::sql::{Error, Sql, sql_i64};

/// Largest length of a redelivery destination key.
const MAX_DST_BYTES: usize = 256;

/// Which object's redelivery-failure table an operation targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RedeliveryTable {
    /// Home's `home_redelivery_failures` table.
    Home,
    /// Tree's `tree_redelivery_failures` table.
    Tree,
}

/// Home's redelivery failure table DDL (schema revision 6).
pub(crate) const HOME_SCHEMA: (&str, &str) = (
    "home_redelivery_failures",
    "CREATE TABLE home_redelivery_failures(dst TEXT PRIMARY KEY, failures INTEGER NOT NULL) WITHOUT ROWID",
);

/// Increments the consecutive failure count for `dst` and returns the updated count.
pub(crate) fn record_failure(
    tx: &impl Sql,
    table: RedeliveryTable,
    dst: &str,
) -> Result<u32, Error> {
    if dst.is_empty() || dst.len() > MAX_DST_BYTES {
        return Err(Error::Shape);
    }
    let (upsert, select) = match table {
        RedeliveryTable::Home => (
            "INSERT INTO home_redelivery_failures(dst,failures) VALUES(?1,1)
             ON CONFLICT(dst) DO UPDATE SET
             failures=CASE WHEN failures<2147483647 THEN failures+1 ELSE failures END",
            concat!(
                "SELECT ",
                sql_i64!("failures"),
                " FROM home_redelivery_failures WHERE dst=?1"
            ),
        ),
        RedeliveryTable::Tree => (
            "INSERT INTO tree_redelivery_failures(dst,failures) VALUES(?1,1)
             ON CONFLICT(dst) DO UPDATE SET
             failures=CASE WHEN failures<2147483647 THEN failures+1 ELSE failures END",
            concat!(
                "SELECT ",
                sql_i64!("failures"),
                " FROM tree_redelivery_failures WHERE dst=?1"
            ),
        ),
    };
    tx.run(upsert, &[Text(dst)])?;
    let count = tx
        .optional(select, &[Text(dst)], |row| {
            u32::try_from(row.i64(0)?).map_err(|_| Error::Shape)
        })?
        .ok_or(Error::Shape)?;
    Ok(count)
}

/// Clears any stored failure count for `dst` after a settled delivery.
pub(crate) fn clear_failure(tx: &impl Sql, table: RedeliveryTable, dst: &str) -> Result<(), Error> {
    if dst.is_empty() || dst.len() > MAX_DST_BYTES {
        return Err(Error::Shape);
    }
    let statement = match table {
        RedeliveryTable::Home => "DELETE FROM home_redelivery_failures WHERE dst=?1",
        RedeliveryTable::Tree => "DELETE FROM tree_redelivery_failures WHERE dst=?1",
    };
    tx.run(statement, &[Text(dst)])?;
    Ok(())
}

/// Reads every stored destination's consecutive failure count.
pub(crate) fn failure_counts(
    tx: &impl Sql,
    table: RedeliveryTable,
) -> Result<BTreeMap<String, u32>, Error> {
    let statement = match table {
        RedeliveryTable::Home => concat!(
            "SELECT dst,",
            sql_i64!("failures"),
            " FROM home_redelivery_failures ORDER BY dst ASC"
        ),
        RedeliveryTable::Tree => concat!(
            "SELECT dst,",
            sql_i64!("failures"),
            " FROM tree_redelivery_failures ORDER BY dst ASC"
        ),
    };
    let mut counts = BTreeMap::new();
    tx.visit(statement, &[], |row| {
        let dst = row.text(0)?.to_owned();
        let failures = u32::try_from(row.i64(1)?).map_err(|_| Error::Shape)?;
        counts.insert(dst, failures);
        Ok(())
    })?;
    Ok(counts)
}
