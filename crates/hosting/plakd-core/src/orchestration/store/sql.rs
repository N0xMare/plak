//! Synchronous SQL used by the shared tree row codecs. File admission and
//! transaction ownership stay in the respective adapters.

use crate::hosted::cloud::sql::{self as hosted, Bind as Parameter};

mod hosted_rows;
#[cfg(not(target_arch = "wasm32"))]
mod native;
pub(crate) use hosted_rows::{CHUNK_SCHEMA, HostedRows};

#[derive(Debug)]
pub enum Error {
    NoRows,
    #[cfg(not(target_arch = "wasm32"))]
    Native(rusqlite::Error),
    Shape,
    Hosted(hosted::Error),
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl From<hosted::Error> for Error {
    fn from(error: hosted::Error) -> Self {
        Self::Hosted(error)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use rusqlite::types::Type;
#[cfg(target_arch = "wasm32")]
pub(crate) enum Type {
    Text,
    Integer,
    Null,
}

pub(crate) fn invalid_column(index: usize, column: &str, kind: Type) -> Error {
    #[cfg(not(target_arch = "wasm32"))]
    return Error::Native(rusqlite::Error::InvalidColumnType(
        index,
        column.to_owned(),
        kind,
    ));
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (index, column, kind);
        Error::Shape
    }
}

pub(crate) fn invalid_json(index: usize, error: serde_json::Error) -> Error {
    #[cfg(not(target_arch = "wasm32"))]
    return Error::Native(rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Text,
        Box::new(error),
    ));
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (index, error);
        Error::Shape
    }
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

impl Bind for u32 {
    fn bind(&self) -> Parameter<'_> {
        Parameter::I64(i64::from(*self))
    }
}

impl Bind for bool {
    fn bind(&self) -> Parameter<'_> {
        Parameter::I64(i64::from(*self))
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

pub(crate) enum Row<'a> {
    #[cfg(not(target_arch = "wasm32"))]
    Native(&'a rusqlite::Row<'a>),
    Hosted(&'a hosted::Row, &'a dyn Fn(&[u8]) -> Result<String>),
}

impl Row<'_> {
    pub(crate) fn get<T: Decode>(&self, index: usize) -> Result<T> {
        // All codec indices are positional.
        T::decode(self, index)
    }
}

pub(crate) trait Decode: Sized {
    fn decode(row: &Row<'_>, index: usize) -> Result<Self>;
}

impl Decode for String {
    fn decode(row: &Row<'_>, index: usize) -> Result<Self> {
        match row {
            #[cfg(not(target_arch = "wasm32"))]
            Row::Native(row) => row.get(index).map_err(Error::Native),
            Row::Hosted(row, resolve) => {
                if let Ok(reference) = row.blob(index) {
                    resolve(reference)
                } else {
                    Ok(row.text(index)?.to_owned())
                }
            }
        }
    }
}

impl Decode for i64 {
    fn decode(row: &Row<'_>, index: usize) -> Result<Self> {
        match row {
            #[cfg(not(target_arch = "wasm32"))]
            Row::Native(row) => row.get(index).map_err(Error::Native),
            Row::Hosted(row, _) => Ok(row.i64(index)?),
        }
    }
}

impl<T: Decode> Decode for Option<T> {
    fn decode(row: &Row<'_>, index: usize) -> Result<Self> {
        let null = match row {
            #[cfg(not(target_arch = "wasm32"))]
            Row::Native(row) => matches!(
                row.get_ref(index).map_err(Error::Native)?,
                rusqlite::types::ValueRef::Null
            ),
            Row::Hosted(row, _) => row.is_null(index)?,
        };
        if null {
            Ok(None)
        } else {
            T::decode(row, index).map(Some)
        }
    }
}

impl Decode for u32 {
    fn decode(row: &Row<'_>, index: usize) -> Result<Self> {
        u32::try_from(i64::decode(row, index)?)
            .map_err(|_| invalid_column(index, "u32", Type::Integer))
    }
}

impl Decode for bool {
    fn decode(row: &Row<'_>, index: usize) -> Result<Self> {
        Ok(i64::decode(row, index)? != 0)
    }
}

pub(crate) fn from_i64(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| invalid_column(0, "u64", Type::Integer))
}

pub(crate) trait Sql {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize>;
    fn write_cell_row(
        &self,
        table: &str,
        keys: usize,
        sql: &str,
        bindings: Bindings<'_>,
    ) -> Result<usize> {
        self.write_owned_row(table, bindings[keys - 1].bind(), keys, sql, bindings)
    }

    fn write_owned_row(
        &self,
        table: &str,
        owner: Parameter<'_>,
        keys: usize,
        sql: &str,
        bindings: Bindings<'_>,
    ) -> Result<usize> {
        let _ = (table, owner, keys);
        self.run(sql, bindings)
    }

    fn clear_cell_row(&self, _table: &str, _key: Parameter<'_>) -> Result<()> {
        Ok(())
    }

    fn hosted(&self) -> bool {
        false
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T>;
    fn scan<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        decode: impl FnMut(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<Result<T>>>;
}

// Only fixed column names in tree SELECTs use this macro. SQLite checks the
// storage class before exporting the exact decimal representation.
macro_rules! projection {
    (@ ($column:literal)) => { integer_projection!($column) };
    (@ $part:literal) => { $part };
    ($($part:tt),+ $(,)?) => { concat!($(projection!(@ $part)),+) };
}

#[cfg(not(target_arch = "wasm32"))]
macro_rules! integer_projection {
    ($column:literal) => {
        $column
    };
}

#[cfg(target_arch = "wasm32")]
pub(crate) use crate::hosted::cloud::sql::sql_i64 as integer_projection;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use integer_projection;
pub(crate) use projection;
