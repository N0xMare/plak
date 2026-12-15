//! The vocabulary the prompt text names, and nothing else.
//!
//! These enums are the whole input surface of the prompt text beyond
//! `plakous` itself. A prompt is instruction text plus the facts that shape
//! it, and "does this node call its tools directly or inside a cell" is one of
//! those facts; the operator's configuration vocabulary is not.

/// How a node reaches its tools, as the instruction text sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Composition {
    /// The node calls presented tools directly.
    Direct,
    /// The node calls tools inside a JavaScript `exec` cell.
    CodeModeJs,
    /// The node calls tools inside a Python `exec` cell.
    CodeModePy,
}

/// A child's capability ceiling, as its Start prompt says it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentTier {
    /// Process tools allowed; file writes refused.
    ReadOnly,
    /// Process tools allowed; file writes refused.
    Execute,
    /// Process tools and file writes allowed.
    Mutate,
}

impl AgentTier {
    /// The spelling the Start prompt writes after `Tier:`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Execute => "execute",
            Self::Mutate => "mutate",
        }
    }
}
