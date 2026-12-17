//! Transport constraints of the synchronous SQL host.

use super::{Bindings, Value};

// Documented SQLite-backed Durable Object limit for a string, BLOB, or row.
pub(in crate::sessions::store) const MAX_VALUE: usize = 2_000_000;
const MAX_SQL: usize = 100_000;
const MAX_BINDINGS: usize = 100;
pub(in crate::sessions::store) const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

pub(in crate::sessions::store) const fn cell_fits(payload: usize) -> bool {
    payload <= MAX_VALUE
}

// Conservatively allow up to one SQLite varint per serial type and one for
// the record header length. The engine enforces the actual encoded row limit.
pub(super) struct RowBudget(usize);

impl RowBudget {
    pub(super) const fn new() -> Self {
        Self(MAX_VALUE - 9)
    }

    pub(super) fn add(&mut self, payload: usize) -> bool {
        let Some(remaining) = self.0.checked_sub(payload.saturating_add(9)) else {
            return false;
        };
        self.0 = remaining;
        true
    }
}

pub(in crate::sessions::store) fn bound_row_fits(bindings: Bindings<'_>) -> bool {
    let mut budget = RowBudget::new();
    bindings.iter().all(|bind| {
        budget.add(match bind.value() {
            Value::Null => 0,
            Value::Integer(_) => 8,
            Value::Text(text) => text.len(),
            Value::Blob(bytes) => bytes.len(),
        })
    })
}

pub(in crate::sessions::store) fn within_limits(sql: &str, bindings: Bindings<'_>) -> bool {
    sql.len() <= MAX_SQL
        && bindings.len() <= MAX_BINDINGS
        && bindings.iter().all(|bind| match bind.value() {
            Value::Text(text) => cell_fits(text.len()),
            Value::Blob(bytes) => cell_fits(bytes.len()),
            _ => true,
        })
}

/// Supply wide integers as decimal text and let SQLite convert them before
/// evaluating the expression. The input is repository SQL, never client SQL.
pub(in crate::sessions::store) fn exact_bindings<'a>(
    sql: &'a str,
    bindings: Bindings<'_>,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    if !bindings.iter().any(|bind| {
        matches!(bind.value(), Value::Integer(n) if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n))
    }) {
        return Cow::Borrowed(sql);
    }
    let mut output = String::with_capacity(sql.len());
    let mut quote = None;
    let mut rest = sql;
    while let Some((offset, token)) = rest
        .char_indices()
        .find(|&(_, c)| matches!(c, '?' | '\'' | '"' | '-' | '/'))
    {
        output.push_str(&rest[..offset]);
        rest = &rest[offset + 1..];
        match token {
            '-' if quote.is_none() && rest.starts_with('-') => {
                let end = rest.find('\n').unwrap_or(rest.len());
                output.push('-');
                output.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            '/' if quote.is_none() && rest.starts_with('*') => {
                let end = rest[1..].find("*/").map_or(rest.len(), |end| end + 3);
                output.push('/');
                output.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            '?' if quote.is_none() => {
                let digits =
                    rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                let (number, tail) = rest.split_at(digits);
                let binding = number
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|n| bindings.get(n));
                if matches!(binding.map(|bind| bind.value()), Some(Value::Integer(n)) if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n))
                {
                    output.push_str("CAST(?");
                    output.push_str(number);
                    output.push_str(" AS INTEGER)");
                } else {
                    output.push('?');
                    output.push_str(number);
                }
                rest = tail;
            }
            '\'' | '"' => {
                if quote == Some(token) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(token);
                }
                output.push(token);
            }
            _ => output.push(token),
        }
    }
    output.push_str(rest);
    Cow::Owned(output)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_BINDINGS, MAX_SAFE_INTEGER, MAX_SQL, MAX_VALUE, RowBudget, bound_row_fits, cell_fits,
        exact_bindings, within_limits,
    };
    use crate::sessions::store::sqlite::sql::{Bind, bind};
    use rusqlite::{Connection, params};

    #[test]
    fn transport_limits_apply_to_encoded_bytes_and_parameter_count() {
        assert!(within_limits(&" ".repeat(MAX_SQL), &[]));
        assert!(!within_limits(&" ".repeat(MAX_SQL + 1), &[]));
        let values = [&0 as &dyn Bind; MAX_BINDINGS + 1];
        assert!(within_limits("SELECT 1", &values[..MAX_BINDINGS]));
        assert!(!within_limits("SELECT 1", &values));
        let text = "é".repeat(MAX_VALUE / 2);
        assert!(within_limits("SELECT ?1", bind![&text]));
        assert!(!within_limits("SELECT ?1", bind![text + "x"]));
        let bytes = vec![0_u8; MAX_VALUE + 1];
        assert!(within_limits("SELECT ?1", bind![&bytes[..MAX_VALUE]]));
        assert!(!within_limits("SELECT ?1", bind![bytes]));
    }

    #[test]
    fn row_budget_checks_combined_cells_and_header() {
        let mut budget = RowBudget::new();
        assert!(budget.add(MAX_VALUE / 2));
        assert!(budget.add(MAX_VALUE / 2 - 27));
        assert!(!budget.add(0));
        assert!(!RowBudget::new().add(usize::MAX));
        let half = vec![0_u8; MAX_VALUE / 2];
        assert!(bound_row_fits(bind![half.as_slice()]));
        assert!(!bound_row_fits(bind![half.as_slice(), half.as_slice()]));
    }

    #[test]
    fn result_cells_do_not_share_the_stored_row_budget() {
        let payload = vec![0; MAX_VALUE - 18];
        let digest = [0; 32];
        assert!(bound_row_fits(bind![payload.as_slice()]));
        assert!(!bound_row_fits(bind![
            1,
            39,
            digest.as_slice(),
            payload.as_slice()
        ]));
        assert!(
            [8, 8, digest.len(), payload.len()]
                .into_iter()
                .all(cell_fits)
        );
        assert!(cell_fits(MAX_VALUE));
        assert!(!cell_fits(MAX_VALUE + 1));
    }

    #[test]
    fn wide_binds_reach_sqlite_as_integers() -> rusqlite::Result<()> {
        let connection = Connection::open_in_memory()?;
        let original =
            "SELECT -- ' ?2\nCAST(?1 AS TEXT), /* \" ?1 */ typeof(?2), CAST(?2 AS TEXT), '?2'";
        let positive = MAX_SAFE_INTEGER + 2;
        let negative = i64::MIN;
        let sql = exact_bindings(original, bind![positive, negative]);
        assert!(sql.contains("-- ' ?2\n"));
        assert!(sql.contains("/* \" ?1 */"));
        let row = connection.query_row(
            &sql,
            params![positive.to_string(), negative.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        assert_eq!(
            row,
            (
                positive.to_string(),
                "integer".into(),
                negative.to_string(),
                "?2".into()
            )
        );
        Ok(())
    }
}
