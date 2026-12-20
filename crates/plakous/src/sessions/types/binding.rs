use super::{
    Digest, EffectiveProviderConfigurationId, ModelId, ProtocolId, RouteId,
    SelectedProviderConfigurationId, SessionBindingReport, SessionTargetBinding,
};

impl SessionTargetBinding {
    /// Creates one explicit target selection. No current default is consulted.
    #[must_use]
    pub const fn new(
        protocol: ProtocolId,
        route: RouteId,
        model: ModelId,
        selected_provider_configuration: SelectedProviderConfigurationId,
        effective_provider_configuration: EffectiveProviderConfigurationId,
        account_binding: Digest,
    ) -> Self {
        Self {
            protocol,
            route,
            model,
            selected_provider_configuration,
            effective_provider_configuration,
            account_binding,
        }
    }

    /// Returns the target protocol/dialect.
    #[must_use]
    pub const fn protocol(&self) -> &ProtocolId {
        &self.protocol
    }

    /// Returns the target route.
    #[must_use]
    pub const fn route(&self) -> &RouteId {
        &self.route
    }

    /// Returns the target model.
    #[must_use]
    pub const fn model(&self) -> &ModelId {
        &self.model
    }

    /// Returns the exact caller-selected provider configuration identity.
    #[must_use]
    pub const fn selected_provider_configuration(&self) -> SelectedProviderConfigurationId {
        self.selected_provider_configuration
    }

    /// Returns the exact compiled provider behavior identity.
    #[must_use]
    pub const fn effective_provider_configuration(&self) -> EffectiveProviderConfigurationId {
        self.effective_provider_configuration
    }

    /// Returns the non-secret exact target account binding.
    #[must_use]
    pub const fn account_binding(&self) -> Digest {
        self.account_binding
    }
}

impl SessionBindingReport {
    /// Returns the historical caller-selected provider configuration.
    #[must_use]
    pub const fn selected_provider_configuration(&self) -> SelectedProviderConfigurationId {
        self.selected_provider_configuration
    }

    /// Returns the historical compiled provider configuration.
    #[must_use]
    pub const fn effective_provider_configuration(&self) -> EffectiveProviderConfigurationId {
        self.effective_provider_configuration
    }

    /// Returns the exact route, model, account, profile and admission identity.
    #[must_use]
    pub const fn identity(&self) -> Digest {
        self.identity
    }

    /// Returns the exact historical protocol/dialect.
    #[must_use]
    pub const fn protocol(&self) -> &ProtocolId {
        &self.protocol
    }
}
