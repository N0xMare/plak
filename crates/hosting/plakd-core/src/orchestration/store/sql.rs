//! Synchronous SQL used by the shared tree row codecs. File admission and
//! transaction ownership stay in the respective adapters.

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod wasm;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::*;
#[cfg(target_arch = "wasm32")]
pub(super) use wasm::*;

pub(crate) trait Sql {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize>;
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
pub(super) use crate::hosted::cloud::sql::sql_i64 as integer_projection;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use integer_projection;
pub(super) use projection;
