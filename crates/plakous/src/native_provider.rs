//! Transport-independent subscription route identity.

/// A built-in Plak-owned subscription integration.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum NativeProvider {
    /// `ChatGPT` subscription access through the pinned Codex compatibility path.
    Codex,
    /// `SuperGrok` subscription access through the pinned xAI compatibility path.
    Xai,
    /// Claude Max OAuth access through the pinned Messages Claude OAuth path.
    Claude,
}

impl NativeProvider {
    /// Returns the stable command-line identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Xai => "xai",
            Self::Claude => "claude",
        }
    }
}

/// Exact provider-advertised native tool presentation admitted for a resolved model.
///
/// This facade-owned type deliberately does not expose provider catalog types. A
/// value is present only when fresh, authenticated evidence for the exact
/// resolved model supplied one of the closed modes understood by this release.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum NativeToolMode {
    /// Expose the ordinary qualified direct tool catalog.
    Direct,
    /// Expose both the ordinary direct catalog and local Code Mode controls.
    CodeMode,
    /// Expose only the local Code Mode controls.
    CodeModeOnly,
}
