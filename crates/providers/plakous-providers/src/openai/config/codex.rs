use super::{Deserialize, EndpointOrigin, Routability, Serialize};

/// Serializable, secret-free direct Codex subscription route configuration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexSubscriptionRouteConfig {
    origin: EndpointOrigin,
}

impl CodexSubscriptionRouteConfig {
    /// Creates a disabled-by-default direct subscription route configuration.
    #[must_use]
    pub const fn new(origin: EndpointOrigin) -> Self {
        Self { origin }
    }

    /// Reports that configuration alone is not routable.
    #[must_use]
    pub const fn routability(&self) -> Routability {
        Routability::NonRoutable
    }

    /// Resolves the immutable native compatibility route with a Plak-owned manager.
    ///
    /// # Errors
    ///
    /// Rejects every origin except the pinned `ChatGPT` origin and rejects a
    /// manager whose exact compatibility notice is no longer accepted/current.
    #[cfg(feature = "openai-native-auth")]
    pub(in crate::openai) fn resolve_native(
        self,
        manager: super::Arc<super::CodexSubscriptionCredentialManager>,
    ) -> Result<super::OpenAiRoute, super::ConfigError> {
        use super::{ConfigError, OpenAiRoute};

        if self.origin.as_str() != super::OPENAI_CHATGPT_ORIGIN {
            return Err(ConfigError::NonOfficialCodexSubscriptionOrigin);
        }
        manager
            .validate_route_resolution()
            .map_err(|_| ConfigError::SubscriptionCredentialUnavailable)?;
        let authority: super::Arc<dyn super::NativeCodexCredentialAuthority> = manager;
        Ok(OpenAiRoute::new(
            super::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID,
            super::ResponsesDialect::codex_subscription(),
            self.origin,
            super::StorageMode::Stateless,
            super::OpenAiRouteConformance::codex_compatibility(),
            super::RouteAuth::NativeCodexSubscription { authority },
        ))
    }
}
