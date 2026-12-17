use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, ErrorCode, Rows, ToSql, TransactionBehavior, params_from_iter};

use super::{Bind, Bindings, SessionStoreError, Sql, Value};

pub(in crate::sessions::store) use rusqlite::{Error as SqlError, Row};

/// Classify engine failures without exposing SQL or bound values.
pub(in crate::sessions::store) fn map_error(error: SqlError) -> SessionStoreError {
    let mapped = match &error {
        SqlError::SqliteFailure(failure, _) => {
            tracing::warn!(
                sqlite_code = failure.extended_code,
                "SQLite store operation failed"
            );
            match failure.code {
                ErrorCode::DiskFull => SessionStoreError::StorageFull,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
                    SessionStoreError::BackendBusy
                }
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => {
                    SessionStoreError::corrupt()
                }
                _ => SessionStoreError::BackendUnavailable,
            }
        }
        SqlError::QueryReturnedNoRows
        | SqlError::InvalidColumnType(..)
        | SqlError::IntegralValueOutOfRange(..)
        | SqlError::FromSqlConversionFailure(..) => SessionStoreError::corrupt(),
        _ => SessionStoreError::BackendUnavailable,
    };
    drop(error);
    mapped
}

struct Binding<'a>(&'a dyn Bind);

impl ToSql for Binding<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self.0.value() {
            Value::Null => ValueRef::Null,
            Value::Integer(value) => ValueRef::Integer(value),
            Value::Text(value) => ValueRef::Text(value.as_bytes()),
            Value::Blob(value) => ValueRef::Blob(value),
        }))
    }
}

pub(in crate::sessions::store) struct Statement<'a>(rusqlite::Statement<'a>);

impl Statement<'_> {
    pub(in crate::sessions::store) fn scan(
        &mut self,
        bindings: Bindings<'_>,
    ) -> Result<Rows<'_>, SqlError> {
        self.0
            .query(params_from_iter(bindings.iter().copied().map(Binding)))
    }
}

impl Sql for Connection {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize, SqlError> {
        self.execute(sql, params_from_iter(bindings.iter().copied().map(Binding)))
    }

    fn batch(&self, sql: &str) -> Result<(), SqlError> {
        self.execute_batch(sql)
    }

    fn select(&self, sql: &str) -> Result<Statement<'_>, SqlError> {
        self.prepare(sql).map(Statement)
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        read: impl FnOnce(&Row<'_>) -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        self.query_row(
            sql,
            params_from_iter(bindings.iter().copied().map(Binding)),
            read,
        )
    }

    fn write<T>(
        &mut self,
        operation: impl FnOnce(&Self) -> Result<T, SessionStoreError>,
    ) -> Result<T, SessionStoreError> {
        let tx = self
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_error)?;
        let result = operation(&tx)?;
        tx.commit().map_err(map_error)?;
        #[cfg(feature = "test-support")]
        crate::sessions::store::rows::trace::settle();
        Ok(result)
    }
}
