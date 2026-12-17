//! Native subscription vocabulary and exact per-route capability dispatch.
//! An omitted route never falls back to a different provider.

// The facade, including its async signatures, is independent of the optional
// auth/transport crate. Only the operations behind the route check need it.
macro_rules! native {
    ($enabled:expr, $omitted:expr $(,)?) => {{
        #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
        {
            $enabled
        }
        #[cfg(not(any(feature = "codex", feature = "grok", feature = "claude")))]
        {
            $omitted
        }
    }};
}

macro_rules! route {
    ($provider:ident, $operation:expr $(, $arg:ident)*) => {
        native!($operation, {
            $(let _ = $arg;)*
            std::future::ready(Err(crate::subscriptions::NativeSubscriptionError::NotCompiled($provider))).await
        })
    };
}

/// Freshness of exact-fenced read-only allowance observations. This does not
/// change legacy fresh reads or their caller's per-session projection aging.
pub const USAGE_OBSERVATION_FRESHNESS: Duration = Duration::from_secs(30);

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
mod catalog;
#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
mod catalog_share;
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
mod child;
#[cfg(feature = "claude")]
mod claude;
#[cfg(feature = "codex")]
mod codex;
mod compatibility;
mod credential;
/// Local custody of the subscription logins, for a credential gateway.
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
#[doc(hidden)]
pub mod custody;
mod error;
#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
mod gateway_reresolve;
#[cfg(all(
    feature = "gateway-client",
    any(feature = "claude", feature = "codex", feature = "grok")
))]
mod gateway_routes;
#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
pub use catalog_share::{CatalogKey, CatalogShare, ShareFuture};
#[cfg(all(feature = "gateway-client", feature = "codex"))]
pub use gateway_routes::GatewayCodexCatalog;
#[cfg(all(feature = "gateway-client", feature = "claude"))]
pub use gateway_routes::claude_with_gateway;
#[cfg(all(feature = "gateway-client", feature = "grok"))]
pub use gateway_routes::grok_with_gateway;
#[cfg(all(
    feature = "gateway-client",
    any(feature = "claude", feature = "codex", feature = "grok")
))]
pub use gateway_routes::{
    GatewaySubscriptionError, GatewaySubscriptionRoute, gateway_route_selection,
};
#[cfg(all(feature = "gateway-client", feature = "codex"))]
pub use plakous_providers::openai::CodexCatalogSnapshot;
#[cfg(all(feature = "gateway-client", feature = "grok"))]
pub use plakous_providers::xai::XaiCatalogSnapshot;
#[cfg(feature = "grok")]
mod grok;
#[cfg(feature = "codex")]
mod guidance;
mod login;
mod login_types;
mod model_catalog;
mod models;
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
mod online;
#[cfg(feature = "grok")]
mod paste;
mod paths;
mod provider;
mod reresolve;
mod resolution;
mod resolution_error;
mod resolve;
#[cfg(any(feature = "codex", feature = "grok"))]
mod responses_budget;
mod runtime;
mod scope;
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
mod state;
mod status;
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
mod telemetry;
#[cfg(all(
    feature = "test-support",
    any(feature = "codex", feature = "grok", feature = "claude")
))]
#[doc(hidden)]
pub mod test_support;
mod usage;
mod vertical;

pub use crate::native_provider::NativeToolMode;
pub use error::NativeSubscriptionError;
pub use login::PendingNativeLogin;
pub use login_types::{
    CompatibilityNotice, NativeDeviceCode, NativeLoginCompletion, NativeLoginEffects,
    NativeLoginInstructions, NativeLoginMode,
};
use models::require_exact_native_tool_mode;
pub use models::{
    CatalogPublicationSkipped, NativeModelCatalog, NativeModelSelector, NativeModelSelectorError,
    NativeModelSummary, NativeModelVisibility, NativeServiceTierSummary,
    NativeToolModeRequirementError,
};
pub use paths::SubscriptionPaths;
#[cfg(feature = "gateway-client")]
pub use plakous_model::subscription_limit::SubscriptionGateClock;
pub use plakous_model::subscription_limit::{
    SubscriptionInferenceScope, SubscriptionRequestClass, SubscriptionRequestGate,
    SubscriptionRequestLimits, SystemSubscriptionGateClock, TurnScopedSubscriptionRequestGate,
};
use plakous_model::{
    CredentialSelectionId, ModelAdapterProfileId, ModelId, ProtocolId, ProviderAuthorityClassId,
    ProviderProfileRevisionId, ProviderRouteSelection, ReasoningEffort, RouteId,
    SelectedProviderConfiguration, SessionLineage, SubscriptionUsageRead,
};
#[cfg(any(
    feature = "codex",
    feature = "grok",
    feature = "claude",
    feature = "auth"
))]
pub use plakous_providers::auth::CompatibilityDrift;
pub use provider::{NativeProvider, native_provider_route_selection};
pub use resolution::{ResolvedNativeModel, ResolvedProvider};
pub use resolution_error::NativeModelResolutionError;
pub use runtime::NativeSubscriptions;
pub use status::{CompatibilityStatus, ForcedRefresh, NativeAuthStatus, NativeSubscriptionStatus};
use std::{
    error::Error,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};
