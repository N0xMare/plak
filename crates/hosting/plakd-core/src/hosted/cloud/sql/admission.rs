use super::{Bind, Database, Error, Sql};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS cloud_admission(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), app TEXT NOT NULL,
    schema_revision BLOB NOT NULL CHECK(typeof(schema_revision)='blob' AND length(schema_revision)=8),
    generation BLOB NOT NULL CHECK(typeof(generation)='blob' AND length(generation)=8))";
const READ: &str = "SELECT app,schema_revision,generation FROM cloud_admission WHERE singleton=1";

/// A durable object generation, issued only after admission commits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Admission {
    app: &'static str,
    schema_revision: u64,
    generation: u64,
}

impl Admission {
    /// The exact durable instance generation, starting from one.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Proves the generation in the same transaction as an object write.
    pub fn require_current(&self, tx: &impl Sql) -> Result<(), Error> {
        match tx.optional(READ, &[], |row| {
            Ok((row.text(0)?.to_owned(), row.u64(1)?, row.u64(2)?))
        })? {
            Some((app, revision, generation))
                if app == self.app
                    && revision == self.schema_revision
                    && generation == self.generation =>
            {
                Ok(())
            }
            _ => Err(Error::Fenced),
        }
    }
}

/// Admits an object once at activation and advances its generation.
///
/// The schema callback validates the catalog and may create or add schema
/// in this transaction. It receives the prior revision, or None for a
/// database with no admission row; it must refuse foreign shapes and
/// unsupported older revisions, and only migrate a revision below the write
/// revision. A foreign or unreadable admission row is refused before invoking it.
pub fn admit<D: Database, E: From<Error>>(
    database: &D,
    app: &'static str,
    write_revision: u64,
    max_readable_revision: u64,
    schema: impl FnOnce(&D::Tx<'_>, Option<u64>) -> Result<(), E>,
) -> Result<Admission, E> {
    if app.is_empty()
        || app.len() > 128
        || write_revision == 0
        || write_revision > max_readable_revision
    {
        return Err(Error::Admission.into());
    }
    database.transaction(|tx| {
        tx.run(SCHEMA, &[])?;
        let prior = tx.optional(READ, &[], |row| {
            Ok((row.text(0)?.to_owned(), row.u64(1)?, row.u64(2)?))
        })?;
        let (schema_revision, generation) = match prior {
            None => {
                schema(tx, None)?;
                if tx.run(
                    "INSERT INTO cloud_admission VALUES(1,?1,?2,?3)",
                    &[Bind::Text(app), Bind::U64(write_revision), Bind::U64(1)],
                )? != 1
                {
                    return Err(Error::Admission.into());
                }
                (write_revision, 1)
            }
            Some((stored_app, revision, prior)) => {
                if stored_app != app
                    || revision == 0
                    || revision > max_readable_revision
                    || prior == 0
                {
                    return Err(Error::Admission.into());
                }
                let next = prior.checked_add(1).ok_or(Error::Admission)?;
                schema(tx, Some(revision))?;
                let schema_revision = revision.max(write_revision);
                if tx.run(
                    "UPDATE cloud_admission SET schema_revision=?1,generation=?2
                    WHERE singleton=1 AND app=?3 AND schema_revision=?4 AND generation=?5",
                    &[
                        Bind::U64(schema_revision),
                        Bind::U64(next),
                        Bind::Text(app),
                        Bind::U64(revision),
                        Bind::U64(prior),
                    ],
                )? != 1
                {
                    return Err(Error::Fenced.into());
                }
                (schema_revision, next)
            }
        };
        Ok(Admission {
            app,
            schema_revision,
            generation,
        })
    })
}
