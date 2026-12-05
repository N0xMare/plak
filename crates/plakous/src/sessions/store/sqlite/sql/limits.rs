//! Transport constraints of the synchronous SQL host.

use super::{Bindings, Value};

pub(super) const MAX_VALUE: usize = 8 * 1024 * 1024;
const MAX_SQL: usize = 100_000;
const MAX_BINDINGS: usize = 100;
pub(super) const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

pub(super) fn within_limits(sql: &str, bindings: Bindings<'_>) -> bool {
    sql.len() <= MAX_SQL
        && bindings.len() <= MAX_BINDINGS
        && bindings.iter().all(|bind| match bind.value() {
            Value::Text(text) => text.len() <= MAX_VALUE,
            Value::Blob(bytes) => bytes.len() <= MAX_VALUE,
            _ => true,
        })
}

/// Supply wide integers as decimal text and let SQLite convert them before
/// evaluating the expression. The input is repository SQL, never client SQL.
pub(super) fn exact_bindings<'a>(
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
        .find(|&(_, c)| matches!(c, '?' | '\'' | '"'))
    {
        output.push_str(&rest[..offset]);
        rest = &rest[offset + 1..];
        match token {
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
        MAX_BINDINGS, MAX_SAFE_INTEGER, MAX_SQL, MAX_VALUE, exact_bindings, within_limits,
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
    fn wide_binds_reach_sqlite_as_integers() -> rusqlite::Result<()> {
        let connection = Connection::open_in_memory()?;
        let original = "SELECT CAST(?1 AS TEXT), typeof(?2), CAST(?2 AS TEXT), '?2'";
        let positive = MAX_SAFE_INTEGER + 2;
        let negative = i64::MIN;
        let sql = exact_bindings(original, bind![positive, negative]);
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
