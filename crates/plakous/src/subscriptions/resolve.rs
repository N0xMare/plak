//! Exact-route model resolution, shared by dispatch, attach and renewal.

use super::{
    Arc, ConfiguredLanguageModel, MODEL_CATALOG_DEADLINE, NativeModelResolutionError,
    NativeSubscriptionError, NativeSubscriptions, ResolvedNativeModel, ResolvedProvider,
    RuntimeModelAuthority, SelectedProviderConfiguration, SessionLineage,
    SubscriptionRequestLimits, SystemSubscriptionGateClock, TurnScopedSubscriptionRequestGate,
    catalog_operation_deadline,
    provider::route_selection,
    scope::turn_scoped,
    timestamp_now,
    vertical::{NativeVertical, VERTICALS},
};
use tokio::time::Instant;

fn configure(
    selected: &SelectedProviderConfiguration,
    route: &dyn NativeVertical,
    model: ResolvedNativeModel,
    authority: RuntimeModelAuthority,
) -> Result<ResolvedProvider, NativeSubscriptionError> {
    if let plakous_model::ProcessingTierDisposition::ProviderNamed(tier) =
        &selected.behavior().processing_tier
        && !model.service_tiers.iter().any(|id| id == tier.as_str())
    {
        return Err(NativeSubscriptionError::ProcessingTierNotAdvertised(
            tier.clone(),
        ));
    }
    let configuration = route.configure(selected, &model, &authority)?;
    let configured = ConfiguredLanguageModel::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        model.model(),
        configuration,
        authority,
    )
    .map_err(|_| NativeSubscriptionError::ConfiguredAggregateRejected)?;
    Ok(ResolvedProvider {
        native_tool_mode: model.evidence.tool_mode(),
        model,
        configured,
        reresolution: None,
    })
}

/// Renewal retains the exact validated route, lineage and physical request gate.
pub(super) struct ProviderResolution {
    subscriptions: NativeSubscriptions,
    selected: SelectedProviderConfiguration,
    route: &'static dyn NativeVertical,
    gate: Arc<TurnScopedSubscriptionRequestGate>,
    lineage: SessionLineage,
}

impl ProviderResolution {
    pub(super) async fn resolve(
        &self,
        attach: bool,
    ) -> Result<ResolvedProvider, NativeModelResolutionError> {
        let requested = self.selected.route().requested_model();
        let refuse = |error| NativeModelResolutionError::after_selection(requested.clone(), error);

        let (mut model, initial) = {
            // The gateway owns its store. Local consent is locked only through
            // resolution, never across subsequent authority revalidation.
            #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
            let _lock = if self.subscriptions.gateway.is_some() {
                None
            } else {
                Some(
                    self.subscriptions
                        .acquire_compatibility_lock(self.route.notice().provider())
                        .await
                        .map_err(NativeModelResolutionError::before_selection)?,
                )
            };
            self.route
                .resolve(
                    &self.subscriptions,
                    requested.clone(),
                    self.gate.clone(),
                    attach,
                    self.lineage,
                )
                .await
                .map_err(refuse)?
        };
        let authority = if attach {
            let mut authority = initial.ok_or_else(|| refuse(NativeSubscriptionError::Internal))?;
            if let Some(witness) = model.evidence.admission_witness() {
                authority = authority.with_admission_witness(witness.clone());
            }
            authority
        } else {
            model
                .model()
                .revalidate_runtime_authority(timestamp_now().map_err(refuse)?)
                .await
                .map_err(|_| {
                    refuse(NativeSubscriptionError::ProviderAuthorityRevalidationRejected)
                })?
        };
        model.model = turn_scoped(model.model, Arc::clone(&self.gate));
        configure(&self.selected, self.route, model, authority).map_err(refuse)
    }
}

impl NativeSubscriptions {
    async fn resolve_once(
        &self,
        selected: SelectedProviderConfiguration,
        limits: SubscriptionRequestLimits,
        lineage: SessionLineage,
        attach: bool,
        deadline: Instant,
    ) -> Result<ResolvedProvider, NativeModelResolutionError> {
        let requested = selected.route().requested_model();
        let route = VERTICALS
            .iter()
            .copied()
            .find(|route| {
                route_selection(*route, requested.clone())
                    .is_ok_and(|pins| &pins == selected.route())
            })
            .ok_or_else(|| {
                NativeModelResolutionError::after_selection(
                    requested.clone(),
                    NativeSubscriptionError::ProviderConfigurationRejected,
                )
            })?;
        let plan = ProviderResolution {
            subscriptions: self.clone(),
            selected,
            route,
            lineage,
            gate: Arc::new(TurnScopedSubscriptionRequestGate::new(
                limits,
                Arc::new(SystemSubscriptionGateClock::default()),
            )),
        };
        let mut resolved = tokio::time::timeout_at(deadline, plan.resolve(attach))
            .await
            .map_err(|_| {
                NativeModelResolutionError::after_selection(
                    plan.selected.route().requested_model().clone(),
                    catalog_operation_deadline(plan.gate.as_ref()),
                )
            })??;
        if resolved.model.evidence.exact.is_some() {
            resolved.reresolution = Some(Arc::new(plan));
        }
        Ok(resolved)
    }

    /// Shares auth and catalog limits while granting each admitted logical
    /// root one nonrenewable inference budget through its terminal result.
    ///
    /// # Errors
    /// Rejects an inexact route, unverified authority, unsupported model or
    /// policy, or a catalog lookup that exceeded its deadline.
    pub async fn resolve_turn_scoped_provider(
        &self,
        selected: SelectedProviderConfiguration,
        limits: SubscriptionRequestLimits,
        lineage: SessionLineage,
    ) -> Result<ResolvedProvider, NativeModelResolutionError> {
        self.resolve_once(
            selected,
            limits,
            lineage,
            false,
            Instant::now() + MODEL_CATALOG_DEADLINE,
        )
        .await
    }

