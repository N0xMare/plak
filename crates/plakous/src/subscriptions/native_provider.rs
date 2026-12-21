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

#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "codex", feature = "grok", feature = "claude")
))]
impl NativeProvider {
    pub(super) const fn account_kind(self) -> &'static str {
        match self {
            Self::Xai => "grok",
            _ => self.as_str(),
        }
    }
}

#[cfg(any(
    not(target_arch = "wasm32"),
    all(
        feature = "gateway-client",
        any(feature = "codex", feature = "grok", feature = "claude")
    )
))]
mod route {
    use super::NativeProvider;
    use plakous_model::{
        CredentialSelectionId, ModelAdapterProfileId, ModelId, ProtocolId,
        ProviderAuthorityClassId, ProviderProfileRevisionId, ProviderRouteSelection, RouteId,
    };

    pub(in crate::subscriptions) const PRIMARY_SLOT: &str = "primary";

    pub(in crate::subscriptions) struct RoutePins {
        protocol: &'static str,
        route: &'static str,
        profile: &'static str,
        adapter_revision: &'static str,
        source_revision: &'static str,
    }

    impl NativeProvider {
        pub(in crate::subscriptions) fn pins(self) -> Option<&'static RoutePins> {
            const ROUTES: &[(NativeProvider, RoutePins)] = &[
                #[cfg(feature = "claude")]
                (NativeProvider::Claude, {
                    use plakous_providers::routes::claude_oauth as pins;
                    RoutePins {
                        protocol: pins::CLAUDE_OAUTH_PROTOCOL_ID,
                        route: pins::CLAUDE_OAUTH_ROUTE_ID,
                        profile: pins::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
                        adapter_revision: pins::CLAUDE_OAUTH_ADAPTER_REVISION,
                        source_revision: pins::CLAUDE_OAUTH_SOURCE_REVISION,
                    }
                }),
                #[cfg(feature = "codex")]
                (NativeProvider::Codex, {
                    use plakous_providers::routes::codex_oauth as pins;
                    RoutePins {
                        protocol: pins::OPENAI_CODEX_RESPONSES_PROTOCOL_ID,
                        route: pins::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID,
                        profile: pins::OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
                        adapter_revision:
                            plakous_providers::routes::openai_api::OPENAI_RESPONSES_ADAPTER_REVISION,
                        source_revision: pins::OPENAI_CODEX_SOURCE_REVISION,
                    }
                }),
                #[cfg(feature = "grok")]
                (NativeProvider::Xai, {
                    use plakous_providers::routes::supergrok_oauth as pins;
                    RoutePins {
                        protocol: pins::SUPERGROK_RESPONSES_DIALECT.protocol_id(),
                        route: pins::SUPERGROK_RESPONSES_DIALECT.route().route_id(),
                        profile: pins::XAI_GROK_COMPATIBILITY_PROFILE,
                        adapter_revision: pins::XAI_RESPONSES_ADAPTER_REVISION,
                        source_revision: pins::XAI_GROK_BUILD_SOURCE_REVISION,
                    }
                }),
            ];
            ROUTES
                .iter()
                .find_map(|(provider, pins)| (*provider == self).then_some(pins))
        }
    }

    impl RoutePins {
        pub(in crate::subscriptions) fn selection(
            &self,
            model: ModelId,
        ) -> Option<ProviderRouteSelection> {
            let profile = ModelAdapterProfileId::new(self.profile).ok()?;
            Some(ProviderRouteSelection::new(
                ProtocolId::new(self.protocol).ok()?,
                RouteId::new(self.route).ok()?,
                profile.clone(),
                ProviderProfileRevisionId::new(self.adapter_revision).ok()?,
                profile,
                ProviderProfileRevisionId::new(self.source_revision).ok()?,
                ProviderAuthorityClassId::new("oauth-subscription").ok()?,
                CredentialSelectionId::new(PRIMARY_SLOT).ok()?,
                model,
            ))
        }
    }
}

#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "codex", feature = "grok", feature = "claude")
))]
pub(super) use route::PRIMARY_SLOT;
