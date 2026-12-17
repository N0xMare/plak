//! Only compiled verticals participate in both lookup and exact route selection.
use super::{
    Arc, CompatibilityNotice, CompiledProviderConfiguration, ModelId, NativeProvider,
    NativeSubscriptionError, NativeSubscriptions, ResolvedNativeModel, RuntimeModelAuthority,
    SelectedProviderConfiguration, SessionLineage, SubscriptionRequestGate,
};
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
use super::{
    NativeAuthStatus, NativeLoginMode, NativeModelSummary, PendingNativeLogin,
    SubscriptionUsageRead,
};

pub(super) type NativeFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub(super) type Operation<'a, T> = NativeFuture<'a, Result<T, NativeSubscriptionError>>;
pub(super) type Resolution = (ResolvedNativeModel, Option<RuntimeModelAuthority>);

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
macro_rules! compatibility_notice {
    ($profile:path $(, $secondary:ident)?) => {
        fn notice(&self) -> CompatibilityNotice {
            let profile = $profile;
            CompatibilityNotice {
                provider: Manager::PROVIDER,
                profile_id: profile.id(),
                source_revision: profile.source_revision(),
                secondary_source_revision: compatibility_notice!(@secondary profile $(, $secondary)?),
                notice_revision: profile.notice_revision(),
                provenance: "pinned_compatibility",
                reviewed_at: profile.reviewed_at(),
                review_due_at: profile.review_due_at(),
                kill_switch_revision: profile.kill_switch_revision(),
                killed: profile.is_killed(),
            }
        }
    };
    (@secondary $profile:ident) => { None };
    (@secondary $profile:ident, $method:ident) => { Some($profile.$method()) };
}
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
pub(super) use compatibility_notice;

pub(super) trait NativeVertical: Sync {
    fn route_ids(&self) -> super::provider::RoutePins;
    fn notice(&self) -> CompatibilityNotice;
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable;
    fn maximum_output_tokens(&self, model: &str) -> Option<u32>;
    fn resolve<'a>(
        &self,
        subscriptions: &'a NativeSubscriptions,
        model: ModelId,
        gate: Arc<dyn SubscriptionRequestGate>,
        attach: bool,
        lineage: SessionLineage,
    ) -> Operation<'a, Resolution>;
    fn configure(
        &self,
        selected: &SelectedProviderConfiguration,
        resolved: &ResolvedNativeModel,
        authority: &RuntimeModelAuthority,
    ) -> Result<CompiledProviderConfiguration, NativeSubscriptionError>;

    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn offline_status<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, NativeAuthStatus>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn upstream_account_fingerprint<'a>(
        &self,
        s: &'a NativeSubscriptions,
    ) -> Operation<'a, Option<plakous_model::Digest>>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn access_expires_at<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, u64>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn refresh<'a>(
        &self,
        s: &'a NativeSubscriptions,
        force: bool,
    ) -> Operation<'a, NativeAuthStatus>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn revoke<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, NativeAuthStatus>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn logout<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, NativeAuthStatus>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn catalog<'a>(
        &self,
        s: &'a NativeSubscriptions,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Operation<'a, Vec<NativeModelSummary>>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn begin_login<'a>(
        &self,
        s: &'a NativeSubscriptions,
        mode: NativeLoginMode,
        replaced: bool,
    ) -> Operation<'a, PendingNativeLogin>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn usage_reader<'a>(
        &self,
        s: &'a NativeSubscriptions,
    ) -> Operation<'a, NativeFuture<'static, SubscriptionUsageRead>>;
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    fn login_custody<'a>(
        &self,
        s: &'a NativeSubscriptions,
    ) -> Operation<'a, Arc<dyn plakous_providers::auth::custody::CredentialCustodian>>;
}

pub(super) const VERTICALS: &[&dyn NativeVertical] = &[
    #[cfg(feature = "codex")]
    &super::codex::Vertical,
    #[cfg(feature = "grok")]
    &super::grok::Vertical,
    #[cfg(feature = "claude")]
    &super::claude::Vertical,
];

pub(super) fn vertical(provider: NativeProvider) -> Option<&'static dyn NativeVertical> {
    VERTICALS
        .iter()
        .copied()
        .find(|route| route.notice().provider == provider)
}

pub(super) fn require_vertical(
    provider: NativeProvider,
) -> Result<&'static dyn NativeVertical, NativeSubscriptionError> {
    vertical(provider).ok_or(NativeSubscriptionError::NotCompiled(provider))
}
