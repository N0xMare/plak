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

/// The notice a consent to `profile` of `provider` names.
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
pub(super) const fn compatibility_notice(
    provider: NativeProvider,
    profile: &plakous_providers::registry::CompatibilityProfile,
) -> CompatibilityNotice {
    CompatibilityNotice {
        provider,
        profile_id: profile.id,
        source_revision: profile.source_revision,
        secondary_source_revision: profile.secondary_source_revision,
        notice_revision: profile.notice_revision,
        provenance: "pinned_compatibility",
        reviewed_at: profile.reviewed_at,
        review_due_at: profile.review_due_at,
        kill_switch_revision: profile.kill_switch_revision,
        killed: profile.killed,
    }
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
macro_rules! compiled_operations {
    () => {
        fn offline_status<'a>(&self, s: &'a NativeSubscriptions)
        -> Operation<'a, NativeAuthStatus>;
        fn upstream_account_fingerprint<'a>(
            &self,
            s: &'a NativeSubscriptions,
        ) -> Operation<'a, Option<plakous_model::Digest>>;
        fn access_expires_at<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, u64>;
        fn refresh<'a>(
            &self,
            s: &'a NativeSubscriptions,
            force: bool,
        ) -> Operation<'a, NativeAuthStatus>;
        fn revoke<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, NativeAuthStatus>;
        fn logout<'a>(&self, s: &'a NativeSubscriptions) -> Operation<'a, NativeAuthStatus>;
        fn catalog<'a>(
            &self,
            s: &'a NativeSubscriptions,
            gate: Arc<dyn SubscriptionRequestGate>,
        ) -> Operation<'a, Vec<NativeModelSummary>>;
        fn begin_login<'a>(
            &self,
            s: &'a NativeSubscriptions,
            mode: NativeLoginMode,
            replaced: bool,
        ) -> Operation<'a, PendingNativeLogin>;
        fn usage_reader<'a>(
            &self,
            s: &'a NativeSubscriptions,
        ) -> Operation<'a, NativeFuture<'static, SubscriptionUsageRead>>;
        fn login_custody<'a>(
            &self,
            s: &'a NativeSubscriptions,
        ) -> Operation<'a, Arc<dyn plakous_providers::auth::custody::CredentialCustodian>>;
    };
}

pub(super) trait NativeVertical: Sync {
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    compiled_operations!();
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
