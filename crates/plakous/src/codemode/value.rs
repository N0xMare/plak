//! The value crossing between a cell and its host.

use serde_json::Value;

/// Deepest container nesting a tool input or result may have. A deeper value
/// is refused for its one call, inside the cell.
pub const MAX_CELL_VALUE_DEPTH: usize = 40;

/// The container nesting of `value`: zero for a scalar. Iterative, so an
/// arbitrarily deep value cannot exhaust the stack.
#[must_use]
pub fn json_depth(value: &Value) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(value, 0_usize)];
    while let Some((value, depth)) = pending.pop() {
        let children: Box<dyn Iterator<Item = &Value>> = match value {
            Value::Array(items) => Box::new(items.iter()),
            Value::Object(map) => Box::new(map.values()),
            _ => continue,
        };
        deepest = deepest.max(depth + 1);
        pending.extend(children.map(|child| (child, depth + 1)));
    }
    deepest
}

/// A tool result for a cell: JSON, or Python data JSON cannot carry.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum CellValue {
    /// JSON null or Python None.
    Null,
    /// A boolean.
    Bool(bool),
    /// A signed 64-bit integer.
    Int(i64),
    /// An integer outside `i64`, in decimal.
    BigInt(String),
    /// A floating-point number.
    Float(f64),
    /// A UTF-8 string.
    Str(String),
    /// Binary data (Python `bytes`).
    Bytes(Vec<u8>),
    /// An ordered sequence.
    List(Vec<CellValue>),
    /// String-keyed dictionary entries.
    Dict(Vec<(String, CellValue)>),
    /// A named record with ordered fields (a Python named tuple).
    Record {
        /// Record type name.
        name: String,
        /// Field names and values.
        fields: Vec<(String, CellValue)>,
    },
}

impl From<Value> for CellValue {
    fn from(value: Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(value) => Self::Bool(value),
            Value::Number(number) => {
                if let Some(value) = number.as_i64() {
                    Self::Int(value)
                } else if let Some(value) = number.as_u64() {
                    Self::BigInt(value.to_string())
                } else {
                    Self::Float(number.as_f64().unwrap_or(f64::NAN))
                }
            }
            Value::String(value) => Self::Str(value),
            Value::Array(values) => Self::List(values.into_iter().map(Self::from).collect()),
            Value::Object(map) => Self::Dict(
                map.into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            ),
        }
    }
}

impl TryFrom<CellValue> for Value {
    type Error = String;

    /// The JSON form of a value; bytes and records have none.
    fn try_from(value: CellValue) -> Result<Self, String> {
        Ok(match value {
            CellValue::Null => Self::Null,
            CellValue::Bool(value) => Self::Bool(value),
            CellValue::Int(value) => Self::from(value),
            CellValue::BigInt(value) => Self::from(
                value
                    .parse::<u64>()
                    .map_err(|_| "cell integer has no JSON form".to_owned())?,
            ),
            CellValue::Float(value) => serde_json::Number::from_f64(value)
                .map(Self::Number)
                .ok_or_else(|| "cell float has no JSON form".to_owned())?,
            CellValue::Str(value) => Self::String(value),
            CellValue::List(values) => Self::Array(
                values
                    .into_iter()
                    .map(Self::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            CellValue::Dict(entries) => Self::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| Ok((key, Self::try_from(value)?)))
                    .collect::<Result<_, String>>()?,
            ),
            CellValue::Bytes(_) | CellValue::Record { .. } => {
                return Err("cell value has no JSON form".into());
            }
        })
    }
}
