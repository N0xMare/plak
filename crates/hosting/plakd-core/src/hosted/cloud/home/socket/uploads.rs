//! Image uploads in Home SQLite, by connection and blob, one row per
//! chunk, so a Home that hibernates mid-upload keeps them. A connection's
//! rows go when it closes; any left behind expire after [`UPLOAD_TTL_MS`].

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use plakd_wire_types::v14::BlobRefusal;

use super::super::HomeTransaction;
use super::super::wire::Chunk;
use crate::hosted::cloud::Result;
use crate::hosted::cloud::sql::Bind::{Blob, I64, Text};
use crate::hosted::cloud::sql::{Sql, sql_i64};

/// How long an upload chunk outlives its connection's last write.
const UPLOAD_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_PENDING_BLOBS: i64 = 8;
const MAX_BLOB_BYTES: i64 = 3_932_160;
// One chunk is one Home SQLite row, which Durable Object storage caps at
// 2 MiB; a larger chunk is refused before it reaches storage.
const MAX_PART_BYTES: usize = 1024 * 1024;
const MAX_PENDING_BLOB_BYTES: i64 = 16 * 1024 * 1024;
const MAX_GLOBAL_PENDING_BLOB_BYTES: i64 = 32 * 1024 * 1024;
/// The largest offset a client's JSON number carries exactly.
const MAX_OFFSET: u64 = (1 << 53) - 1;
const MAX_BLOB_ID: usize = 128;

