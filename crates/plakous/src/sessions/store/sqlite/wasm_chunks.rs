//! Physical checkpoint object payloads of the Durable Object store, in
//! content-addressed chunks below the platform's row limit.

use super::{
    Connection, OptionalExtension, RuntimeObject, RuntimeObjectAddress, SessionStoreError, Sql,
    bind, exactly_one, i64n, kind_tag, map_sqlite, nonnegative, sql, u64n,
};

pub(super) const CHUNK_BYTES: usize = 256 * 1024;
const RECLAIM_BATCH: usize = 16;

type Result<T> = std::result::Result<T, SessionStoreError>;

pub(super) fn initialize(c: &Connection) -> Result<()> {
    // Keep the native DDL and epoch unchanged. A chunk has a content address
    // rather than a recyclable row id, even if it has no object metadata.
    c.batch(&format!(
        "DROP TABLE runtime_object_bytes;
         CREATE TABLE runtime_object_chunks(
             kind INTEGER NOT NULL, codec INTEGER NOT NULL,
             digest BLOB NOT NULL CHECK(length(digest)=32),
             position INTEGER NOT NULL CHECK(position>=0),
             bytes BLOB NOT NULL CHECK(length(bytes) BETWEEN 1 AND {CHUNK_BYTES}),
             PRIMARY KEY(kind,codec,digest,position)
         ) STRICT, WITHOUT ROWID;"
    ))
    .map_err(map_sqlite)
}

pub(super) fn insert(c: &Connection, object: &RuntimeObject) -> Result<()> {
    let address = object.address();
    let kind = kind_tag(address.kind());
    let codec = i64::from(address.codec_revision());
    let digest = address.digest();
    let digest = digest.bytes().as_slice();
    // The caller just inserted the object row. Any preexisting chunks for
    // this address were unowned and must not be inherited by the new object.
    c.run(
        "DELETE FROM runtime_object_chunks WHERE kind=?1 AND codec=?2 AND digest=?3",
        bind![kind, codec, digest],
    )
    .map_err(map_sqlite)?;
    for (position, bytes) in object.canonical_bytes().chunks(CHUNK_BYTES).enumerate() {
        exactly_one(
            c.run(
                "INSERT INTO runtime_object_chunks VALUES(?1,?2,?3,?4,?5)",
                bind![kind, codec, digest, i64n(u64n(position))?, bytes],
            )
            .map_err(map_sqlite)?,
        )?;
    }
    Ok(())
}

pub(super) fn load(c: &Connection, address: RuntimeObjectAddress) -> Result<Option<Vec<u8>>> {
    let kind = kind_tag(address.kind());
    let codec = i64::from(address.codec_revision());
    let digest = address.digest();
    let digest = digest.bytes().as_slice();
    let Some(total) = c
        .one(
            "SELECT byte_len FROM runtime_objects WHERE kind=?1 AND codec=?2 AND digest=?3",
            bind![kind, codec, digest],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(map_sqlite)?
    else {
        return Ok(None);
    };
    let total = usize::try_from(total).map_err(|_| SessionStoreError::corrupt())?;
    let mut statement = c
        .select(
            "SELECT position,bytes FROM runtime_object_chunks
         WHERE kind=?1 AND codec=?2 AND digest=?3 ORDER BY position",
        )
        .map_err(map_sqlite)?;
    let mut rows = statement
        .scan(bind![kind, codec, digest])
        .map_err(map_sqlite)?;
    // Do not allocate from unverified metadata. Each row must be exactly the
    // next canonical slice, including the final (possibly partial) chunk.
    let mut bytes = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let position = row.get::<_, i64>(0).map_err(map_sqlite)?;
        let chunk = sql::blob(row, 1).map_err(map_sqlite)?;
        let remaining = total - bytes.len();
        if remaining == 0
            || chunk.len() != remaining.min(CHUNK_BYTES)
            || position != i64n(u64n(bytes.len() / CHUNK_BYTES))?
        {
            return Err(SessionStoreError::corrupt());
        }
        bytes.extend_from_slice(chunk);
    }
    if bytes.len() != total {
        return Err(SessionStoreError::corrupt());
    }
    Ok(Some(bytes))
}

/// Removes at most one batch of chunks that have no atomically published
/// object row. Orphan storage was never included in semantic object counters.
pub(super) fn reclaim(c: &Connection) -> Result<(u64, bool)> {
    let mut statement = c
        .select(
            "SELECT kind,codec,digest,position,length(bytes) FROM runtime_object_chunks p
         WHERE NOT EXISTS (SELECT 1 FROM runtime_objects o
             WHERE o.kind=p.kind AND o.codec=p.codec AND o.digest=p.digest)
         ORDER BY kind,codec,digest,position LIMIT ?1",
        )
        .map_err(map_sqlite)?;
    let mut rows = statement
        .scan(bind![i64n(u64n(RECLAIM_BATCH + 1))?])
        .map_err(map_sqlite)?;
    let mut batch = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        batch.push((
            row.get::<_, i64>(0).map_err(map_sqlite)?,
            row.get::<_, i64>(1).map_err(map_sqlite)?,
            row.get::<_, Vec<u8>>(2).map_err(map_sqlite)?,
            row.get::<_, i64>(3).map_err(map_sqlite)?,
            nonnegative(row.get(4).map_err(map_sqlite)?)?,
        ));
    }
    drop(rows);
    let mut bytes = 0_u64;
    for (kind, codec, digest, position, size) in batch.iter().take(RECLAIM_BATCH) {
        exactly_one(
            c.run(
                "DELETE FROM runtime_object_chunks
                 WHERE kind=?1 AND codec=?2 AND digest=?3 AND position=?4",
                bind![*kind, *codec, digest, *position],
            )
            .map_err(map_sqlite)?,
        )?;
        bytes = bytes
            .checked_add(*size)
            .ok_or_else(SessionStoreError::corrupt)?;
    }
    Ok((bytes, batch.len() > RECLAIM_BATCH))
}
