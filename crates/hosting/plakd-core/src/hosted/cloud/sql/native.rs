use std::sync::Mutex;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Transaction, TransactionBehavior, params_from_iter};

use super::{
    Bind, Cell, Database, Error, QueryOutcome, Row, STATEMENT_LIMIT, Sql, check_cell, prepare,
};

/// Native conformance adapter. The caller supplies the connection and owns
/// its file, pragmas and admission policy. A hosted one also refuses a raw
/// INTEGER cell, as the Durable Object adapter does.
pub struct NativeDatabase(Mutex<Connection>, bool);

impl NativeDatabase {
    /// Takes ownership of a SQLite connection.
    pub const fn new(connection: Connection) -> Self {
        Self(Mutex::new(connection), false)
    }

    /// Takes ownership of a SQLite connection whose reads read integers only
    /// through [`sql_i64!`](crate::sql_i64), as in a Durable Object.
    pub const fn hosted(connection: Connection) -> Self {
        Self(Mutex::new(connection), true)
    }
}

/// A closure-scoped native transaction.
pub struct NativeTransaction<'a>(Transaction<'a>, bool);

impl Database for NativeDatabase {
    type Tx<'a> = NativeTransaction<'a>;

    fn transaction<T, E: From<Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut connection = self.0.try_lock().map_err(|_| Error::Unavailable)?;
        let tx = NativeTransaction(
            connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(native_error)?,
            self.1,
        );
        let value = operation(&tx)?;
        tx.0.commit().map_err(native_error)?;
        Ok(value)
    }
}

impl Sql for NativeTransaction<'_> {
    fn run(&self, statement: &str, binds: &[Bind<'_>]) -> Result<usize, Error> {
        let statement = prepare(statement, binds)?;
        self.0
            .execute(
                &statement,
                params_from_iter(binds.iter().copied().map(value)),
            )
            .map_err(native_error)
    }

    fn query(&self, statement: &str, max_rows: usize) -> Result<QueryOutcome, Error> {
        const MAX_COLUMNS: usize = 65;
        const MAX_COLUMN_NAME_BYTES: usize = 129;
        const MAX_CELL_BYTES: usize = 16 * 1024 + 1;
        const MAX_QUERY_BYTES: usize = 128 * 1024;
        if statement.len() > STATEMENT_LIMIT {
            return Err(Error::Limit);
        }
        let failed = |error: rusqlite::Error| QueryOutcome::Failed {
            message: error.to_string(),
        };
        let mut stmt = match self.0.prepare(statement) {
            Ok(stmt) => stmt,
            Err(error) => return Ok(failed(error)),
        };
        // The engine's own verdict backs the caller's lexical proof.
        if !stmt.readonly() {
            return Ok(QueryOutcome::Failed {
                message: "the statement is not read-only".to_owned(),
            });
        }
        let columns: Vec<String> = stmt
            .column_names()
            .take(MAX_COLUMNS)
            .map(|name| truncate_utf8(name, MAX_COLUMN_NAME_BYTES).to_owned())
            .collect();
        let mut rows = match stmt.query([]) {
            Ok(rows) => rows,
            Err(error) => return Ok(failed(error)),
        };
        let mut out = Vec::new();
        let mut approx_bytes = columns.iter().map(String::len).sum::<usize>();
        while out.len() < max_rows {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) => return Ok(failed(error)),
            };
            let mut cells = Vec::with_capacity(columns.len());
            for index in 0..columns.len() {
                let raw = row.get_ref(index).map_err(|_| Error::Shape)?;
                let cell_val = json_bounded(raw, MAX_CELL_BYTES);
                approx_bytes = approx_bytes.saturating_add(match &cell_val {
                    serde_json::Value::String(s) => s.len() + 2,
                    _ => 16,
                });
                cells.push(cell_val);
            }
            out.push(cells);
            if approx_bytes >= MAX_QUERY_BYTES {
                break;
            }
        }
        Ok(QueryOutcome::Rows { columns, rows: out })
    }

    fn visit(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        mut visit: impl FnMut(&Row) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let statement = prepare(statement, binds)?;
        let mut stmt = self.0.prepare(&statement).map_err(native_error)?;
        let width = stmt.column_count();
        let mut rows = stmt
            .query(params_from_iter(binds.iter().copied().map(value)))
            .map_err(native_error)?;
        while let Some(row) = rows.next().map_err(native_error)? {
            let cells = (0..width)
                .map(|index| cell(row.get_ref(index).map_err(|_| Error::Shape)?, self.1))
                .collect::<Result<_, _>>()?;
            visit(&Row(cells))?;
        }
        Ok(())
    }
}

fn value(bind: Bind<'_>) -> Value {
    match bind {
        Bind::Null => Value::Null,
        Bind::I64(value) => Value::Integer(value),
        Bind::U64(value) => Value::Blob(value.to_be_bytes().to_vec()),
        Bind::Text(value) => Value::Text(value.to_owned()),
        Bind::Blob(value) => Value::Blob(value.to_vec()),
    }
}

fn cell(value: ValueRef<'_>, hosted: bool) -> Result<Cell, Error> {
    Ok(match value {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(_) if hosted => return Err(Error::Shape),
        ValueRef::Integer(value) => Cell::Integer(value),
        ValueRef::Text(value) => {
            check_cell(value.len())?;
            Cell::Text(
                std::str::from_utf8(value)
                    .map_err(|_| Error::Shape)?
                    .to_owned(),
            )
        }
        ValueRef::Blob(value) => {
            check_cell(value.len())?;
            Cell::Blob(value.to_vec())
        }
        ValueRef::Real(_) => return Err(Error::Shape),
    })
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn json_bounded(value: ValueRef<'_>, max_bytes: usize) -> serde_json::Value {
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(value) => value.into(),
        ValueRef::Real(value) => {
            serde_json::Number::from_f64(value).map_or(serde_json::Value::Null, Into::into)
        }
        ValueRef::Text(value) => {
            let slice = if value.len() > max_bytes {
                &value[..max_bytes]
            } else {
                value
            };
            String::from_utf8_lossy(slice).into_owned().into()
        }
        ValueRef::Blob(value) => serde_json::json!({ "blob_bytes": value.len() }),
    }
}

fn native_error(error: rusqlite::Error) -> Error {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        Error::StorageFull
    } else {
        Error::Unavailable
    }
}
