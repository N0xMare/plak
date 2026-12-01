//! Host reconstruction of frozen data against current executable capabilities.

use super::{AgentSessionsError, AgentSessionsErrorKind};
use plakous_model::{
    CompiledProviderConfiguration, EffectiveProviderConfiguration, SelectedProviderConfiguration,
    ToolName,
};
use plakous_tools::{FrozenToolRegistry, FrozenToolRegistryDescriptor, ToolExecutorBindings};

/// Construction data only; never credentials or executable authority.
/// This host-layer seam has no supported embedder stability claim.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct FrozenSessionPresentation {
    configuration: CompiledProviderConfiguration,
    registry: FrozenToolRegistryDescriptor,
    projection: Option<plakous_tools::FrozenToolProjectionDescriptorV2>,
    legacy_tools: Option<plakous_agent::ResolvedToolExposurePlan>,
}

impl FrozenSessionPresentation {
    /// The session's presented canonical definition, including nested tools.
    #[must_use]
    pub fn definition(&self, name: &ToolName) -> Option<&plakous_model::ToolDefinition> {
        self.registry.definition(name)
    }

    /// Data-only requirements; no executable authority is reconstructed.
    ///
    /// # Errors
    /// Returns unreadable stored metadata.
    pub fn executor_requirements(
        &self,
    ) -> Result<
        Vec<(
            ToolName,
            plakous_tools::ToolExecutorId,
            plakous_tools::ToolExecutorBindingIdentity,
        )>,
        AgentSessionsError,
    > {
        self.registry
            .executor_requirements()
            .map_err(|_| invalid("stored executable requirements are unreadable"))
    }
    /// The checkpoint's complete configuration; this is data, not fresh authority.
    #[must_use]
    pub const fn configuration(&self) -> &CompiledProviderConfiguration {
        &self.configuration
    }

    /// The persisted executable name associated with a canonical tool.
    #[must_use]
    pub fn executor_id(&self, name: &ToolName) -> Option<plakous_tools::ToolExecutorId> {
        self.registry.executor_id_for_name(name)
    }

    /// Checks release-owned executable identities without starting any executor.
    ///
    /// # Errors
    /// Returns exact missing/revised binding or descriptor failures.
    pub fn check_executor_identities(
        &self,
        current: impl FnMut(
            &ToolName,
            &plakous_tools::ToolExecutorId,
        ) -> Option<plakous_tools::ToolExecutorBindingIdentity>,
    ) -> Result<(), plakous_tools::ToolBindingError> {
        self.registry.check_executor_identities(current)
    }
    /// The selected outer menu, including its execution/caller dispositions.
    #[must_use]
    pub fn selected_tools(&self) -> &[plakous_model::ConfiguredTool] {
        &self.configuration.selected().behavior().tools
    }

    pub(super) fn from_checkpoint(
        checkpoint: &super::RuntimeCheckpoint,
    ) -> Result<Self, AgentSessionsError> {
        let manifest = checkpoint.manifest();
        Self::from_binding(
            manifest.provider_configuration().clone(),
            manifest.tools(),
            manifest.harness_plan_component(),
        )
    }

    pub(super) fn from_binding(
        configuration: CompiledProviderConfiguration,
        tools: &plakous_agent::internal::ToolRuntimeManifest,
        harness: &plakous_agent::internal::ReconstructiveComponent,
    ) -> Result<Self, AgentSessionsError> {
        let component = tools.registry();
        let registry = match component.codec_revision() {
            plakous_tools::TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION => {
                FrozenToolRegistryDescriptor::decode_v1(component.bytes())
            }
            plakous_tools::TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION => {
                FrozenToolRegistryDescriptor::decode_v2(component.bytes())
            }
            _ => return Err(invalid("stored tool registry codec is unsupported")),
        }
        .map_err(|_| invalid("stored tool registry is unreadable"))?;
        let plan = plakous_agent::internal::facade_support::stored_harness_plan(harness)
            .map_err(|error| super::runtime_error(&error))?;
        if plan.tool_registry_digest() != registry.registry_identity() {
            return Err(
                invalid("stored harness plan is bound to a different tool registry")
                    .with_binding_change(plakous_agent::BindingChange::ToolRegistry),
            );
        }
        let exposure = tools.exposure();
        let projection = match exposure.codec_revision() {
            plakous_tools::TOOL_EXPOSURE_DESCRIPTOR_CODEC_REVISION => {
                plakous_tools::FrozenToolExposureDescriptor::decode_v1(exposure.bytes(), &registry)
                    .map(|_| None)
            }
            plakous_tools::TOOL_EXPOSURE_DESCRIPTOR_V2_CODEC_REVISION => {
                plakous_tools::FrozenToolProjectionDescriptorV2::decode_v2(
                    exposure.bytes(),
                    &registry,
                )
                .map(Some)
            }
            _ => return Err(invalid("stored tool presentation codec is unsupported")),
        }
        .map_err(|_| invalid("stored tool presentation is unreadable"))?;
        let legacy_tools = projection.is_none().then(|| plan.tools().clone());
        Ok(Self {
            configuration,
            registry,
            projection,
            legacy_tools,
        })
    }

