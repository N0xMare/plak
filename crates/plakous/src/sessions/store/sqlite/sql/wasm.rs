use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;

use js_sys::{Array, ArrayBuffer, Function, Number, Uint8Array};
use wasm_bindgen::{JsCast, JsValue, closure::ScopedClosure};

use super::limits::{MAX_SAFE_INTEGER, bound_row_fits, cell_fits, exact_bindings, within_limits};
use super::{Bindings, SessionStoreError, Sql, Value};

thread_local! {
    static HOSTS: RefCell<BTreeMap<u32, Function>> = const { RefCell::new(BTreeMap::new()) };
    static NEXT: Cell<u32> = const { Cell::new(1) };
}

struct HostId(u32);
impl Drop for HostId {
    fn drop(&mut self) {
        HOSTS.with_borrow_mut(|hosts| hosts.remove(&self.0));
    }
}

/// The semantic store is Send + Sync, but its JS receiver is isolate-local.
#[derive(Clone)]
pub(in crate::sessions::store) struct Connection(Arc<HostId>);

impl Connection {
    pub(in crate::sessions::store) fn new(host: Function) -> Result<Self, SessionStoreError> {
        let id = NEXT.with(|next| {
            let id = next.get();
            next.set(
                id.checked_add(1)
                    .ok_or(SessionStoreError::BackendUnavailable)?,
            );
            Ok::<_, SessionStoreError>(id)
        })?;
        HOSTS.with_borrow_mut(|hosts| hosts.insert(id, host));
        Ok(Self(Arc::new(HostId(id))))
    }

    fn host(&self) -> Result<Function, SqlError> {
        HOSTS
            .with_borrow(|hosts| hosts.get(&self.0.0).cloned())
            .ok_or(SqlError::Host)
    }

    fn call(&self, kind: &str, sql: &str, bindings: Bindings<'_>) -> Result<JsValue, SqlError> {
        if !within_limits(sql, bindings) {
            return Err(SqlError::Limit);
        }
        let sql = exact_bindings(sql, bindings);
        if !within_limits(&sql, bindings) {
            return Err(SqlError::Limit);
        }
        let values = Array::new();
        for bind in bindings {
            let value = match bind.value() {
                Value::Null => JsValue::NULL,
                Value::Integer(value) => match i32::try_from(value) {
                    Ok(n) => JsValue::from(n),
                    Err(_) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) =>
                    {
                        #[expect(clippy::cast_precision_loss, reason = "checked JS safe integer")]
                        JsValue::from_f64(value as f64)
                    }
                    Err(_) => JsValue::from_str(&value.to_string()),
                },
                Value::Text(value) => JsValue::from_str(value),
                Value::Blob(bytes) => Uint8Array::from(bytes).buffer().into(),
            };
            values.push(&value);
        }
        self.host()?
            .call3(
                &JsValue::UNDEFINED,
                &JsValue::from_str(kind),
                &JsValue::from_str(&sql),
                values.as_ref(),
            )
            .map_err(|_| SqlError::Host)
    }
}

impl Sql for Connection {
    fn run(&self, sql: &str, bindings: Bindings<'_>) -> Result<usize, SqlError> {
        // Session writes bind one row at a time. Include all binds in the
        // estimate; SQLite is responsible for the final encoded record.
        if !bound_row_fits(bindings) {
            return Err(SqlError::Limit);
        }
        let changed = self.call("run", sql, bindings)?;
        usize::try_from(integer(&changed)?).map_err(|_| SqlError::Shape)
    }

    fn batch(&self, sql: &str) -> Result<(), SqlError> {
        self.call("batch", sql, &[])?;
        Ok(())
    }

    fn select(&self, sql: &str) -> Result<Statement<'_>, SqlError> {
        Ok(Statement {
            connection: self,
            sql: sql.to_owned(),
        })
    }

    fn one<T>(
        &self,
        sql: &str,
        bindings: Bindings<'_>,
        read: impl FnOnce(&Row<'_>) -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        let mut stmt = self.select(sql)?;
        let mut rows = stmt.scan(bindings)?;
        let result = read(rows.next()?.ok_or(SqlError::NoRows)?)?;
        if rows.next()?.is_some() {
            return Err(SqlError::Shape);
        }
        Ok(result)
    }

    fn write<T>(
        &mut self,
        operation: impl FnOnce(&Self) -> Result<T, SessionStoreError>,
    ) -> Result<T, SessionStoreError> {
        let host = self.host().map_err(map_error)?;
        let mut operation = Some(operation);
        let mut result = None;
        let accepted = {
            let mut run = || {
                let Some(operation) = operation.take() else {
                    result = Some(Err(SessionStoreError::BackendUnavailable));
                    return false;
                };
                let value = operation(self);
                let success = value.is_ok();
                result = Some(value);
                success
            };
            let callback = ScopedClosure::<dyn FnMut() -> bool>::borrow_mut_aborting(&mut run);
            host.call2(
                &JsValue::UNDEFINED,
                &JsValue::from_str("transaction"),
                callback.as_js_value(),
            )
            .ok()
            .and_then(|value| value.as_bool())
                == Some(true)
        };
        match result {
            Some(Ok(result)) if accepted => Ok(result),
            Some(Err(error)) => Err(error),
            _ => Err(SessionStoreError::BackendUnavailable),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::sessions::store) enum SqlError {
    NoRows,
    Shape,
    Limit,
    Host,
}

pub(in crate::sessions::store) const fn invalid_integer(_index: usize) -> SqlError {
    SqlError::Shape
}

pub(in crate::sessions::store) fn map_error(error: SqlError) -> SessionStoreError {
    match error {
        SqlError::NoRows | SqlError::Shape => SessionStoreError::corrupt(),
        // The host port cannot classify host exceptions as precisely as rusqlite.
        // Refuse limits like native SQLITE_TOOBIG, not as physical disk pressure.
        SqlError::Limit | SqlError::Host => SessionStoreError::BackendUnavailable,
    }
}

pub(in crate::sessions::store) trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>, SqlError>;
}

impl<T> OptionalExtension<T> for Result<T, SqlError> {
    fn optional(self) -> Result<Option<T>, SqlError> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(SqlError::NoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub(in crate::sessions::store) struct Statement<'a> {
    connection: &'a Connection,
    sql: String,
}

impl Statement<'_> {
    pub(in crate::sessions::store) fn scan(
        &mut self,
        bindings: Bindings<'_>,
    ) -> Result<Rows<'_>, SqlError> {
        let cursor = self.connection.call("select", &self.sql, bindings)?;
        let cursor = js_sys::try_iter(&cursor)
            .map_err(|_| SqlError::Host)?
            .ok_or(SqlError::Shape)?;
        Ok(Rows {
            cursor,
            current: Row {
                cells: Vec::new(),
                scope: PhantomData,
            },
        })
    }
}

