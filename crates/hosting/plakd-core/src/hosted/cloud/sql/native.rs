use std::sync::Mutex;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Transaction, TransactionBehavior, params_from_iter};

use super::{Bind, Cell, Database, Error, Row, Sql, check_cell, prepare};

/// Native conformance adapter. The caller supplies the connection and owns
/// its file, pragmas and admission policy.
pub struct NativeDatabase(Mutex<Connection>);

impl NativeDatabase {
    /// Takes ownership of a SQLite connection.
    pub const fn new(connection: Connection) -> Self {
        Self(Mutex::new(connection))
    }
}

/// A closure-scoped native transaction.
pub struct NativeTransaction<'a>(Transaction<'a>);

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
                .map(|index| cell(row.get_ref(index).map_err(|_| Error::Shape)?))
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

fn cell(value: ValueRef<'_>) -> Result<Cell, Error> {
    Ok(match value {
        ValueRef::Null => Cell::Null,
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

fn native_error(error: rusqlite::Error) -> Error {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        Error::StorageFull
    } else {
        Error::Unavailable
    }
}
