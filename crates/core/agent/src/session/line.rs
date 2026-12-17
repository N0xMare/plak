//! Agent lines: the durable single-agent lineage whose head branch owns the
//! line's processes (spec 01 §5.1, §5.7).
//!
//! Every branch belongs to exactly one line, named in its checkpoint
//! topology. A line starts with the branch that creates it (a genesis or an
//! ordinary fork; its id is that branch's id) at generation 1. A rebind or a
//! same-store carry moves the head to its target and adds one to the
//! generation in the same transaction that publishes the target. A commit on
//! any branch that is not its line's head at its own generation is refused
//! with [`super::SessionStoreError::NotLineHead`].

use super::{CheckpointId, SessionRef};
use plakous_model::{BranchId, LineId, SessionId};

/// Longest accepted provenance text of an imported line.
pub const MAX_LINE_PROVENANCE_BYTES: usize = 256;

/// Where a line came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineOrigin {
    /// A new session that continues no other line.
    Created,
    /// An ordinary or recompiling fork of another line's branch.
    Forked {
        /// The source branch's line.
        line: LineId,
        /// The source branch.
        source: SessionRef,
        /// The exact source checkpoint.
        checkpoint: CheckpointId,
    },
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
            Self::Forked {
                line,
                source,
                checkpoint,
            } => Some(format!(
                "fork:{line}:{}:{}:{checkpoint}",
                source.session_id(),
                source.branch_id()
            )),
            Self::Imported { provenance } => Some(format!("import:{provenance}")),
        }
    }

    /// Decodes canonical stored text.
    #[must_use]
    pub fn decode(text: Option<&str>) -> Option<Self> {
        let Some(text) = text else {
            return Some(Self::Created);
        };
        if let Some(provenance) = text.strip_prefix("import:") {
            return Self::imported(provenance);
        }
        let mut parts = text.strip_prefix("fork:")?.split(':');
        let line = parts.next()?.parse::<LineId>().ok()?;
        let session = parts.next()?.parse::<SessionId>().ok()?;
        let branch = parts.next()?.parse::<BranchId>().ok()?;
        let checkpoint = parts.next()?.parse::<CheckpointId>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let origin = Self::Forked {
            line,
            source: SessionRef::new(session, branch),
            checkpoint,
        };
        (origin.encode().as_deref() == Some(text)).then_some(origin)
    }
}
