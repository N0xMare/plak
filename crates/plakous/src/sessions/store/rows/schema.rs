//! The row schema, its bootstrap and the writer fence.

use plakous_agent::internal::SessionStoreError;
use plakous_agent::internal::rows::{
    OLDEST_ROW_FORMAT_EPOCH, ROW_FORMAT_EPOCH, ROW_SCHEMA_REVISION,
};

use super::codec::{Result, exactly_one, exec, one, unsigned};
use crate::sessions::store::sql::{Sql, bind};

/// Twelve `STRICT` tables, six secondary indexes, no triggers.
pub(in crate::sessions::store) const SCHEMA: &str = r"
CREATE TABLE store_meta (
  id           INTEGER PRIMARY KEY CHECK (id = 1),
  format_epoch INTEGER NOT NULL CHECK (format_epoch >= 43),
  schema_rev   INTEGER NOT NULL CHECK (schema_rev >= 30),
  generation   INTEGER NOT NULL CHECK (generation BETWEEN 0 AND 9007199254740991),
  seed         TEXT CHECK (seed IS NULL OR length(seed) BETWEEN 1 AND 512),
  -- Aggregate usage, moved by each write that changes it.
  checkpoints  INTEGER NOT NULL DEFAULT 0 CHECK (checkpoints >= 0),
  objects      INTEGER NOT NULL DEFAULT 0 CHECK (objects >= 0),
  object_bytes INTEGER NOT NULL DEFAULT 0 CHECK (object_bytes >= 0),
  -- Reclamation a committed tombstone or prune horizon still owes.
  deleting     INTEGER NOT NULL DEFAULT 0 CHECK (deleting IN (0, 1)),
  pruning      INTEGER NOT NULL DEFAULT 0 CHECK (pruning >= 0)
) STRICT;
INSERT INTO store_meta (id, format_epoch, schema_rev, generation) VALUES (1, 44, 30, 0);

