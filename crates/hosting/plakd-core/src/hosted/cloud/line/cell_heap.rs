//! The deployment's heap bounds of a line's Code Mode cells, read from its
//! `CODE_MODE_HEAP_MIB` variable.

use serde_json::Value;

/// The variable that sets the bounds.
pub const VARIABLE: &str = "CODE_MODE_HEAP_MIB";

/// Most MiB a deployment may set either bound to.
const MAX_MIB: u64 = 4096;
const MIB: u64 = 1024 * 1024;

/// The deployment's heap bounds of Code Mode cells, in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellHeap {
    /// Of each JavaScript cell.
    pub javascript: u64,
    /// Of each Python session.
    pub python: u64,
}

impl Default for CellHeap {
    /// Cloudflare's bounds in a 128 MiB isolate: 16 MiB per JavaScript
    /// cell and 32 MiB per Python session.
    fn default() -> Self {
        Self {
            javascript: 16 * MIB,
            python: 32 * MIB,
        }
    }
}

impl CellHeap {
    /// Parses an optional `CODE_MODE_HEAP_MIB` value (`None` uses the defaults).
    ///
    /// # Errors
    /// Same as [`Self::parse`].
    pub fn parse_optional(document: Option<&str>) -> Result<Self, String> {
        match document {
            None => Ok(Self::default()),
            Some(document) => Self::parse(document),
        }
    }

    /// The bounds `document` sets: a JSON object such as `{"javascript": 64,
    /// "python": 128}` in MiB. A bound the object omits or sets to `null`
    /// keeps its default; an empty document sets none.
    ///
    /// # Errors
    /// Names a document that is not such an object, an unknown key, or a
    /// bound that is not a whole number of MiB from 1 to 4096.
    pub fn parse(document: &str) -> Result<Self, String> {
        let mut heap = Self::default();
        if document.trim().is_empty() {
            return Ok(heap);
        }
        let Value::Object(bounds) = serde_json::from_str(document)
            .map_err(|error| format!("{VARIABLE} is not JSON: {error}"))?
        else {
            return Err(format!(
                "{VARIABLE} must be a JSON object such as {{\"javascript\": 16, \"python\": 32}}"
            ));
        };
        for (key, set) in bounds {
            let bound = match key.as_str() {
                "javascript" => &mut heap.javascript,
                "python" => &mut heap.python,
                _ => {
                    return Err(format!(
                        "{VARIABLE} names {key}; its keys are javascript and python"
                    ));
                }
            };
            if !set.is_null() {
                let Some(mib) = set.as_u64().filter(|mib| (1..=MAX_MIB).contains(mib)) else {
                    return Err(format!("{VARIABLE} {key} is 1 to {MAX_MIB} MiB, not {set}"));
                };
                *bound = mib * MIB;
            }
        }
        Ok(heap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn a_document_sets_each_bound_it_names_and_keeps_the_others() {
        assert_eq!(CellHeap::parse_optional(None), Ok(CellHeap::default()));
        assert_eq!(CellHeap::parse(""), Ok(CellHeap::default()));
        assert_eq!(CellHeap::parse("  "), Ok(CellHeap::default()));
        assert_eq!(CellHeap::parse("{}"), Ok(CellHeap::default()));
        assert_eq!(
            CellHeap::parse(r#"{"javascript": 8}"#),
            Ok(CellHeap {
                javascript: 8 * MIB,
                python: 32 * MIB
            })
        );
        assert_eq!(
            CellHeap::parse(r#"{"javascript": null, "python": 4096}"#),
            Ok(CellHeap {
                javascript: 16 * MIB,
                python: 4096 * MIB
            })
        );
    }

    #[test]
    fn every_malformed_document_is_refused_by_the_variable_name() {
        for (document, reason) in [
            ("{", "is not JSON"),
            ("[16, 32]", "must be a JSON object"),
            ("null", "must be a JSON object"),
            ("16", "must be a JSON object"),
            (r#"{"js": 8}"#, "names js"),
            (r#"{"javascript": 0}"#, "javascript is 1 to 4096 MiB, not 0"),
            (r#"{"python": 4097}"#, "python is 1 to 4096 MiB, not 4097"),
            (r#"{"python": 1.5}"#, "python is 1 to 4096 MiB, not 1.5"),
            (r#"{"python": -1}"#, "python is 1 to 4096 MiB, not -1"),
            (r#"{"python": "32"}"#, "python is 1 to 4096 MiB, not \"32\""),
        ] {
            let refused = CellHeap::parse(document).unwrap_err();
            assert!(
                refused.starts_with("CODE_MODE_HEAP_MIB ") && refused.contains(reason),
                "{document}: {refused}"
            );
        }
    }
}
