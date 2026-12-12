use super::{CompatibilityNotice, NativeProvider, NativeSubscriptionError};
pub(super) trait NativeVertical {
    fn route_ids(
        &self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    );
    fn notice(&self) -> CompatibilityNotice;
    fn hosted_retrieval(&self) -> plakous_model::HostedRetrievalTable;
    fn maximum_output_tokens(&self, model: &str) -> Option<u32>;
}
pub(super) fn vertical(_provider: NativeProvider) -> Option<&'static dyn NativeVertical> {
    None
}
pub(super) fn require_vertical(
    provider: NativeProvider,
) -> Result<&'static dyn NativeVertical, NativeSubscriptionError> {
    Err(NativeSubscriptionError::NotCompiled(provider))
}