CREATE TABLE sessions (
  session_id      TEXT PRIMARY KEY,
  state           INTEGER NOT NULL CHECK (state IN (1, 2, 3)),
  durability      INTEGER NOT NULL CHECK (durability IN (1, 2, 3)),
  created_s       INTEGER NOT NULL,
  created_ns      INTEGER NOT NULL CHECK (created_ns BETWEEN 0 AND 999999999),
  branch_id       TEXT NOT NULL,
  line_id         TEXT NOT NULL,
  line_generation INTEGER NOT NULL CHECK (line_generation = 1),
  origin          TEXT CHECK (origin IS NULL OR length(origin) BETWEEN 1 AND 512),
  revision        INTEGER NOT NULL CHECK (revision >= 0),
  topology_rev    INTEGER NOT NULL CHECK (topology_rev >= 0),
  head            TEXT NOT NULL,
  feed_tail       INTEGER NOT NULL CHECK (feed_tail >= 0),
  feed_floor      INTEGER NOT NULL CHECK (feed_floor >= 1),
  history_epoch   INTEGER NOT NULL CHECK (history_epoch >= 0),
  next_op         INTEGER NOT NULL CHECK (next_op >= 1),
  prune_below     INTEGER CHECK (prune_below IS NULL OR prune_below >= 1),
  binding         BLOB NOT NULL,
  context         BLOB NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE turns (
  session_id   TEXT NOT NULL REFERENCES sessions(session_id),
  root_id      TEXT NOT NULL,
  kind         INTEGER NOT NULL CHECK (kind IN (1, 2)),
  command_id   TEXT NOT NULL,
  admitted_seq INTEGER NOT NULL CHECK (admitted_seq >= 1),
  terminal_seq INTEGER CHECK (terminal_seq >= admitted_seq),
  terminal     BLOB CHECK (terminal IS NULL OR length(terminal) <= 262144),
  terminal_len INTEGER,
  usage        BLOB,
  CHECK ((terminal_seq IS NULL) = (terminal IS NULL)
     AND (terminal_seq IS NULL) = (usage IS NULL)),
  PRIMARY KEY (session_id, root_id)
) STRICT, WITHOUT ROWID;
CREATE UNIQUE INDEX turns_open ON turns(session_id) WHERE terminal_seq IS NULL;

CREATE TABLE items (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  epoch      INTEGER NOT NULL CHECK (epoch >= 0),
  ordinal    INTEGER NOT NULL CHECK (ordinal >= 0),
  rev        INTEGER NOT NULL CHECK (rev >= 0),
  part       INTEGER NOT NULL CHECK (part >= 0),
  seq        INTEGER NOT NULL CHECK (seq >= 1),
  count      INTEGER CHECK (count BETWEEN 1 AND 4096),
  kind       INTEGER,
  byte_len   INTEGER CHECK (byte_len BETWEEN 1 AND 67108864),
  first_entry TEXT,
  root_id    TEXT,
  bytes      BLOB NOT NULL CHECK (length(bytes) BETWEEN 1 AND 262144),
  CHECK ((part = 0) = (count IS NOT NULL)
     AND (part = 0) = (first_entry IS NOT NULL)
     AND (part = 0) = (kind IS NOT NULL)
     AND (part = 0) = (byte_len IS NOT NULL)),
  PRIMARY KEY (session_id, epoch, ordinal, rev, part)
) STRICT;
CREATE INDEX items_seq ON items(session_id, seq);

CREATE TABLE body_parts (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  kind       TEXT NOT NULL,
  owner      TEXT NOT NULL,
  phase      INTEGER NOT NULL,
  seq        INTEGER NOT NULL,
  part       INTEGER NOT NULL CHECK (part >= 1),
  bytes      BLOB NOT NULL CHECK (length(bytes) BETWEEN 1 AND 262144),
  PRIMARY KEY (session_id, kind, owner, phase, seq, part)
) STRICT, WITHOUT ROWID;

CREATE TABLE tool_calls (
  session_id   TEXT NOT NULL REFERENCES sessions(session_id),
  op_id        INTEGER NOT NULL CHECK (op_id >= 1),
  phase        INTEGER NOT NULL CHECK (phase BETWEEN 1 AND 8),
  root_id      TEXT NOT NULL,
  seq          INTEGER NOT NULL CHECK (seq >= 1),
  attempt_id   TEXT,
  call_id      TEXT,
  source_index INTEGER CHECK (source_index >= 0),
  kind         INTEGER CHECK (kind BETWEEN 1 AND 3),
  mutating     INTEGER CHECK (mutating IN (0, 1)),
  outcome      INTEGER CHECK (outcome BETWEEN 1 AND 3),
  body         BLOB CHECK (body IS NULL OR length(body) <= 262144),
  body_len     INTEGER,
  CHECK ((phase = 1) = (kind IS NOT NULL)
     AND (phase = 1) = (mutating IS NOT NULL)),
  CHECK (phase = 1 OR (call_id IS NULL AND attempt_id IS NULL)),
  CHECK (phase != 1 OR (kind = 3) = (call_id IS NULL)),
  CHECK (phase != 1 OR (kind = 3) = (attempt_id IS NULL)),
  CHECK ((phase = 6) = (outcome IS NOT NULL)),
  PRIMARY KEY (session_id, op_id, phase),
  FOREIGN KEY (session_id, root_id) REFERENCES turns(session_id, root_id)
) STRICT, WITHOUT ROWID;
CREATE UNIQUE INDEX tool_calls_call ON tool_calls(session_id, attempt_id, call_id, kind)
  WHERE phase = 1 AND kind IN (1, 2);
CREATE INDEX tool_calls_root ON tool_calls(session_id, root_id, op_id);

CREATE TABLE attempts (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  attempt_id TEXT NOT NULL,
  phase      INTEGER NOT NULL CHECK (phase BETWEEN 1 AND 7),
  root_id    TEXT NOT NULL,
  seq        INTEGER NOT NULL CHECK (seq >= 1),
  op_id      INTEGER CHECK (op_id >= 1),
  purpose    INTEGER CHECK (purpose IN (1, 2, 3)),
  round      INTEGER CHECK (round >= 0),
  outcome    INTEGER CHECK (outcome BETWEEN 1 AND 3),
  usage      BLOB,
  body       BLOB CHECK (body IS NULL OR length(body) <= 262144),
  body_len   INTEGER,
  CHECK ((phase = 1) = (purpose IS NOT NULL) AND (phase = 1) = (op_id IS NOT NULL)),
  CHECK ((phase = 5) = (outcome IS NOT NULL)),
  CHECK (usage IS NULL OR phase = 5),
  PRIMARY KEY (session_id, attempt_id, phase, seq),
  FOREIGN KEY (session_id, root_id) REFERENCES turns(session_id, root_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX attempts_root ON attempts(session_id, root_id, seq);

CREATE TABLE provider_state (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  kind       TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 64),
  version    INTEGER NOT NULL CHECK (version BETWEEN 1 AND 4294967295),
  epoch      INTEGER NOT NULL CHECK (epoch >= 0),
  covered    INTEGER NOT NULL CHECK (covered >= 0),
  seq        INTEGER NOT NULL CHECK (seq >= 1),
  state      BLOB NOT NULL CHECK (length(state) <= 1048576),
  PRIMARY KEY (session_id, kind)
) STRICT, WITHOUT ROWID;

CREATE TABLE feed (
  session_id    TEXT NOT NULL REFERENCES sessions(session_id),
  seq           INTEGER NOT NULL CHECK (seq >= 1),
  change        INTEGER NOT NULL CHECK (change IN (1, 2, 4, 5, 6, 7)),
  checkpoint_id TEXT,
  head_revision INTEGER NOT NULL CHECK (head_revision >= 0),
  history_epoch INTEGER NOT NULL CHECK (history_epoch >= 0),
  record        BLOB NOT NULL,
  CHECK ((change IN (1, 2)) = (checkpoint_id IS NOT NULL)),
  PRIMARY KEY (session_id, seq)
) STRICT, WITHOUT ROWID;
CREATE UNIQUE INDEX feed_checkpoint ON feed(session_id, checkpoint_id)
  WHERE checkpoint_id IS NOT NULL;

CREATE TABLE commands (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  command_id TEXT NOT NULL,
  seq        INTEGER NOT NULL CHECK (seq >= 1),
  op_id      INTEGER CHECK (op_id >= 1),
  record     BLOB NOT NULL CHECK (length(record) <= 262144),
  record_len INTEGER NOT NULL,
  PRIMARY KEY (session_id, command_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE jobs (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  job        INTEGER NOT NULL CHECK (job BETWEEN 1 AND 4294967295),
  record     BLOB NOT NULL,
  terminal   BLOB,
  PRIMARY KEY (session_id, job)
) STRICT, WITHOUT ROWID;

CREATE TABLE named_state (
  session_id TEXT NOT NULL REFERENCES sessions(session_id),
  key        TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 256),
  value      BLOB NOT NULL CHECK (length(value) <= 1048576),
  PRIMARY KEY (session_id, key)
) STRICT, WITHOUT ROWID;
";

/// Tables only an epoch-41 store holds. Their presence refuses the store,
/// since no build reads epoch 41 in place.
const EPOCH_41_TABLES: &str = "'session_sql_proof', 'runtime_writer', 'runtime_objects',
    'runtime_object_bytes', 'runtime_object_chunks'";

pub(in crate::sessions::store) fn reject_legacy_tables<C: Sql>(c: &C) -> Result<()> {
    let legacy = one(
        c,
        &format!(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table'
             AND name IN ({EPOCH_41_TABLES}))"
        ),
        bind![],
        |row| row.get::<_, bool>(0),
    )?;
    if legacy == Some(true) {
        return Err(SessionStoreError::UnsupportedSchema);
    }
    Ok(())
}

/// Creates the schema in a store without one, refuses another epoch, and
/// takes the next writer generation. Every handle of an earlier open fails
/// its next write.
pub(in crate::sessions::store) fn bootstrap<C: Sql>(
    c: &mut C,
    seed: Option<&str>,
) -> Result<(u64, Option<String>)> {
    c.write(|c| {
        reject_legacy_tables(c)?;
        let present = one(
            c,
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'store_meta')",
            bind![],
            |row| row.get::<_, bool>(0),
        )?;
        if present != Some(true) {
            c.batch(SCHEMA).map_err(super::codec::map)?;
            // A native file's identity must survive or roll back with its DDL.
            #[cfg(not(target_arch = "wasm32"))]
            c.batch(&format!(
                "PRAGMA application_id = {}; PRAGMA user_version = {ROW_SCHEMA_REVISION};",
                crate::sessions::store::native::APPLICATION_ID,
            )).map_err(super::codec::map)?;
        }
        check_format(c)?;
        exactly_one(exec(
            c,
            "UPDATE store_meta SET format_epoch = ?1, generation = generation + 1 WHERE id = 1",
            bind![i64::from(ROW_FORMAT_EPOCH)],
        )?)?;
        let generation = one(c, "SELECT generation FROM store_meta WHERE id = 1", bind![], |row| {
            row.get::<_, i64>(0)
        })?
        .ok_or_else(super::codec::corrupt)?;
        Ok((unsigned(generation)?, admit_seed(c, seed)?))
    })
}

pub(in crate::sessions::store) fn check_format<C: Sql>(c: &C) -> Result<()> {
    let format = one(
        c,
        "SELECT format_epoch, schema_rev FROM store_meta WHERE id = 1",
        bind![],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    let readable = i64::from(OLDEST_ROW_FORMAT_EPOCH)..=i64::from(ROW_FORMAT_EPOCH);
    if !format.is_some_and(|(epoch, revision)| {
        readable.contains(&epoch) && revision == i64::from(ROW_SCHEMA_REVISION)
    }) {
        return Err(SessionStoreError::UnsupportedSchema);
    }
    Ok(())
}

/// Refuses opening a hosted-seeded store through a non-hosted open path.
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::sessions::store) fn reject_seeded<C: Sql>(c: &C) -> Result<()> {
    let seeded = one(
        c,
        "SELECT seed IS NOT NULL FROM store_meta WHERE id = 1",
        bind![],
        |row| row.get::<_, bool>(0),
    )?;
    if seeded == Some(true) {
        return Err(SessionStoreError::IdentityConflict);
    }
    Ok(())
}

/// Records the Tree's reservation commitment, or checks it against the one
/// recorded. A seed for a store that already holds sessions is refused.
fn admit_seed<C: Sql>(c: &C, seed: Option<&str>) -> Result<Option<String>> {
    let recorded = one(
        c,
        "SELECT seed FROM store_meta WHERE id = 1",
        bind![],
        |row| row.get::<_, Option<String>>(0),
    )?
    .flatten();
    let Some(seed) = seed else {
        return Ok(recorded);
    };
    if seed.len() != 64
        || !seed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(SessionStoreError::IdentityConflict);
    }
    if let Some(recorded) = recorded {
        return if recorded == seed {
            Ok(Some(recorded))
        } else {
            Err(SessionStoreError::IdentityConflict)
        };
    }
    if one(c, "SELECT EXISTS(SELECT 1 FROM sessions)", bind![], |row| {
        row.get::<_, bool>(0)
    })? == Some(true)
    {
        return Err(SessionStoreError::IdentityConflict);
    }
    exactly_one(exec(
        c,
        "UPDATE store_meta SET seed = ?1 WHERE id = 1",
        bind![seed],
    )?)?;
    Ok(Some(seed.to_owned()))
}

/// The first statement of every write: the store is still at the writer epoch and
/// no later open took the writer generation.
pub(super) fn require_writer_epoch<C: Sql>(c: &C, generation: u64) -> Result<()> {
    let (epoch, current) = one(
        c,
        "SELECT format_epoch, generation FROM store_meta WHERE id = 1",
        bind![],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?
    .ok_or(SessionStoreError::UnsupportedSchema)?;
    if epoch != i64::from(ROW_FORMAT_EPOCH) {
        return Err(SessionStoreError::UnsupportedSchema);
    }
    if unsigned(current)? != generation {
        return Err(SessionStoreError::FenceSuperseded);
    }
    Ok(())
}
