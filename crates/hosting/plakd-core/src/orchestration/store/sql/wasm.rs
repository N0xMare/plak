//! Compatibility for the shared tree row codecs. The hosted adapter owns
//! transactions, transport validation, and exact integer representation.

use crate::hosted::cloud::sql::{self as hosted, Bind as Parameter, Sql as HostedSql};
pub(crate) use hosted::DoTransaction as Transaction;

use super::Sql;

#[derive(Debug)]
pub enum Error {
    NoRows,
    Shape,
    Hosted(hosted::Error),
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl From<hosted::Error> for Error {
    fn from(error: hosted::Error) -> Self {
        Self::Hosted(error)
    }
}

pub(crate) enum Type {
    Text,
    Integer,
    Null,
}

pub(crate) const fn invalid_column(_index: usize, _column: &str, _kind: Type) -> Error {
    Error::Shape
}

pub(crate) fn invalid_json(_index: usize, _error: serde_json::Error) -> Error {
    Error::Shape
}

pub(crate) trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::NoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub(crate) enum Value {
    Text(String),
    Integer(i64),
}

pub(crate) type Bindings<'a> = &'a [&'a dyn Bind];

pub(crate) trait Bind {
    fn bind(&self) -> Parameter<'_>;
}

impl Bind for str {
    fn bind(&self) -> Parameter<'_> {
        Parameter::Text(self)
    }
}

impl Bind for String {
    fn bind(&self) -> Parameter<'_> {
        self.as_str().bind()
    }
}

impl<T: Bind + ?Sized> Bind for &T {
    fn bind(&self) -> Parameter<'_> {
        (*self).bind()
    }
}

impl<T: Bind> Bind for Option<T> {
    fn bind(&self) -> Parameter<'_> {
        self.as_ref().map_or(Parameter::Null, Bind::bind)
    }
}

impl Bind for i64 {
    fn bind(&self) -> Parameter<'_> {
        Parameter::I64(*self)
    }
}

impl Bind for Value {
    fn bind(&self) -> Parameter<'_> {
        match self {
            Self::Text(value) => value.bind(),
            Self::Integer(value) => value.bind(),
        }
    }
}

macro_rules! params {
    ($($value:expr),* $(,)?) => {
        &[$(&$value as &dyn $crate::orchestration::store::sql::Bind),*]
    };
}
pub(crate) use params;

pub struct Row<'a>(&'a hosted::Row);

impl Row<'_> {
    pub(crate) fn get<I: ColumnIndex, T: Decode>(&self, index: I) -> Result<T> {
        T::decode(self.0, index.index()).map_err(Error::from)
    }
}

pub(crate) trait ColumnIndex {
    fn index(self) -> usize;
}

impl ColumnIndex for usize {
    fn index(self) -> usize {
        self
    }
}

pub(crate) trait Decode: Sized {
    fn decode(row: &hosted::Row, index: usize) -> std::result::Result<Self, hosted::Error>;
}

impl Decode for String {
    fn decode(row: &hosted::Row, index: usize) -> std::result::Result<Self, hosted::Error> {
        row.text(index).map(str::to_owned)
    }
}

impl Decode for i64 {
    fn decode(row: &hosted::Row, index: usize) -> std::result::Result<Self, hosted::Error> {
        row.i64(index)
    }
}

impl<T: Decode> Decode for Option<T> {
    fn decode(row: &hosted::Row, index: usize) -> std::result::Result<Self, hosted::Error> {
        if row.is_null(index)? {
            Ok(None)
        } else {
            T::decode(row, index).map(Some)
        }
    }
}

fn binds<'a>(values: Bindings<'a>) -> Vec<Parameter<'a>> {
    values.iter().map(|value| value.bind()).collect()
}

impl Sql for Transaction<'_> {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize> {
        Ok(HostedSql::run(self, sql, &binds(bindings))?)
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        HostedSql::optional(self, sql, &binds(bindings), |row| Ok(decode(&Row(row))))?
            .ok_or(Error::NoRows)?
    }

    fn scan<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        mut decode: impl FnMut(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<Result<T>>> {
        let mut rows = Vec::new();
        self.visit(sql, &binds(bindings), |row| {
            rows.push(decode(&Row(row)));
            Ok(())
        })?;
        Ok(rows)
    }
}
