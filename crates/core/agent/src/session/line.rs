//! Agent lines: the durable single-agent lineage whose head branch owns the
//! line's processes (spec 01 §5.1, §5.7).
//!
//! Every branch belongs to exactly one line, named in its checkpoint
//! topology. A line starts with the branch that creates it (its id is that
//! branch's id) at generation 1.

/// Longest accepted provenance text of an imported line.
pub const MAX_LINE_PROVENANCE_BYTES: usize = 256;

/// Where a line came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineOrigin {
    /// A new session that continues no other line.
    Created,
    /// A history carried in from another store (an import); the text is
    /// provenance only and names nothing this store can resolve.
    Imported {
        /// Bounded, single-line provenance text.
        provenance: String,
    },
}

impl LineOrigin {
    /// Validates imported provenance text: 1 to 256 bytes, no control
    /// characters.
    #[must_use]
    pub fn imported(provenance: impl Into<String>) -> Option<Self> {
        let provenance = provenance.into();
        (!provenance.is_empty()
            && provenance.len() <= MAX_LINE_PROVENANCE_BYTES
            && !provenance.chars().any(char::is_control))
        .then_some(Self::Imported { provenance })
    }

    /// The canonical stored text, absent for [`Self::Created`].
    #[must_use]
    pub fn encode(&self) -> Option<String> {
        match self {
            Self::Created => None,
            Self::Imported { provenance } => Some(format!("import:{provenance}")),
        }
    }

    /// Decodes canonical stored text.
    #[must_use]
    pub fn decode(text: Option<&str>) -> Option<Self> {
        let Some(text) = text else {
            return Some(Self::Created);
        };
        Self::imported(text.strip_prefix("import:")?)
    }
}
