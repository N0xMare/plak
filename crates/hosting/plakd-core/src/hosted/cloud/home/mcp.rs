//! MCP tool listings Home keeps for its lines (schema revision 5).
//!
//! A line that lists a server's tools offers the listing to Home under a
//! key that digests the server's definition; the next line activation with
//! the same definition reads it and builds its tools without waiting on the
//! server. A line that could not reach the server records why, without
//! dropping the last listing. A listing older than [`MCP_LISTING_TTL_MS`]
//! is still served, marked stale, for the line to refresh; saving settings
//! forgets every listing, which is the operator's manual refresh.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::sql::Bind::{I64, Text};
use super::super::sql::{Sql, sql_i64};
use super::super::{Error, Result};
use super::HomeTransaction;

/// The table schema revision 5 adds.
pub(super) const V5_SCHEMA: &[(&str, &str)] = &[(
    "home_mcp_listing",
    "CREATE TABLE home_mcp_listing(key TEXT PRIMARY KEY, listing TEXT, fetched_at INTEGER,
     failure TEXT, failed_at INTEGER, touched_at INTEGER NOT NULL) WITHOUT ROWID",
)];

/// How long a listing is fresh.
pub const MCP_LISTING_TTL_MS: i64 = 60 * 60 * 1000;
/// How long a failed probe stays fresh as a negative cache on new lines.
pub const MCP_FAILURE_TTL_MS: i64 = 60 * 1000;
/// Largest listing Home keeps; a larger one is listed live each time.
pub const MAX_MCP_LISTING_BYTES: usize = 1024 * 1024;
/// Listings kept; the least recently recorded are pruned first.
pub const MAX_MCP_LISTINGS: i64 = 256;
const MAX_KEY_BYTES: usize = 128;
const MAX_FAILURE_BYTES: usize = 1024;

/// What a line reports about one server's listing.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpListingReport {
    /// The server's `tools/list` tools, a JSON array.
    Listed {
        /// The listed tools.
        listing: Value,
    },
    /// The server could not be listed.
    Failed {
        /// Why, operator text.
        failure: String,
    },
}

/// One server's kept listing and its health.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct McpListingEntry {
    /// The last listed tools, when a listing succeeded.
    pub listing: Option<Value>,
    /// When that listing was fetched, in Unix milliseconds.
    pub fetched_at: Option<i64>,
    /// Whether the listing is younger than [`MCP_LISTING_TTL_MS`].
    pub fresh: bool,
    /// The last failure since that listing, when the server was degraded.
    pub failure: Option<String>,
    /// When that failure was recorded.
    pub failed_at: Option<i64>,
    /// Whether that failure is younger than [`MCP_FAILURE_TTL_MS`].
    #[serde(default)]
    pub failure_fresh: bool,
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// The listing and health kept under `key`, judged fresh at `now`.
    ///
    /// # Errors
    /// Refuses a malformed key or a row that does not decode.
    pub fn mcp_listing(&self, key: &str, now: i64) -> Result<Option<McpListingEntry>> {
        admit_key(key)?;
        let row = self.object.sql().optional(
            concat!(
                "SELECT listing,",
                sql_i64!("fetched_at"),
                ",failure,",
                sql_i64!("failed_at"),
                " FROM home_mcp_listing WHERE key=?1"
            ),
            &[Text(key)],
            |row| {
                let text = |index| -> std::result::Result<Option<String>, _> {
                    Ok(if row.is_null(index)? {
                        None
                    } else {
                        Some(row.text(index)?.to_owned())
                    })
                };
                let int = |index| -> std::result::Result<Option<i64>, _> {
                    Ok(if row.is_null(index)? {
                        None
                    } else {
                        Some(row.i64(index)?)
                    })
                };
                Ok((text(0)?, int(1)?, text(2)?, int(3)?))
            },
        )?;
        row.map(|(listing, fetched_at, failure, failed_at)| {
            Ok(McpListingEntry {
                listing: listing
                    .map(|text| serde_json::from_str(&text))
                    .transpose()?,
                fresh: fetched_at.is_some_and(|at| now.saturating_sub(at) < MCP_LISTING_TTL_MS),
                fetched_at,
                failure,
                failure_fresh: failed_at
                    .is_some_and(|at| now.saturating_sub(at) < MCP_FAILURE_TTL_MS),
                failed_at,
            })
        })
        .transpose()
    }

    /// Records a line's `report` under `key` at `now`: a listing replaces
    /// the last one and clears its failure; a failure keeps the last
    /// listing. Returns whether Home kept it: a listing that is not an array
    /// or is over [`MAX_MCP_LISTING_BYTES`] is not kept.
    ///
    /// # Errors
    /// Refuses a malformed key.
    pub fn record_mcp_listing(
        &self,
        key: &str,
        report: &McpListingReport,
        now: i64,
    ) -> Result<bool> {
        admit_key(key)?;
        let tx = self.object.sql();
        match report {
            McpListingReport::Listed { listing } => {
                let text = serde_json::to_string(listing)?;
                if !listing.is_array() || text.len() > MAX_MCP_LISTING_BYTES {
                    return Ok(false);
                }
                tx.run(
                    "INSERT INTO home_mcp_listing VALUES(?1,?2,?3,NULL,NULL,?3)
                     ON CONFLICT(key) DO UPDATE SET listing=?2, fetched_at=?3,
                     failure=NULL, failed_at=NULL, touched_at=?3",
                    &[Text(key), Text(&text), I64(now)],
                )?;
            }
            McpListingReport::Failed { failure } => {
                let redacted = plakous::tools::preview_redaction::text(failure);
                let failure = super::history::truncate(&redacted, MAX_FAILURE_BYTES);
                tx.run(
                    "INSERT INTO home_mcp_listing VALUES(?1,NULL,NULL,?2,?3,?3)
                     ON CONFLICT(key) DO UPDATE SET failure=?2, failed_at=?3, touched_at=?3",
                    &[Text(key), Text(failure), I64(now)],
                )?;
            }
        }
        tx.run(
            "DELETE FROM home_mcp_listing WHERE key IN (SELECT key FROM home_mcp_listing
             ORDER BY touched_at DESC, key LIMIT -1 OFFSET ?1)",
            &[I64(MAX_MCP_LISTINGS)],
        )?;
        Ok(true)
    }

    /// Forgets every kept listing, so each server is listed again.
    pub(super) fn forget_mcp_listings(&self) -> Result<()> {
        self.object.sql().run("DELETE FROM home_mcp_listing", &[])?;
        Ok(())
    }
}

fn admit_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(Error::Protocol("malformed mcp listing key"));
    }
    Ok(())
}