    /// Local-first attach skips Claude refresh and immediate revalidation.
    /// Codex/Grok still read authenticated catalogs. First dispatch revalidates.
    ///
    /// # Errors
    /// As [`Self::resolve_turn_scoped_provider`], except immediate revalidation.
    pub async fn resolve_turn_scoped_provider_for_attach(
        &self,
        selected: SelectedProviderConfiguration,
        limits: SubscriptionRequestLimits,
    ) -> Result<ResolvedProvider, NativeModelResolutionError> {
        self.resolve_once(
            selected,
            limits,
            SessionLineage::Root,
            true,
            Instant::now() + MODEL_CATALOG_DEADLINE,
        )
        .await
    }

    /// Uses one catalog GET per operation and retries a transient lookup once,
    /// releasing the failed operation before backoff. Reserves ten seconds for
    /// creation, acknowledgement and registration within `startup_deadline`.
    ///
    /// # Errors
    /// As [`Self::resolve_turn_scoped_provider`], retaining the lookup cause
    /// when the startup budget cannot fit a retry.
    pub async fn resolve_spawned_child_provider(
        &self,
        selected: SelectedProviderConfiguration,
        limits: SubscriptionRequestLimits,
        startup_deadline: std::time::Instant,
    ) -> Result<ResolvedProvider, NativeModelResolutionError> {
        let single = self.clone().without_model_lookup_retries();
        let attempt = |deadline| {
            single.resolve_once(
                selected.clone(),
                limits,
                SessionLineage::SpawnedChild,
                false,
                deadline,
            )
        };
        let deadline = Instant::from_std(startup_deadline);
        native!(
            super::child::resolve(
                attempt,
                selected.route().requested_model(),
                Some(deadline),
                |delay| self.child_lookup_backoff(delay)
            )
            .await,
            attempt(deadline).await
        )
    }
}

#[cfg(all(test, feature = "codex", feature = "grok", feature = "claude"))]
mod tests {
    use super::*;
    use crate::subscriptions::{
        NativeProvider,
        reresolve::tests::{BASE, resolved},
        vertical::require_vertical,
    };

    #[tokio::test]
    async fn a_foreign_credential_selection_is_rejected_before_local_io()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let selected = crate::subscriptions::state::tests::child_catalog::selection()?;
        let pins = selected.route();
        let foreign = plakous_model::ProviderRouteSelection::new(
            pins.protocol().clone(),
            pins.route().clone(),
            pins.integration_profile().clone(),
            pins.integration_revision().clone(),
            pins.auth_profile().clone(),
            pins.auth_revision().clone(),
            pins.authority_class().clone(),
            plakous_model::CredentialSelectionId::new("other")?,
            pins.requested_model().clone(),
        );
        let foreign = SelectedProviderConfiguration::new(foreign, selected.behavior().clone())?;
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("uncreated");
        let subscriptions = NativeSubscriptions::new(
            crate::subscriptions::SubscriptionPaths::from_xdg_state_home(&root)?,
        );
        let limits = SubscriptionRequestLimits::new(1, 1, 8, 1_000_000, None, 0)?;
        let result = subscriptions
            .resolve_turn_scoped_provider_for_attach(foreign, limits)
            .await;
        assert_eq!(
            result.err(),
            Some(NativeModelResolutionError::after_selection(
                pins.requested_model().clone(),
                NativeSubscriptionError::ProviderConfigurationRejected,
            ))
        );
        assert!(!root.exists());
        Ok(())
    }

    #[test]
    fn configuration_requires_exact_evidence_and_policy() -> Result<(), Box<dyn std::error::Error>>
    {
        // The script has no Responses evidence and disables the replay Claude requires.
        for (provider, expected) in [
            (NativeProvider::Codex, NativeSubscriptionError::Internal),
            (NativeProvider::Xai, NativeSubscriptionError::Internal),
            (
                NativeProvider::Claude,
                NativeSubscriptionError::ProviderConfigurationRejected,
            ),
        ] {
            let fixture = resolved(&BASE)?;
            let selected = fixture.configuration().selected().clone();
            let authority = fixture.initial_authority().clone();
            assert_eq!(
                configure(
                    &selected,
                    require_vertical(provider)?,
                    fixture.model,
                    authority
                )
                .err(),
                Some(expected)
            );
        }
        Ok(())
    }

    #[test]
    fn named_tier_requires_the_exact_fresh_row_before_compilation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tier = plakous_model::ProviderServiceTierId::new("ultrafast")?;
        for (advertised, expected) in [
            (
                "priority",
                NativeSubscriptionError::ProcessingTierNotAdvertised(tier.clone()),
            ),
            ("ultrafast", NativeSubscriptionError::Internal),
        ] {
            let mut fixture = resolved(&BASE)?;
            let selected = fixture.configuration().selected();
            let mut behavior = selected.behavior().clone();
            behavior.processing_tier =
                plakous_model::ProcessingTierDisposition::ProviderNamed(tier.clone());
            let selected = SelectedProviderConfiguration::new(selected.route().clone(), behavior)?;
            fixture.model.service_tiers.push(advertised.into());
            let authority = fixture.initial_authority().clone();
            assert_eq!(
                configure(
                    &selected,
                    require_vertical(NativeProvider::Codex)?,
                    fixture.model,
                    authority
                )
                .err(),
                Some(expected)
            );
        }
        Ok(())
    }
}
