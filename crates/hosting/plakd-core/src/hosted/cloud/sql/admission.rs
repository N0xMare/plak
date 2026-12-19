use super::{Bind, Error, Sql};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS cloud_admission(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), app TEXT NOT NULL,
    schema_revision BLOB NOT NULL CHECK(typeof(schema_revision)='blob' AND length(schema_revision)=8),
    generation BLOB NOT NULL CHECK(typeof(generation)='blob' AND length(generation)=8))";
const READ: &str = "SELECT app,schema_revision,generation FROM cloud_admission WHERE singleton=1";

/// An object generation. Use it outside the admission transaction only
/// after that transaction commits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Admission {
    app: String,
    schema_revision: u64,
    generation: u64,
}

impl Admission {
    /// The exact durable instance generation, starting from one.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// The schema revision admitted by this activation.
    pub const fn schema_revision(&self) -> u64 {
        self.schema_revision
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

/// One schema step, executed inside the same transaction as admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchemaStep {
    /// Install the write revision directly on an empty object.
    Create(u64),
    /// Validate the catalog at this revision without modifying it.
    Validate(u64),
    /// Migrate from the immediately preceding revision to this revision.
    MigrateTo(u64),
}

/// Refuses stored storage below `oldest`, the oldest revision the caller
/// reads in place. Admission validates stored storage at its own revision
/// before it migrates or writes anything, so refusing that step leaves the
/// store unchanged.
///
/// # Errors
/// Returns [`Error::OlderRevision`] for storage below `oldest`.
pub const fn refuse_older(step: SchemaStep, oldest: u64) -> Result<(), Error> {
    match step {
        SchemaStep::Validate(stored) if stored < oldest => Err(Error::OlderRevision {
            stored,
            supported: oldest,
        }),
        _ => Ok(()),
    }
}

/// The sentence a Tree or Line refused by [`refuse_older`] answers with:
/// the revision it holds, the oldest this build reads, and that only
/// deleting its session ends it.
#[must_use]
pub fn older_revision_refusal(object: &str, stored: u64, supported: u64) -> String {
    format!(
        "this {object}'s storage is at revision {stored}, older than revision {supported}, the \
         oldest this build reads; the session must be deleted"
    )
}

/// Whether each named object exists with exactly this DDL. Other objects
/// in the catalog are the caller's to judge.
///
/// # Errors
/// Returns a failed SQL operation.
pub fn has_schema<'a>(
    tx: &impl Sql,
    objects: impl IntoIterator<Item = &'a (&'a str, &'a str)>,
) -> Result<bool, Error> {
    for (name, ddl) in objects {
        let matches = tx.optional(
            "SELECT sql FROM sqlite_schema WHERE name=?1",
            &[Bind::Text(name)],
            |row| Ok(row.text(0)? == *ddl),
        )?;
        if matches != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Admits an object inside the caller's transaction without opening a
/// nested transaction. Call once for the whole object, not per subsystem,
/// and propagate errors to roll back the admission and all co-admitted state.
///
/// With no admission row, the callback must check that the object can be
/// created and install the write revision. An existing catalog is validated
/// at its stored revision, then migrated one revision at a time through the
/// write revision. The final catalog is validated after creation or migration.
/// A foreign marker is refused before the callback runs, and a revision
/// above the read ceiling returns [`Error::NewerRevision`] without a write.
/// An admitted newer revision is not downgraded.
pub fn admit_in<S: Sql, E: From<Error>>(
    tx: &S,
    app: &str,
    write_revision: u64,
    max_readable_revision: u64,
    mut schema: impl FnMut(&S, SchemaStep) -> Result<(), E>,
) -> Result<Admission, E> {
    if app.is_empty()
        || app.len() > 128
        || write_revision == 0
        || write_revision > max_readable_revision
    {
        return Err(Error::Admission.into());
    }
    if tx
        .optional(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name='cloud_admission'",
            &[],
            |_| Ok(()),
        )?
        .is_none()
    {
        tx.run(SCHEMA, &[])?;
    }
    let prior = tx.optional(READ, &[], |row| {
        Ok((row.text(0)?.to_owned(), row.u64(1)?, row.u64(2)?))
    })?;
    let (schema_revision, generation) = match prior {
        None => {
            schema(tx, SchemaStep::Create(write_revision))?;
            schema(tx, SchemaStep::Validate(write_revision))?;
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
            if stored_app != app || revision == 0 || prior == 0 {
                return Err(Error::Admission.into());
            }
            if revision > max_readable_revision {
                return Err(Error::NewerRevision {
                    stored: revision,
                    readable: max_readable_revision,
                }
                .into());
            }
            let next = prior.checked_add(1).ok_or(Error::Admission)?;
            schema(tx, SchemaStep::Validate(revision))?;
            if revision < write_revision {
                for next_revision in revision + 1..=write_revision {
                    schema(tx, SchemaStep::MigrateTo(next_revision))?;
                }
                schema(tx, SchemaStep::Validate(write_revision))?;
            }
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
        app: app.to_owned(),
        schema_revision,
        generation,
    })
}
