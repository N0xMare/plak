//! Provider-owned non-inference reads for the credential gateway health check.

use crate::transport::HeaderMap;

/// A reviewed GET and its non-credential headers. The caller adds only custody
/// placeholders; the gateway checks the existing exact upstream pin.
pub struct ProbeRead {
    /// Exact provider origin.
    pub origin: &'static str,
    /// Path and query for the authenticated read.
    pub path: String,
    /// Reviewed non-credential request headers.
    pub headers: HeaderMap,
}

impl ProbeRead {
    #[cfg(any(
        feature = "openai",
        feature = "anthropic",
        feature = "xai",
        feature = "openrouter"
    ))]
    pub(crate) fn new(origin: &'static str, path: impl Into<String>, headers: HeaderMap) -> Self {
        Self {
            origin,
            path: path.into(),
            headers,
        }
    }

    /// Returns the compiled probe for this account kind, with no fallback.
    #[must_use]
    pub fn for_kind(kind: &str) -> Option<Self> {
        match kind {
            #[cfg(feature = "openai")]
            "openai" => Some(crate::openai::models_probe()),
            #[cfg(feature = "anthropic")]
            "anthropic" => Some(crate::anthropic::models_probe()),
            #[cfg(feature = "xai")]
            "xai-api" => Some(crate::xai::models_probe()),
            #[cfg(feature = "openrouter")]
            "openrouter" => Some(crate::openrouter::key_usage_probe()),
            #[cfg(feature = "anthropic-native-auth")]
            "claude" => Some(crate::anthropic::usage_probe()),
            #[cfg(feature = "xai-native-auth")]
            "grok" => Some(crate::xai::usage_probe()),
            #[cfg(feature = "openai-native-auth")]
            "codex" => Some(crate::openai::catalog_probe()),
            _ => None,
        }
    }
}
