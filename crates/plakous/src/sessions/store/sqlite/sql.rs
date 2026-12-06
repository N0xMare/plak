//! Synchronous, positional SQL for session-store operations. Neither a cursor
//! nor a transaction can cross an await.

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::{Row, Rows, SqlError, Statement};
#[cfg(target_arch = "wasm32")]
mod wasm;
#[cfg(target_arch = "wasm32")]
pub(super) use wasm::{Connection, OptionalExtension, Row, Rows, SqlError, Statement, map_error};

#[cfg(any(target_arch = "wasm32", test))]
mod limits;
#[cfg(target_arch = "wasm32")]
pub(super) use limits::cell_fits;

#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::{blob, invalid_integer};
#[cfg(target_arch = "wasm32")]
pub(super) use wasm::{blob, invalid_integer};

pub(super) fn exact_integer(row: &Row<'_>, index: usize) -> Result<i64, SqlError> {
    let text: String = row.get(index)?;
    text.parse().map_err(|_| invalid_integer(index))
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
#[cfg(target_arch = "wasm32")]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Date.now is integral UTC observation time"
)]
pub(super) fn wall_clock_ms() -> u64 {
    js_sys::Date::now() as u64
}

use plakous_agent::internal::SessionStoreError;

pub(super) trait Sql {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize, SqlError>;
    fn batch(&self, sql: &str) -> Result<(), SqlError>;
    fn select(&self, sql: &str) -> Result<Statement<'_>, SqlError>;
    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        read: impl FnOnce(&Row<'_>) -> Result<T, SqlError>,
    ) -> Result<T, SqlError>;

    fn write<T>(
        &mut self,
        operation: impl FnOnce(&Self) -> Result<T, SessionStoreError>,
    ) -> Result<T, SessionStoreError>;
}

pub(super) enum Value<'a> {
    Null,
    Integer(i64),
    Text(&'a str),
    Blob(&'a [u8]),
}

pub(super) trait Bind {
    fn value(&self) -> Value<'_>;
}

impl<T: Bind + ?Sized> Bind for &T {
    fn value(&self) -> Value<'_> {
        (**self).value()
    }
}

impl<T: Bind> Bind for Option<T> {
    fn value(&self) -> Value<'_> {
        self.as_ref().map_or(Value::Null, Bind::value)
    }
}

macro_rules! integers {
    ($($t:ty),*) => {$(
        impl Bind for $t {
            fn value(&self) -> Value<'_> {
                Value::Integer(i64::from(*self))
            }
        }
    )*};
}

integers!(u8, u16, u32, i8, i16, i32, i64, bool);

impl Bind for str {
    fn value(&self) -> Value<'_> {
        Value::Text(self)
    }
}

impl Bind for String {
    fn value(&self) -> Value<'_> {
        self.as_str().value()
    }
}

impl Bind for [u8] {
    fn value(&self) -> Value<'_> {
        Value::Blob(self)
    }
}

impl Bind for Vec<u8> {
    fn value(&self) -> Value<'_> {
        self.as_slice().value()
    }
}

impl<const N: usize> Bind for [u8; N] {
    fn value(&self) -> Value<'_> {
        self.as_slice().value()
    }
}

pub(super) type Bindings<'a> = &'a [&'a dyn Bind];

macro_rules! bind {
    ($($value:expr),* $(,)?) => {
        &[$(&$value),*]
    };
}
pub(super) use bind;
