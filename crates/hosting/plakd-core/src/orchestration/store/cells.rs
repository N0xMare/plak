//! Large text cells use a binary reference to chunks owned by the same row.

use std::borrow::Cow;

use crate::hosted::cloud::sql::{Bind, Error, Row, Sql, sql_i64};
use sha2::{Digest as _, Sha256};

pub(super) const CHUNK_SCHEMA: &str = "CREATE TABLE tree_cell_chunks(owner TEXT NOT NULL,slot INTEGER NOT NULL,part INTEGER NOT NULL,bytes BLOB NOT NULL,PRIMARY KEY(owner,slot,part))";
const INLINE: usize = 32 * 1024;
const CHUNK: usize = 256 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct Reference<'a> {
    #[serde(borrow)]
    owner: Cow<'a, str>,
    slot: i64,
    bytes: usize,
    digest: [u8; 32],
}

fn owner(table: &str, key: Bind<'_>) -> Result<String, Error> {
    match key {
        Bind::Text(key) => Ok(format!("{table}:{key}")),
        Bind::I64(key) => Ok(format!("{table}:{key}")),
        _ => Err(Error::Shape),
    }
}

/// Buffer the rows before resolving references: SQL visits cannot reenter the port.
pub(crate) fn scan(tx: &impl Sql, statement: &str, binds: &[Bind<'_>]) -> Result<Vec<Row>, Error> {
    let mut rows = Vec::new();
    tx.visit(statement, binds, |row| {
        rows.push(row.clone());
        Ok(())
    })?;
    Ok(rows)
}

pub(crate) fn optional_text(
    tx: &impl Sql,
    row: &Row,
    index: usize,
) -> Result<Option<String>, Error> {
    (!row.is_null(index)?)
        .then(|| text(tx, row, index))
        .transpose()
}

pub(crate) fn text(tx: &impl Sql, row: &Row, index: usize) -> Result<String, Error> {
    let Ok(encoded) = row.blob(index) else {
        return Ok(row.text(index)?.to_owned());
    };
    let reference: Reference<'_> = serde_json::from_slice(encoded).map_err(|_| Error::Shape)?;
    if reference.bytes <= INLINE {
        return Err(Error::Shape);
    }
    let mut data = Vec::new();
    let mut position = 0_i64;
    tx.visit(
        concat!(
            "SELECT ",
            sql_i64!("part"),
            ",bytes FROM tree_cell_chunks WHERE owner=?1 AND slot=?2 ORDER BY part"
        ),
        &[Bind::Text(&reference.owner), Bind::I64(reference.slot)],
        |row| {
            let bytes = row.blob(1)?;
            let remaining = reference
                .bytes
                .checked_sub(data.len())
                .ok_or(Error::Shape)?;
            if row.i64(0)? != position || remaining == 0 || bytes.len() != remaining.min(CHUNK) {
                return Err(Error::Shape);
            }
            data.extend_from_slice(bytes);
            position += 1;
            Ok(())
        },
    )?;
    if data.len() != reference.bytes || <[u8; 32]>::from(Sha256::digest(&data)) != reference.digest
    {
        return Err(Error::Shape);
    }
    String::from_utf8(data).map_err(|_| Error::Shape)
}

/// Keep the first `keys` parameters inline. Replace the owner's chunks only
/// when the statement changes exactly one row, never after a missed CAS.
pub(crate) fn write(
    tx: &impl Sql,
    table: &str,
    key: Bind<'_>,
    keys: usize,
    statement: &str,
    binds: &[Bind<'_>],
) -> Result<usize, Error> {
    let owner = owner(table, key)?;
    let mut chunks = Vec::new();
    for (slot, value) in binds.iter().copied().enumerate().skip(keys) {
        let Bind::Text(value) = value else { continue };
        if value.len() > INLINE {
            let reference = Reference {
                owner: Cow::Borrowed(&owner),
                slot: i64::try_from(slot).map_err(|_| Error::Shape)?,
                bytes: value.len(),
                digest: Sha256::digest(value.as_bytes()).into(),
            };
            let encoded = serde_json::to_vec(&reference).map_err(|_| Error::Shape)?;
            chunks.push((slot, reference.slot, value.as_bytes(), encoded));
        }
    }
    let mut values = Cow::Borrowed(binds);
    for (slot, _, _, encoded) in &chunks {
        values.to_mut()[*slot] = Bind::Blob(encoded);
    }
    let changed = tx.run(statement, &values)?;
    if changed != 1 {
        return Ok(changed);
    }
    clear(tx, table, key)?;
    for (_, slot, data, _) in chunks {
        for (part, bytes) in data.chunks(CHUNK).enumerate() {
            let part = i64::try_from(part).map_err(|_| Error::Shape)?;
            if tx.run(
                "INSERT INTO tree_cell_chunks VALUES(?1,?2,?3,?4)",
                &[
                    Bind::Text(&owner),
                    Bind::I64(slot),
                    Bind::I64(part),
                    Bind::Blob(bytes),
                ],
            )? != 1
            {
                return Err(Error::Shape);
            }
        }
    }
    Ok(changed)
}

pub(crate) fn clear(tx: &impl Sql, table: &str, key: Bind<'_>) -> Result<(), Error> {
    tx.run(
        "DELETE FROM tree_cell_chunks WHERE owner=?1",
        &[Bind::Text(&owner(table, key)?)],
    )?;
    Ok(())
}
