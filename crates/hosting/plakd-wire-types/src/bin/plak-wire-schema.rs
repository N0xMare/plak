//! `plak-wire-schema`: prints the protocol 14 JSON Schema (draft 2020-12) for
//! both frame directions, as one pretty JSON document. The document carries no
//! build identity (`binary_id` is null), so it is the same on every build of a
//! source revision. `plak-wire-schema wire schema` is accepted too, so a client
//! tool that runs `<PLAK_BIN> wire schema` can name this binary.

use std::fmt;
use std::io::Write as _;

/// Printed by `main`'s error exit as `Error: <message>`.
struct Failure(String);

impl fmt::Debug for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn main() -> Result<(), Failure> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !matches!(
        arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        [] | ["wire", "schema"]
    ) {
        return Err(Failure("usage: plak-wire-schema [wire schema]".to_owned()));
    }
    let document = serde_json::to_string_pretty(&plakd_wire_types::v14::schema(None))
        .map_err(|error| Failure(error.to_string()))?;
    writeln!(std::io::stdout().lock(), "{document}")
        .map_err(|error| Failure(format!("stdout: {error}")))
}