const PRIMARY_SLOT: &str = "primary";
use model_catalog::catalog_operation_deadline;
use plakous_model::{
    CompiledProviderConfiguration, ConfiguredLanguageModel, Digest, DigestDomain, DigestError,
    LanguageModel, ResolvedModelDescriptor, RuntimeAdmissionWitness, RuntimeModelAuthority,
    SubscriptionUsageUnavailable, Timestamp,
};
#[cfg(all(test, feature = "codex", feature = "grok", feature = "claude"))]
use plakous_model::{ModelError, ModelPreparationContext};
use runtime::{MODEL_CATALOG_DEADLINE, timestamp_now};
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use std::future::Future;
#[cfg(any(feature = "codex", feature = "grok"))]
use telemetry::credential_refresh_observer;
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use {
    plakous_model::SubscriptionUsageCredentialState,
    plakous_model::subscription_limit::{
        InMemorySubscriptionRequestGate, SubscriptionLimitSnapshot,
    },
    resolution::SubscriptionResolutionEvidence,
    runtime::{detached, run_blocking, unix_now},
    state::{LoadedAcceptance, LoginRecoveryOperation, PrivateFilesystemLock, SubscriptionState},
};

/// Installs process-wide refresh observation for compiled subscription managers.
pub fn install_credential_telemetry(emitter: Arc<plakous_agent::TelemetryEmitter>) {
    native!(
        telemetry::install_credential_telemetry(emitter),
        drop(emitter)
    );
}

#[cfg(all(test, feature = "codex", feature = "grok", feature = "claude"))]
pub(crate) use scope::wrap_turn_scoped_native_model;

impl NativeSubscriptions {
    /// Returns the exact compatibility notice, or refuses an omitted route.
    ///
    /// # Errors
    /// Returns [`NativeSubscriptionError::NotCompiled`] before any I/O.
    pub fn notice(
        provider: NativeProvider,
    ) -> Result<CompatibilityNotice, NativeSubscriptionError> {
        Ok(vertical::require_vertical(provider)?.notice())
    }
}
/// The single credential admission rule for every dispatch-shaped path: model
/// catalog, inference, and child spawn.
///
/// Ready is admitted for every provider. xAI Quarantined is admitted because
/// its durable Unknown is retryable on the stored refresh token;
/// the next refresh reclaims it. Codex and Claude stay Ready-only.
#[must_use]
pub const fn dispatch_credential_admitted(
    provider: NativeProvider,
    credential: NativeAuthStatus,
) -> bool {
    matches!(
        (provider, credential),
        (_, NativeAuthStatus::Ready) | (NativeProvider::Xai, NativeAuthStatus::Quarantined)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use plakous_model::SubscriptionUsageUnavailable;

    #[tokio::test]
    async fn omitted_native_routes_refuse_without_creating_state() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("uncreated");
        let subscriptions =
            NativeSubscriptions::new(SubscriptionPaths::from_xdg_state_home(&root)?);
        for provider in [
            NativeProvider::Codex,
            NativeProvider::Xai,
            NativeProvider::Claude,
        ] {
            if provider.is_compiled() {
                assert!(NativeSubscriptions::notice(provider).is_ok());
                continue;
            }
            let expected = Some(NativeSubscriptionError::NotCompiled(provider));
            assert_eq!(NativeSubscriptions::notice(provider).err(), expected);
            assert_eq!(
                native_provider_route_selection(provider, ModelId::new("unavailable-model")?).err(),
                expected
            );
            assert_eq!(subscriptions.status(provider).await.err(), expected);
            assert_eq!(
                subscriptions
                    .begin_login(provider, NativeLoginMode::Browser)
                    .await
                    .err(),
                expected
            );
            assert_eq!(subscriptions.model_catalog(provider).await.err(), expected);
            assert_eq!(subscriptions.refresh(provider).await.err(), expected);
            assert!(matches!(
                subscriptions.subscription_usage(provider).await,
                SubscriptionUsageRead::Unavailable {
                    reason: SubscriptionUsageUnavailable::NotConnected,
                    ..
                }
            ));
            assert!(
                !root.exists(),
                "an omitted route must never create its state root"
            );
        }
        Ok(())
    }
}