/// What a connection holds of one blob.
struct Held {
    parts: i64,
    bytes: i64,
    complete: bool,
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Stages `chunk` for `conn`; answers the blobs it refused and why.
    /// A refused chunk discards its blob; a connection over its pending
    /// bounds loses every blob it held.
    pub(super) fn push_upload(
        &self,
        conn: &str,
        chunk: &Chunk,
        now: i64,
    ) -> Result<Vec<(String, BlobRefusal)>> {
        let id = &chunk.blob;
        // Bounded in UTF-16 units, as the browser counts them.
        if id.is_empty() || id.encode_utf16().count() > MAX_BLOB_ID || chunk.offset > MAX_OFFSET {
            return Ok(vec![(id.clone(), BlobRefusal::Malformed)]);
        }
        // Only the canonical padded encoding of some bytes is a chunk.
        let part = match STANDARD.decode(&chunk.data) {
            Ok(part) if STANDARD.encode(&part) == chunk.data => part,
            _ => return Ok(vec![(id.clone(), BlobRefusal::Malformed)]),
        };
        if part.len() > MAX_PART_BYTES {
            return Ok(vec![(id.clone(), BlobRefusal::Malformed)]);
        }
        let length = i64::try_from(part.len()).unwrap_or(i64::MAX);
        let offset = i64::try_from(chunk.offset).unwrap_or(i64::MAX);
        self.sweep_uploads(now)?;
        let held = self.held(conn, id)?;
        if held.complete || offset != held.bytes || (part.is_empty() && !chunk.last) {
            self.discard_uploads(conn, std::slice::from_ref(id))?;
            return Ok(vec![(id.clone(), BlobRefusal::Malformed)]);
        }
        if held.bytes + length > MAX_BLOB_BYTES {
            self.discard_uploads(conn, std::slice::from_ref(id))?;
            return Ok(vec![(id.clone(), BlobRefusal::TooLarge)]);
        }
        let sql = self.object.sql();
        let (blobs, ours) = sql
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("count(DISTINCT blob)"),
                    ",",
                    sql_i64!("coalesce(sum(length(bytes)),0)"),
                    " FROM home_wire_upload WHERE conn=?1"
                ),
                &[Text(conn)],
                |row| Ok((row.i64(0)?, row.i64(1)?)),
            )?
            .unwrap_or_default();
        let all = sql
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("coalesce(sum(length(bytes)),0)"),
                    " FROM home_wire_upload"
                ),
                &[],
                |row| row.i64(0),
            )?
            .unwrap_or_default();
        if (held.parts == 0 && blobs >= MAX_PENDING_BLOBS)
            || ours + length > MAX_PENDING_BLOB_BYTES
            || all + length > MAX_GLOBAL_PENDING_BLOB_BYTES
        {
            let mut refused = vec![(id.clone(), BlobRefusal::PendingLimit)];
            sql.visit(
                "SELECT DISTINCT blob FROM home_wire_upload WHERE conn=?1",
                &[Text(conn)],
                |row| {
                    let blob = row.text(0)?;
                    if blob != id {
                        refused.push((blob.to_owned(), BlobRefusal::PendingLimit));
                    }
                    Ok(())
                },
            )?;
            self.forget_uploads(conn)?;
            return Ok(refused);
        }
        sql.run(
            "INSERT INTO home_wire_upload VALUES(?1,?2,?3,?4,?5,?6)",
            &[
                Text(conn),
                Text(id),
                I64(offset),
                I64(i64::from(chunk.last)),
                I64(now),
                Blob(&part),
            ],
        )?;
        Ok(Vec::new())
    }

    /// Drops `ids`' chunks of `conn`.
    pub(super) fn discard_uploads(&self, conn: &str, ids: &[String]) -> Result<()> {
        for id in ids {
            self.object.sql().run(
                "DELETE FROM home_wire_upload WHERE conn=?1 AND blob=?2",
                &[Text(conn), Text(id)],
            )?;
        }
        Ok(())
    }

    /// Takes the complete blobs `ids` of `conn`, in order, or none when one
    /// is repeated or incomplete.
    pub(super) fn take_uploads(&self, conn: &str, ids: &[String]) -> Result<Option<Vec<Vec<u8>>>> {
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        if unique.len() != ids.len() {
            return Ok(None);
        }
        let mut taken = Vec::with_capacity(ids.len());
        for id in ids {
            if !self.held(conn, id)?.complete {
                return Ok(None);
            }
            let mut bytes = Vec::new();
            self.object.sql().visit(
                "SELECT bytes FROM home_wire_upload WHERE conn=?1 AND blob=?2 ORDER BY start",
                &[Text(conn), Text(id)],
                |row| {
                    bytes.extend_from_slice(row.blob(0)?);
                    Ok(())
                },
            )?;
            taken.push(bytes);
        }
        self.discard_uploads(conn, ids)?;
        Ok(Some(taken))
    }

    /// Drops every chunk of `conn`.
    pub(super) fn forget_uploads(&self, conn: &str) -> Result<()> {
        self.object
            .sql()
            .run("DELETE FROM home_wire_upload WHERE conn=?1", &[Text(conn)])?;
        Ok(())
    }

    /// Drops blobs whose last write is older than [`UPLOAD_TTL_MS`].
    pub(super) fn sweep_uploads(&self, now: i64) -> Result<()> {
        self.object.sql().run(
            "DELETE FROM home_wire_upload WHERE (conn,blob) IN (SELECT conn,blob FROM home_wire_upload
             GROUP BY conn,blob HAVING max(at) <= ?1)",
            &[I64(now - UPLOAD_TTL_MS)],
        )?;
        Ok(())
    }

    fn held(&self, conn: &str, id: &str) -> Result<Held> {
        Ok(self
            .object
            .sql()
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("count(*)"),
                    ",",
                    sql_i64!("coalesce(sum(length(bytes)),0)"),
                    ",",
                    sql_i64!("coalesce(max(complete),0)"),
                    " FROM home_wire_upload WHERE conn=?1 AND blob=?2"
                ),
                &[Text(conn), Text(id)],
                |row| {
                    Ok(Held {
                        parts: row.i64(0)?,
                        bytes: row.i64(1)?,
                        complete: row.i64(2)? != 0,
                    })
                },
            )?
            .unwrap_or(Held {
                parts: 0,
                bytes: 0,
                complete: false,
            }))
    }
}
