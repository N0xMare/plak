//! Hosted representation of the tree row codec. Keys stay inline; large
//! payloads are represented by a binary reference to transaction-owned chunks.

use std::borrow::Cow;

use crate::hosted::cloud::sql::{self, Bind, Sql as HostedSql};
use sha2::{Digest as _, Sha256};

use super::{Bindings, Error, Result, Row, Sql};

pub(crate) const CHUNK_SCHEMA: &str = "CREATE TABLE tree_cell_chunks(owner TEXT NOT NULL,slot INTEGER NOT NULL,part INTEGER NOT NULL,bytes BLOB NOT NULL,PRIMARY KEY(owner,slot,part))";
// Even a row with all 25 bindings at the inline limit fits under 2 MB.
const INLINE: usize = 32 * 1024;
const CHUNK: usize = 256 * 1024;

pub(crate) struct HostedRows<'a, T>(pub(crate) &'a T);

#[derive(serde::Serialize, serde::Deserialize)]
struct Reference<'a> {
    #[serde(borrow)]
    owner: Cow<'a, str>,
    slot: i64,
    bytes: usize,
    digest: [u8; 32],
}

fn owner(table: &str, key: Bind<'_>) -> Result<String> {
    match key {
        Bind::Text(key) => Ok(format!("{table}:{key}")),
        Bind::I64(key) => Ok(format!("{table}:{key}")),
        _ => Err(Error::Shape),
    }
}

fn binds<'a>(values: Bindings<'a>) -> Vec<Bind<'a>> {
    values.iter().map(|value| value.bind()).collect()
}

impl<T: HostedSql> HostedRows<'_, T> {
    fn resolve(&self, encoded: &[u8]) -> Result<String> {
        let reference: Reference<'_> = serde_json::from_slice(encoded).map_err(|_| Error::Shape)?;
        if reference.bytes <= INLINE {
            return Err(Error::Shape);
        }
        let mut data = Vec::new();
        let mut position = 0_i64;
        self.0.visit(
            concat!(
                "SELECT ",
                sql::sql_i64!("part"),
                ",bytes FROM tree_cell_chunks WHERE owner=?1 AND slot=?2 ORDER BY part"
            ),
            &[Bind::Text(&reference.owner), Bind::I64(reference.slot)],
            |row| {
                let bytes = row.blob(1)?;
                let remaining = reference
                    .bytes
                    .checked_sub(data.len())
                    .ok_or(sql::Error::Shape)?;
                if row.i64(0)? != position || remaining == 0 || bytes.len() != remaining.min(CHUNK)
                {
                    return Err(sql::Error::Shape);
                }
                data.extend_from_slice(bytes);
                position += 1;
                Ok(())
            },
        )?;
        if data.len() != reference.bytes
            || <[u8; 32]>::from(Sha256::digest(&data)) != reference.digest
        {
            return Err(Error::Shape);
        }
        String::from_utf8(data).map_err(|_| Error::Shape)
    }
}

impl<T: HostedSql> Sql for HostedRows<'_, T> {
    fn hosted(&self) -> bool {
        true
    }

    fn run(&self, statement: &str, bindings: Bindings<'_>) -> Result<usize> {
        Ok(self.0.run(statement, &binds(bindings))?)
    }

    fn write_cell_row(
        &self,
        table: &str,
        keys: usize,
        statement: &str,
        bindings: Bindings<'_>,
    ) -> Result<usize> {
        let mut values = binds(bindings);
        let key = values[keys - 1];
        let owner = owner(table, key)?;
        let mut chunks = Vec::new();
        for (slot, value) in values.iter().copied().enumerate().skip(keys) {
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
        for (slot, _, _, encoded) in &chunks {
            values[*slot] = Bind::Blob(encoded);
        }
        let changed = self.0.run(statement, &values)?;
        if changed == 1 {
            self.clear_cell_row(table, key)?;
            for (_, slot, bytes, _) in &chunks {
                for (part, bytes) in bytes.chunks(CHUNK).enumerate() {
                    let part = i64::try_from(part).map_err(|_| Error::Shape)?;
                    if self.0.run(
                        "INSERT INTO tree_cell_chunks VALUES(?1,?2,?3,?4)",
                        &[
                            Bind::Text(&owner),
                            Bind::I64(*slot),
                            Bind::I64(part),
                            Bind::Blob(bytes),
                        ],
                    )? != 1
                    {
                        return Err(Error::Shape);
                    }
                }
            }
        }
        Ok(changed)
    }

    fn clear_cell_row(&self, table: &str, key: Bind<'_>) -> Result<()> {
        self.0.run(
            "DELETE FROM tree_cell_chunks WHERE owner=?1",
            &[Bind::Text(&owner(table, key)?)],
        )?;
        Ok(())
    }

    fn one<V>(
        &self,
        statement: &str,
        bindings: Bindings<'_>,
        decode: impl FnOnce(&Row<'_>) -> Result<V>,
    ) -> Result<V> {
        let row = self
            .0
            .optional(statement, &binds(bindings), |row| Ok(row.clone()))?
            .ok_or(Error::NoRows)?;
        decode(&Row::Hosted(&row, &|reference| self.resolve(reference)))
    }

    fn scan<V>(
        &self,
        statement: &str,
        bindings: Bindings<'_>,
        mut decode: impl FnMut(&Row<'_>) -> Result<V>,
    ) -> Result<Vec<Result<V>>> {
        // The SQL port forbids nested queries during the cursor visit.
        let mut rows = Vec::new();
        self.0.visit(statement, &binds(bindings), |row| {
            rows.push(row.clone());
            Ok(())
        })?;
        Ok(rows
            .iter()
            .map(|row| decode(&Row::Hosted(row, &|reference| self.resolve(reference))))
            .collect())
    }
}
