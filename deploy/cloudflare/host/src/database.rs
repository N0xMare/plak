use std::cell::{Cell as Counter, RefCell};
use std::collections::BTreeMap;

use js_sys::{Array, ArrayBuffer, Function, Number, Uint8Array};
use wasm_bindgen::{JsCast as _, JsValue, closure::ScopedClosure};

use plakd_core::sql::{
    Bind, Cell, Database, Error, QueryOutcome, Row, STATEMENT_LIMIT, Sql, check_cell, prepare,
};

thread_local! {
    static HOSTS: RefCell<BTreeMap<u32, Function>> = const { RefCell::new(BTreeMap::new()) };
    static NEXT: Counter<u32> = const { Counter::new(1) };
}

/// The isolate-local Durable Object SQLite receiver.
///
/// The Rust handle holds an opaque id so JavaScript references are never
/// transported across threads or isolates.
pub(crate) struct DoDatabase(u32);

impl DoDatabase {
    /// Registers the trusted callback for the current object.
    ///
    /// For ("transaction", callback) it uses storage.transactionSync and
    /// throws on a false Rust result; it returns true only on commit.
    /// It takes ("run" or "select", statement, bindings) inside that callback,
    /// returning `changes()` or an iterable of raw positional rows respectively,
    /// and ("query", statement, max rows), returning the JSON of a
    /// [`QueryOutcome`].
    pub(crate) fn new(host: Function) -> Result<Self, Error> {
        let id = NEXT.with(|next| {
            let id = next.get();
            next.set(id.checked_add(1).ok_or(Error::Limit)?);
            Ok(id)
        })?;
        HOSTS.with_borrow_mut(|hosts| hosts.insert(id, host));
        Ok(Self(id))
    }
}

impl Drop for DoDatabase {
    fn drop(&mut self) {
        HOSTS.with_borrow_mut(|hosts| hosts.remove(&self.0));
    }
}

/// A closure-scoped Durable Object transaction.
pub(crate) struct DoTransaction<'a>(&'a Function);

// Keep the JS boundary out of each caller's transaction specialization.
#[inline(never)]
fn transact(id: u32, operation: &mut dyn FnMut(&DoTransaction<'_>) -> bool) -> Result<(), Error> {
    let host = HOSTS
        .with_borrow(|hosts| hosts.get(&id).cloned())
        .ok_or(Error::Unavailable)?;
    let mut run = || operation(&DoTransaction(&host));
    let callback = ScopedClosure::<dyn FnMut() -> bool>::borrow_mut_aborting(&mut run);
    let ack = host
        .call2(
            &JsValue::UNDEFINED,
            &JsValue::from_str("transaction"),
            callback.as_js_value(),
        )
        .map_err(|error| js_sql_error(&error))?;
    if ack.as_bool() == Some(true) {
        Ok(())
    } else {
        Err(Error::Unavailable)
    }
}

impl Database for DoDatabase {
    type Tx<'a> = DoTransaction<'a>;

    fn transaction<T, E: From<Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut operation = Some(operation);
        let mut result = None;
        let acknowledgement = transact(self.0, &mut |tx| {
            let value = operation
                .take()
                .ok_or_else(|| E::from(Error::Unavailable))
                .and_then(|operation| operation(tx));
            let success = value.is_ok();
            result = Some(value);
            success
        });
        match result {
            Some(Ok(value)) if acknowledgement.is_ok() => Ok(value),
            Some(Err(error)) => Err(error),
            _ => Err(acknowledgement.err().unwrap_or(Error::Unavailable).into()),
        }
    }
}

impl DoTransaction<'_> {
    fn call(&self, kind: &str, statement: &str, binds: &[Bind<'_>]) -> Result<JsValue, Error> {
        let statement = prepare(statement, binds)?;
        let args = Array::new();
        for value in binds {
            let value = match *value {
                Bind::Null => JsValue::NULL,
                Bind::I64(value) => JsValue::from_str(&value.to_string()),
                Bind::U64(value) => Uint8Array::from(value.to_be_bytes().as_slice())
                    .buffer()
                    .into(),
                Bind::Text(value) => JsValue::from_str(value),
                Bind::Blob(value) => Uint8Array::from(value).buffer().into(),
            };
            args.push(&value);
        }
        self.0
            .call3(
                &JsValue::UNDEFINED,
                &JsValue::from_str(kind),
                &JsValue::from_str(&statement),
                args.as_ref(),
            )
            .map_err(|error| js_sql_error(&error))
    }
}

impl Sql for DoTransaction<'_> {
    fn run(&self, statement: &str, binds: &[Bind<'_>]) -> Result<usize, Error> {
        let changed = self.call("run", statement, binds)?;
        if !Number::is_safe_integer(&changed) {
            return Err(Error::Shape);
        }
        let changed = changed.as_f64().ok_or(Error::Shape)?;
        if !(0.0..=f64::from(u32::MAX)).contains(&changed) {
            return Err(Error::Shape);
        }
        #[expect(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "checked nonnegative integer within u32"
        )]
        Ok(changed as usize)
    }

    fn query(&self, statement: &str, max_rows: usize) -> Result<QueryOutcome, Error> {
        if statement.len() > STATEMENT_LIMIT {
            return Err(Error::Limit);
        }
        #[expect(clippy::cast_precision_loss, reason = "a row bound is far below 2^53")]
        let reply = self
            .0
            .call3(
                &JsValue::UNDEFINED,
                &JsValue::from_str("query"),
                &JsValue::from_str(statement),
                &JsValue::from_f64(max_rows as f64),
            )
            .map_err(|error| js_sql_error(&error))?
            .as_string()
            .ok_or(Error::Shape)?;
        serde_json::from_str(&reply).map_err(|_| Error::Shape)
    }

    fn visit(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        mut visit: impl FnMut(&Row) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.visit_rows(statement, binds, &mut visit)
    }
}

impl DoTransaction<'_> {
    #[inline(never)]
    fn visit_rows(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        visit: &mut dyn FnMut(&Row) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let rows = self.call("select", statement, binds)?;
        for row in js_sys::try_iter(&rows)
            .map_err(|error| js_sql_error(&error))?
            .ok_or(Error::Shape)?
        {
            let row: Array = row
                .map_err(|error| js_sql_error(&error))?
                .dyn_into()
                .map_err(|_| Error::Shape)?;
            visit(&Row::new(
                row.iter()
                    .map(|value| cell(&value))
                    .collect::<Result<_, _>>()?,
            ))?;
        }
        Ok(())
    }
}

fn cell(value: &JsValue) -> Result<Cell, Error> {
    if value.is_null() {
        Ok(Cell::Null)
    } else if let Some(value) = value.as_string() {
        check_cell(value.len())?;
        Ok(Cell::Text(value))
    } else if let Some(buffer) = value.dyn_ref::<ArrayBuffer>() {
        let bytes = Uint8Array::new(buffer.as_ref());
        check_cell(bytes.length() as usize)?;
        Ok(Cell::Blob(bytes.to_vec()))
    } else {
        // No Number can prove that the engine did not round a wide integer.
        Err(Error::Shape)
    }
}

fn js_sql_error(value: &JsValue) -> Error {
    let property = |name| {
        js_sys::Reflect::get(value, &JsValue::from_str(name))
            .ok()
            .and_then(|value| value.as_string())
    };
    if property("code").as_deref() == Some("SQLITE_FULL")
        || property("message")
            .or_else(|| value.as_string())
            .is_some_and(|message| message == "SQLITE_FULL" || message.ends_with(": SQLITE_FULL"))
    {
        Error::StorageFull
    } else {
        Error::Unavailable
    }
}
