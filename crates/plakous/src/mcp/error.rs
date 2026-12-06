//! Typed MCP client errors.

use std::error::Error;
use std::fmt;

/// A named secret a server definition needs, without its value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpSecretRequirement {
    /// Server whose configuration names the secret.
    pub server: String,
    /// Secret name only.
    pub name: String,
}

/// A resolver failure that still names the missing secret once boxed.
#[derive(Debug)]
pub struct McpNamedSecretMissing {
    requirement: McpSecretRequirement,
    message: String,
}

impl McpNamedSecretMissing {
    /// A missing named secret. `message` is operator text and must not carry
    /// the secret value.
    #[must_use]
    pub fn new(
        server: impl Into<String>,
        name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            requirement: McpSecretRequirement {
                server: server.into(),
                name: name.into(),
            },
            message: message.into(),
        }
    }

    /// The server and secret name this failure requires.
    #[must_use]
    pub const fn requirement(&self) -> &McpSecretRequirement {
        &self.requirement
    }
}

impl fmt::Display for McpNamedSecretMissing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for McpNamedSecretMissing {}

/// What part of the MCP client failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum McpErrorKind {
    /// A server definition is invalid.
    Definition,
    /// The server could not start, connect or finish `initialize` in time.
    Startup,
    /// The server refused the credentials (HTTP 401 or 403).
    Authorization,
    /// `tools/list` failed or exceeded its bounds.
    Listing,
    /// The template selection cannot bind against the server's listing.
    Selection,
    /// A request after the handshake failed: a JSON-RPC error, a timeout or
    /// a transport failure.
    Request,
    /// The connection ended: the process exited or the HTTP session expired.
    Closed,
}

/// One MCP client failure.
///
/// The message is operator text: it names servers and tools but never
/// carries secret values or server stderr.
#[derive(Debug)]
pub struct McpError {
    kind: McpErrorKind,
    message: String,
    source: Option<Box<dyn Error + Send + Sync>>,
    secret: Option<Box<McpSecretRequirement>>,
    may_have_acted: bool,
}

impl McpError {
    pub(crate) fn new(kind: McpErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
            secret: None,
            may_have_acted: false,
        }
    }

    pub(crate) fn with_source(
        kind: McpErrorKind,
        message: impl Into<String>,
        source: impl Error + Send + Sync + 'static,
    ) -> Self {
        Self::from_boxed(kind, message, Box::new(source))
    }

    /// A failure caused by `source`; a named-secret requirement inside it is
    /// kept after the source is boxed.
    pub(crate) fn from_boxed(
        kind: McpErrorKind,
        message: impl Into<String>,
        source: Box<dyn Error + Send + Sync>,
    ) -> Self {
        let secret = source
            .downcast_ref::<McpNamedSecretMissing>()
            .map(|missing| Box::new(missing.requirement().clone()));
        Self {
            kind,
            message: message.into(),
            source: Some(source),
            secret,
            may_have_acted: false,
        }
    }

    /// Marks a request that may have reached the server before it failed.
    #[cfg(feature = "mcp")]
    pub(crate) const fn sent(mut self) -> Self {
        self.may_have_acted = true;
        self
    }

    /// Names where the failure happened, such as `mcp server lebop tools/call`.
    #[cfg(feature = "mcp")]
    pub(crate) fn prefixed(mut self, prefix: &str) -> Self {
        self.message = format!("{prefix}: {}", self.message);
        self
    }

    /// A handshake failure: anything but refused credentials is a startup
    /// failure.
    #[cfg(feature = "mcp")]
    pub(crate) const fn during_startup(mut self) -> Self {
        if !matches!(self.kind, McpErrorKind::Authorization) {
            self.kind = McpErrorKind::Startup;
        }
        self
    }

    /// Returns the failure class.
    #[must_use]
    pub const fn kind(&self) -> McpErrorKind {
        self.kind
    }

    /// Returns the operator message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether the failed request may have reached the server and acted.
    #[must_use]
    pub const fn may_have_acted(&self) -> bool {
        self.may_have_acted
    }

    /// The server and secret name when a named secret is missing.
    #[must_use]
    pub fn secret_requirement(&self) -> Option<&McpSecretRequirement> {
        self.secret.as_deref()
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for McpError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn Error + 'static))
    }
}
