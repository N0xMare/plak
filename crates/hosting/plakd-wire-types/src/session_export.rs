//! The session export document's envelope: what every version shares, so a
//! client can admit and carry a document it does not decode (chapter 00,
//! persisted versions; chapter 02 section 2.5.1).
//!
//! The hosted Home writes [`VERSION`]. A reader admits documents of
//! [`VERSION`] and [`PREVIOUS_VERSION`]; the previous version is kept for one
//! bump only. Any change to the document, including the history and binding
//! encodings it embeds, bumps [`VERSION`].

use serde::Deserialize;

/// The document's `format` value.
pub const FORMAT: &str = "plak-session-export";
/// The version the hosted Home writes and imports.
pub const VERSION: u32 = 16;
/// The immediately previous version, which a reader still admits.
pub const PREVIOUS_VERSION: u32 = 15;
/// The only `kind` a document carrying one session has.
pub const PORTABLE_SESSION: &str = "portable_session";

/// The fields every admitted version places at the top level. Anything else
/// in the document is the version's own body.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Envelope {
    /// [`FORMAT`].
    pub format: String,
    /// The document version.
    pub version: u32,
    /// [`PORTABLE_SESSION`]; version 13 also reserved `host_upgrade`.
    #[serde(default)]
    pub kind: Option<String>,
    /// The title the user gave the session, if any.
    #[serde(default)]
    pub title: Option<String>,
}

impl Envelope {
    /// Reads the envelope of a JSON document.
    ///
    /// # Errors
    /// Returns the JSON error when the text is not an object with the
    /// envelope's fields.
    pub fn read(document: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(document)
    }

    /// Whether a reader of this build admits the document: the export
    /// format at the current or previous version, carrying one portable
    /// session.
    #[must_use]
    pub fn admitted(&self) -> bool {
        self.format == FORMAT
            && matches!(self.version, VERSION | PREVIOUS_VERSION)
            && self.kind.as_deref() == Some(PORTABLE_SESSION)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit tests")]
mod tests {
    use super::*;

    fn envelope(text: &str) -> Envelope {
        Envelope::read(text.as_bytes()).expect("an envelope")
    }

    #[test]
    fn the_current_and_previous_versions_of_a_portable_session_are_admitted() {
        for version in [VERSION, PREVIOUS_VERSION] {
            let text = format!(
                r#"{{"format":"plak-session-export","version":{version},"kind":"portable_session","history":{{}}}}"#
            );
            assert!(envelope(&text).admitted(), "{version}");
        }
        for text in [
            r#"{"format":"plak-session-export","version":14,"kind":"portable_session"}"#,
            r#"{"format":"plak-session-export","version":17,"kind":"portable_session"}"#,
            r#"{"format":"plak-session-export","version":16,"kind":"host_upgrade"}"#,
            r#"{"format":"plak-session-export","version":16}"#,
            r#"{"format":"plak-other","version":16,"kind":"portable_session"}"#,
        ] {
            assert!(!envelope(text).admitted(), "{text}");
        }
        assert!(Envelope::read(b"[]").is_err());
    }
}
