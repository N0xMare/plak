use super::{Bind, Bindings, Error, Parameter, Result, Row, Sql};
use rusqlite::{
    Connection, ToSql, Transaction, params_from_iter,
    types::{ToSqlOutput, ValueRef},
};

impl ToSql for dyn Bind + '_ {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self.bind() {
            Parameter::Null => ToSqlOutput::Borrowed(ValueRef::Null),
            Parameter::I64(value) => value.into(),
            Parameter::Text(value) => value.into(),
            Parameter::Blob(value) => value.into(),
            Parameter::U64(value) => value.to_be_bytes().to_vec().into(),
        })
    }
}

impl Sql for Transaction<'_> {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize> {
        (**self).run(sql, bindings)
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        (**self).one(sql, bindings, decode)
    }

    fn scan<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnMut(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<Result<T>>> {
        (**self).scan(sql, bindings, decode)
    }
}

impl Sql for Connection {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize> {
        self.execute(sql, params_from_iter(bindings.iter().copied()))
            .map_err(Error::Native)
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        self.query_row(sql, params_from_iter(bindings.iter().copied()), |row| {
            Ok(decode(&Row::Native(row)))
        })
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Error::NoRows,
            error => Error::Native(error),
        })?
    }

    fn scan<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        mut decode: impl FnMut(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<Result<T>>> {
        let mut statement = self.prepare(sql).map_err(Error::Native)?;
        Ok(statement
            .query_map(params_from_iter(bindings.iter().copied()), |row| {
                Ok(decode(&Row::Native(row)))
            })
            .map_err(Error::Native)?
            .map(|row| row.map_err(Error::Native).and_then(core::convert::identity))
            .collect())
    }
}
