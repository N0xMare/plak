use rusqlite::ToSql;
pub(crate) use rusqlite::types::{Type, Value};
pub(crate) use rusqlite::{Error, OptionalExtension, Result, Row, Transaction, params};

use super::Sql;

pub(crate) type Bindings<'a> = &'a [&'a dyn ToSql];

impl Sql for Transaction<'_> {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize> {
        self.execute(sql, bindings)
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        self.query_row(sql, bindings, decode)
    }

    fn scan<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnMut(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<Result<T>>> {
        Ok(self.prepare(sql)?.query_map(bindings, decode)?.collect())
    }
}

pub(crate) fn invalid_column(index: usize, column: &str, kind: Type) -> Error {
    Error::InvalidColumnType(index, column.to_owned(), kind)
}

pub(crate) fn invalid_json(index: usize, error: serde_json::Error) -> Error {
    Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
}
