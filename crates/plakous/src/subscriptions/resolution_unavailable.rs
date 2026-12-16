//! Uninhabited native resolutions in a build without native execution.
use super::{
    Arc, ModelId, NativeModelResolutionError, NativeToolMode, NativeToolModeRequirementError,
};
use plakous_model::{
    CompiledProviderConfiguration, ConfiguredLanguageModel, Digest, DigestError, LanguageModel,
    ResolvedModelDescriptor, RuntimeModelAuthority, Timestamp,
};

macro_rules! uninhabited {
    ($name:ident { $($method:ident -> $result:ty;)+ }) => {
        /// No native resolution can be created without a compiled route.
        pub struct $name(std::convert::Infallible);
        impl $name {
            $(
                /// Unreachable without a compiled route.
                #[must_use]
                pub fn $method(&self) -> $result {
                    match self.0 {}
                }
            )+
        }
    };
}

uninhabited!(ResolvedNativeModel {
    selected_model -> &ModelId;
    model -> Arc<dyn LanguageModel>;
    descriptor -> &ResolvedModelDescriptor;
});
uninhabited!(ResolvedProvider {
    retrieval_port -> Option<Arc<dyn plakous_tools::RetrievalPort>>;
    image_gen_port -> Option<Arc<dyn crate::packs::web::ImageGenPort>>;
    model -> Arc<dyn LanguageModel>;
    configuration -> &CompiledProviderConfiguration;
    selected_model -> &ModelId;
    adapter_revision -> &str;
    initial_authority -> &RuntimeModelAuthority;
    configured_model -> ConfiguredLanguageModel;
    native_tool_mode -> Option<NativeToolMode>;
    admitted_until -> Option<Timestamp>;
});

impl ResolvedProvider {
    /// # Errors
    /// Unreachable without a compiled route.
    pub fn credential_selection_binding(&self) -> Result<Digest, DigestError> {
        match self.0 {}
    }

    /// # Errors
    /// Unreachable without a compiled route.
    pub fn require_native_tool_mode(
        &self,
        required: NativeToolMode,
    ) -> Result<(), NativeToolModeRequirementError> {
        super::models::require_exact_native_tool_mode(self.native_tool_mode(), required)
    }

    /// # Errors
    /// Unreachable without a compiled route.
    #[allow(clippy::unused_async, reason = "preserves the compiled async contract")]
    pub async fn reresolve(&self) -> Result<Self, NativeModelResolutionError> {
        match self.0 {}
    }
}
