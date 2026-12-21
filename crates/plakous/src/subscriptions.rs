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

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
mod catalog;
#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
mod catalog_share;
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
include!("subscriptions/gateway_exports.rs");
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

mod native_provider;
pub use error::NativeSubscriptionError;
pub use login::PendingNativeLogin;
pub use login_types::{
    CompatibilityNotice, NativeDeviceCode, NativeLoginCompletion, NativeLoginEffects,
    NativeLoginInstructions, NativeLoginMode,
};
use model_catalog::catalog_operation_deadline;
use models::require_exact_native_tool_mode;
pub use models::{
    CatalogPublicationSkipped, NativeModelCatalog, NativeModelSelector, NativeModelSelectorError,
    NativeModelSummary, NativeModelVisibility, NativeServiceTierSummary,
    NativeToolModeRequirementError,
};
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use native_provider::PRIMARY_SLOT;
pub use native_provider::{NativeProvider, NativeToolMode};
pub use paths::SubscriptionPaths;
#[cfg(feature = "gateway-client")]
pub use plakous_model::subscription_limit::SubscriptionGateClock;
pub use plakous_model::subscription_limit::{
    SubscriptionInferenceScope, SubscriptionRequestClass, SubscriptionRequestGate,
    SubscriptionRequestLimits, SystemSubscriptionGateClock, TurnScopedSubscriptionRequestGate,
};
use plakous_model::{
    CompiledProviderConfiguration, ConfiguredLanguageModel, Digest, DigestDomain, DigestError,
    LanguageModel, ResolvedModelDescriptor, RuntimeModelAuthority, SubscriptionUsageUnavailable,
    Timestamp,
};
#[cfg(all(test, feature = "codex", feature = "grok", feature = "claude"))]
use plakous_model::{ModelError, ModelPreparationContext};
use plakous_model::{
    ModelId, ReasoningEffort, SelectedProviderConfiguration, SessionLineage, SubscriptionUsageRead,
};
#[cfg(any(
    feature = "codex",
    feature = "grok",
    feature = "claude",
    feature = "auth"
))]
pub use plakous_providers::auth::CompatibilityDrift;
pub use provider::native_provider_route_selection;
pub use resolution::{ResolvedNativeModel, ResolvedProvider};
pub use resolution_error::NativeModelResolutionError;
pub use runtime::NativeSubscriptions;
use runtime::{MODEL_CATALOG_DEADLINE, timestamp_now};
pub use status::{CompatibilityStatus, ForcedRefresh, NativeAuthStatus, NativeSubscriptionStatus};
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use std::future::Future;
use std::{
    error::Error,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};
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