    /// Restores definitions, never old executor code. Missing or revised live
    /// executor bindings refuse before any invocation.
    ///
    /// # Errors
    /// Returns the precise executor binding or descriptor refusal.
    pub fn restore_registry(
        &self,
        live: &FrozenToolRegistry,
    ) -> Result<FrozenToolRegistry, plakous_tools::ToolBindingError> {
        self.registry.resolve(&ToolExecutorBindings::capture(live))
    }

    /// Reconstructs the V2 presentation over the already restored registry.
    /// A V1 exposure has no V2 projection to restore.
    /// # Errors
    /// Returns an error if the registry does not match the recorded projection.
    pub fn restore_projection(
        &self,
        registry: FrozenToolRegistry,
    ) -> Result<Option<plakous_tools::ToolProjectionMap>, plakous_tools::ToolDescriptorError> {
        self.projection
            .as_ref()
            .map(|projection| projection.resolve(registry))
            .transpose()
    }

    /// Whether this construction registered the named capability.
    #[must_use]
    pub fn contains(&self, name: &ToolName) -> bool {
        self.executor_id(name).is_some()
    }

    /// The V1 profile tool strategy and overrides, if this is a V1 session.
    /// V2 projects the tools separately rather than through the plan.
    #[must_use]
    pub fn legacy_tool_plan(&self) -> Option<&plakous_agent::ResolvedToolExposurePlan> {
        self.legacy_tools.as_ref()
    }

    /// Restores only selected/effective tool data. Every other fresh model,
    /// route, authority and policy fact still participates in exact validation.
    ///
    /// # Errors
    /// Returns invalid configuration when current authority cannot compile it.
    pub fn restore_configuration(
        &self,
        live: &CompiledProviderConfiguration,
    ) -> Result<CompiledProviderConfiguration, AgentSessionsError> {
        let mut selected = live.selected().behavior().clone();
        selected.tools = self.selected_tools().to_vec();
        let selected =
            SelectedProviderConfiguration::new(live.selected().route().clone(), selected)
                .map_err(|_| invalid("frozen selected tool configuration is invalid"))?;
        let mut behavior = live.effective().behavior().clone();
        behavior
            .tools
            .clone_from(&self.configuration.effective().behavior().tools);
        let effective = EffectiveProviderConfiguration::compile(
            &selected,
            live.effective().descriptor().clone(),
            live.effective().model_implementation().clone(),
            live.effective().authority().clone(),
            behavior,
            live.effective().family_policy().clone(),
        )
        .map_err(|_| invalid("frozen effective tool configuration is invalid"))?;
        let restored = CompiledProviderConfiguration::new(selected, effective)
            .map_err(|_| invalid("frozen tool configuration cannot be reconstructed"))?;
        if restored.selected_identity() != self.configuration.selected_identity()
            || restored.effective_identity() != self.configuration.effective_identity()
        {
            return Err(
                invalid("frozen presentation cannot hide changed provider configuration")
                    .with_binding_change(plakous_agent::BindingChange::ProviderConfiguration),
            );
        }
        Ok(restored)
    }
}

fn invalid(message: &str) -> AgentSessionsError {
    AgentSessionsError::new(AgentSessionsErrorKind::IncompatibleBuild, message)
}