pub(in crate::sessions::store) struct Rows<'a> {
    cursor: js_sys::IntoIter,
    current: Row<'a>,
}

impl Rows<'_> {
    pub(in crate::sessions::store) fn next(&mut self) -> Result<Option<&Row<'_>>, SqlError> {
        let Some(row) = self.cursor.next() else {
            return Ok(None);
        };
        let row: Array = row
            .map_err(|_| SqlError::Host)?
            .dyn_into()
            .map_err(|_| SqlError::Shape)?;
        self.current.cells = row
            .iter()
            .map(|value| CellValue::decode(&value))
            .collect::<Result<_, _>>()?;
        Ok(Some(&self.current))
    }
}

pub(in crate::sessions::store) struct Row<'a> {
    cells: Vec<CellValue>,
    scope: PhantomData<&'a ()>,
}

impl Row<'_> {
    pub(in crate::sessions::store) fn get<I: ColumnIndex, T: Decode>(
        &self,
        index: I,
    ) -> Result<T, SqlError> {
        T::read(self.cells.get(index.index()).ok_or(SqlError::Shape)?)
    }
}

pub(in crate::sessions::store) trait ColumnIndex {
    fn index(self) -> usize;
}

impl ColumnIndex for usize {
    fn index(self) -> usize {
        self
    }
}

pub(in crate::sessions::store) fn blob<'a>(
    row: &'a Row<'_>,
    index: usize,
) -> Result<&'a [u8], SqlError> {
    match row.cells.get(index) {
        Some(CellValue::Blob(bytes)) => Ok(bytes),
        _ => Err(SqlError::Shape),
    }
}

pub(in crate::sessions::store) enum CellValue {
    Null,
    Integer(i64),
    Text(String),
    Blob(Vec<u8>),
}

impl CellValue {
    fn decode(value: &JsValue) -> Result<Self, SqlError> {
        if value.is_null() {
            Ok(Self::Null)
        } else if let Some(value) = value.as_string() {
            require_cell_limit(value.len())?;
            Ok(Self::Text(value))
        } else if let Some(value) = value.dyn_ref::<ArrayBuffer>() {
            let bytes = Uint8Array::new(value.as_ref());
            require_cell_limit(bytes.length() as usize)?;
            Ok(Self::Blob(bytes.to_vec()))
        } else {
            integer(value).map(Self::Integer)
        }
    }
}

fn require_cell_limit(bytes: usize) -> Result<(), SqlError> {
    cell_fits(bytes).then_some(()).ok_or(SqlError::Limit)
}

fn integer(value: &JsValue) -> Result<i64, SqlError> {
    if !Number::is_safe_integer(value) {
        return Err(SqlError::Shape);
    }
    #[expect(clippy::cast_possible_truncation, reason = "checked JS safe integer")]
    value
        .as_f64()
        .map(|number| number as i64)
        .ok_or(SqlError::Shape)
}

pub(in crate::sessions::store) trait Decode: Sized {
    fn read(value: &CellValue) -> Result<Self, SqlError>;
}

impl<T: Decode> Decode for Option<T> {
    fn read(value: &CellValue) -> Result<Self, SqlError> {
        match value {
            CellValue::Null => Ok(None),
            value => T::read(value).map(Some),
        }
    }
}

impl Decode for i64 {
    fn read(value: &CellValue) -> Result<Self, SqlError> {
        match value {
            CellValue::Integer(n) => Ok(*n),
            _ => Err(SqlError::Shape),
        }
    }
}

macro_rules! narrow_integer {
    ($($t:ty),*) => {$(
        impl Decode for $t {
            fn read(value: &CellValue) -> Result<Self, SqlError> {
                Self::try_from(i64::read(value)?).map_err(|_| SqlError::Shape)
            }
        }
    )*};
}
narrow_integer!(u8, u16, u32, i32, usize);

impl Decode for bool {
    fn read(value: &CellValue) -> Result<Self, SqlError> {
        Ok(i64::read(value)? != 0)
    }
}

impl Decode for String {
    fn read(value: &CellValue) -> Result<Self, SqlError> {
        match value {
            CellValue::Text(text) => Ok(text.clone()),
            _ => Err(SqlError::Shape),
        }
    }
}

impl Decode for Vec<u8> {
    fn read(value: &CellValue) -> Result<Self, SqlError> {
        match value {
            CellValue::Blob(bytes) => Ok(bytes.clone()),
            _ => Err(SqlError::Shape),
        }
    }
}
