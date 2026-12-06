//! The immutable route authority bound to one catalog receipt.

use crate::auth::custody::CustodyStatus;

use super::RefreshForce;
use super::custodied::CustodiedLogin;
use super::{
    ACCESS_REFRESH_LEAD_SECONDS, Arc, CatalogReceiptCore, CatalogRenewal, Future,
    GrokCodingProfile, ManagerCore, RuntimeModelAuthorityError, SubscriptionRequestPermit,
    Timestamp, XaiNativeAuthError, access_needs_refresh, fmt, system_unix_seconds,
};

/// Binds one exact catalog receipt to a new immutable route authority.
pub(super) fn native_route_authority(
    core: &Arc<ManagerCore>,
    receipt: &CatalogReceiptCore,
) -> Result<crate::xai::XaiRenewedAuthority, XaiNativeAuthError> {
    let admission = crate::xai::NativeXaiCatalogAdmission::new(
        receipt.public.entries.clone(),
        GrokCodingProfile::pinned_compatibility().profile_id()?,
        receipt.public.observed_at,
        receipt.public.expires_at,
        receipt.fence.generation().get(),
        receipt.selection_epoch.clone(),
    );
    Ok(crate::xai::XaiRenewedAuthority {
        authority: Arc::new(NativeRouteAuthority {
            core: Arc::clone(core),
            expected_receipt: receipt.clone(),
        }),
        admission,
    })
}

#[derive(Clone)]
struct NativeRouteAuthority {
    pub(super) core: Arc<ManagerCore>,
    pub(super) expected_receipt: CatalogReceiptCore,
}

impl NativeRouteAuthority {
    fn ready_selection(&self) -> Result<String, RuntimeModelAuthorityError> {
        if let Some(login) = &self.core.custodied {
            return self.custodied_ready_selection(login);
        }
        #[cfg(target_arch = "wasm32")]
        return Err(RuntimeModelAuthorityError::Invalid);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let store = self
                .core
                .store()
                .map_err(|_| RuntimeModelAuthorityError::Invalid)?;
            let fence = store
                .load()
                .map_err(|_| RuntimeModelAuthorityError::Invalid)?
                .ok_or(RuntimeModelAuthorityError::AwaitingCredential)?;
            if fence.status() != crate::auth::CredentialStatus::Ready {
                if matches!(
                    store
                        .offline_lifecycle()
                        .map_err(|_| RuntimeModelAuthorityError::Invalid)?,
                    crate::auth::OfflineCredentialLifecycle::Refreshing
                        | crate::auth::OfflineCredentialLifecycle::Ready
                ) {
                    return Err(RuntimeModelAuthorityError::Stale);
                }
                return Err(RuntimeModelAuthorityError::AwaitingCredential);
            }
            if fence.account_binding() != &self.expected_receipt.public.account {
                return Err(RuntimeModelAuthorityError::AccountChanged);
            }
            if fence.generation() < self.expected_receipt.fence.generation() {
                return Err(RuntimeModelAuthorityError::ForeignAuthority);
            }
            self.core
                .read_stored(&fence)
                .map(|stored| stored.selection_epoch.clone())
                .map_err(|_| RuntimeModelAuthorityError::Invalid)
        }
    }

    /// The custodied counterpart of [`Self::ready_selection`], on the kept
    /// facts.
    fn custodied_ready_selection(
        &self,
        login: &CustodiedLogin,
    ) -> Result<String, RuntimeModelAuthorityError> {
        match login.facts().status {
            CustodyStatus::Ready => {}
            CustodyStatus::Refreshing => return Err(RuntimeModelAuthorityError::Stale),
            _ => return Err(RuntimeModelAuthorityError::AwaitingCredential),
        }
        let ready = login
            .ready()
            .map_err(|_| RuntimeModelAuthorityError::Invalid)?;
        if ready.fence.account_binding() != &self.expected_receipt.public.account {
            return Err(RuntimeModelAuthorityError::AccountChanged);
        }
        if ready.fence.generation() < self.expected_receipt.fence.generation() {
            return Err(RuntimeModelAuthorityError::ForeignAuthority);
        }
        Ok(ready.selection_epoch.clone())
    }

    async fn route_refresh(&self, force: bool) -> Result<(), crate::xai::XaiAuthError> {
        // A custodian refreshes a rejected grant only while it still holds
        // this receipt's generation.
        let force = match (force, &self.core.custodied) {
            (false, _) => RefreshForce::IfDue,
            (true, None) => RefreshForce::Always,
            (true, Some(_)) => RefreshForce::WhileCurrent(self.expected_receipt.fence.generation()),
        };
        self.core
            .refresh_with_force(
                Some(&self.expected_receipt.public.account),
                Some(&self.expected_receipt.selection_epoch),
                Some(&self.expected_receipt.authority_id),
                force,
            )
            .await
            .map_err(|error| match error {
                XaiNativeAuthError::SelectionChanged | XaiNativeAuthError::AccountChanged => {
                    crate::xai::XaiAuthError::BindingMismatch
                }
                XaiNativeAuthError::NotLoggedIn | XaiNativeAuthError::NotReady => {
                    crate::xai::XaiAuthError::MissingCredential
                }
                _ => crate::xai::XaiAuthError::CredentialSource,
            })
    }

    /// The claimed refresh and the authenticated catalog resolution
    /// `resolve_model_with_evidence` performs, both bound to this exact
    /// selection, then its resolution lease. The new receipt must keep the
    /// account, selection epoch and credential authority; only the
    /// generation may advance.
    async fn renew_route(
        &self,
        floor: &crate::xai::XaiRenewalFloor,
    ) -> Result<crate::xai::XaiRenewedAuthority, crate::xai::XaiAuthError> {
        self.renew_route_selection(floor, &self.expected_receipt.selection_epoch)
            .await
    }

    async fn renew_route_selection(
        &self,
        floor: &crate::xai::XaiRenewalFloor,
        selection: &str,
    ) -> Result<crate::xai::XaiRenewedAuthority, crate::xai::XaiAuthError> {
        let transient = |_| crate::xai::XaiAuthError::CredentialSource;
        let expected = &self.expected_receipt;
        let receipt = self
            .core
            .refresh_catalog_with(Some(&CatalogRenewal {
                account: &expected.public.account,
                selection_epoch: selection,
                authority_id: &expected.authority_id,
                floor,
            }))
            .await
            .map_err(|error| match error {
                XaiNativeAuthError::SelectionChanged | XaiNativeAuthError::AccountChanged => {
                    crate::xai::XaiAuthError::BindingMismatch
                }
                _ => crate::xai::XaiAuthError::CredentialSource,
            })?;
        if receipt.public.account != expected.public.account
            || receipt.selection_epoch != selection
            || receipt.authority_id != expected.authority_id
            || receipt.fence.generation() < expected.fence.generation()
        {
            crate::xai::route::log_authority_rejection("native.renew.binding");
            return Err(crate::xai::XaiAuthError::BindingMismatch);
        }
        let resolution_lease = self
            .core
            .acquire_resolution_lease(&receipt)
            .map_err(transient)?;
        let catalog = self
            .core
            .catalog
            .lock()
            .map_err(|_| crate::xai::XaiAuthError::CredentialSource)?;
        if catalog.as_ref() != Some(&receipt) {
            return Err(crate::xai::XaiAuthError::CredentialSource);
        }
        let renewed = native_route_authority(&self.core, &receipt).map_err(transient)?;
        self.core
            .ensure_resolution_receipt_current(&receipt)
            .map_err(transient)?;
        drop(catalog);
        #[cfg_attr(
            target_arch = "wasm32",
            expect(clippy::drop_non_drop, reason = "the wasm32 lease is uninhabited")
        )]
        drop(resolution_lease);
        Ok(renewed)
    }
}

impl crate::xai::XaiSubscriptionCredentialAuthority for NativeRouteAuthority {
    fn account_binding(&self) -> &str {
        self.expected_receipt.public.account.as_str()
    }

    fn credential_authority(&self) -> &str {
        &self.expected_receipt.authority_id
    }

    fn credential_generation(&self) -> u64 {
        self.expected_receipt.fence.generation().get()
    }

    fn selection_epoch(&self) -> &str {
        &self.expected_receipt.selection_epoch
    }

    fn ensure_credential_ready(&self) -> Result<(), RuntimeModelAuthorityError> {
        if self.ready_selection()? != self.expected_receipt.selection_epoch {
            return Err(RuntimeModelAuthorityError::AwaitingCredential);
        }
        Ok(())
    }

    fn ready_selection(&self) -> Result<String, RuntimeModelAuthorityError> {
        NativeRouteAuthority::ready_selection(self)
    }

    fn renew_ready<'a>(
        &'a self,
        selection: &'a str,
        floor: &'a crate::xai::XaiRenewalFloor,
        clock: &'a dyn plakous_model::Clock,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<crate::xai::XaiRenewedAuthority, RuntimeModelAuthorityError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            floor.note(clock.now());
            let result = self.renew_route_selection(floor, selection).await;
            floor.clear();
            if let Ok(renewed) = result {
                return Ok(renewed);
            }
            self.core
                .observe()
                .await
                .map_err(|_| RuntimeModelAuthorityError::Unavailable)?;
            let reader = self.clone();
            let current =
                crate::xai::native_auth::read_authority(move || reader.ready_selection()).await?;
            match current {
                Err(error) => Err(error),
                Ok(current) if current != selection => {
                    Err(RuntimeModelAuthorityError::AwaitingCredential)
                }
                Ok(_) => Err(RuntimeModelAuthorityError::Stale),
            }
        })
    }

    fn revalidate_runtime_authority(
        &self,
        checked_at: Timestamp,
    ) -> Result<crate::xai::XaiRevalidatedSubscriptionAuthority, RuntimeModelAuthorityError> {
        self.core
            .ensure_route_current(&self.expected_receipt, true)
            .map_err(|_| RuntimeModelAuthorityError::Stale)?;
        if checked_at < self.expected_receipt.public.observed_at
            || checked_at >= self.expected_receipt.public.expires_at
        {
            crate::xai::route::log_authority_rejection("native.catalog_time");
            return Err(RuntimeModelAuthorityError::Stale);
        }
        let held = match &self.core.custodied {
            Some(login) => login
                .ready()
                .map(|ready| (ready.selection_epoch.clone(), ready.expires_at)),
            #[cfg(not(target_arch = "wasm32"))]
            None => self
                .core
                .read_stored(&self.expected_receipt.fence)
                .map(|stored| (stored.selection_epoch.clone(), stored.expires_at)),
            #[cfg(target_arch = "wasm32")]
            None => Err(XaiNativeAuthError::Custodied),
        };
        let (selection_epoch, expires_at) = held.map_err(|_| {
            crate::xai::route::log_authority_rejection("native.stored_selection");
            RuntimeModelAuthorityError::Stale
        })?;
        if selection_epoch != self.expected_receipt.selection_epoch {
            crate::xai::route::log_authority_rejection("native.stored_selection");
            return Err(RuntimeModelAuthorityError::Stale);
        }
        let current_unix =
            system_unix_seconds().map_err(|_| RuntimeModelAuthorityError::Unavailable)?;
        if access_needs_refresh(expires_at, current_unix, ACCESS_REFRESH_LEAD_SECONDS) {
            crate::xai::route::log_authority_rejection("native.credential_time");
            return Err(RuntimeModelAuthorityError::Stale);
        }
        let credential_valid_until =
            Timestamp::new(expires_at.saturating_sub(ACCESS_REFRESH_LEAD_SECONDS), 0)
                .map_err(|_| RuntimeModelAuthorityError::Invalid)?;
        if credential_valid_until <= checked_at {
            crate::xai::route::log_authority_rejection("native.credential_time");
            return Err(RuntimeModelAuthorityError::Stale);
        }
        Ok(crate::xai::XaiRevalidatedSubscriptionAuthority::new(
            credential_valid_until,
        ))
    }

    fn refresh_if_needed(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), crate::xai::XaiAuthError>> + Send + '_>>
    {
        Box::pin(self.route_refresh(false))
    }

    fn refresh_after_rejection(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), crate::xai::XaiAuthError>> + Send + '_>>
    {
        Box::pin(self.route_refresh(true))
    }

    fn renew<'a>(
        &'a self,
        floor: &'a crate::xai::XaiRenewalFloor,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<crate::xai::XaiRenewedAuthority, crate::xai::XaiAuthError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(self.renew_route(floor))
    }

    fn preflight(&self) -> Result<(), crate::xai::XaiAuthError> {
        self.core
            .ensure_route_current(&self.expected_receipt, false)
            .map_err(|_| crate::xai::XaiAuthError::BindingMismatch)
    }

    fn acquire(
        &self,
    ) -> Result<crate::xai::XaiSubscriptionCredentialGrant, crate::xai::XaiAuthError> {
        self.core.acquire_grant(&self.expected_receipt)
    }

    fn acquire_inference_permit(
        &self,
        input_liability: u64,
    ) -> Result<Option<Box<dyn SubscriptionRequestPermit>>, crate::xai::XaiAuthError> {
        self.core
            .request_gate
            .as_ref()
            .map(|gate| gate.acquire_inference(input_liability))
            .transpose()
            .map_err(|_| crate::xai::XaiAuthError::CredentialSource)
    }

    fn revalidate(
        &self,
        _outgoing: &crate::xai::XaiSubscriptionCredentialGrant,
    ) -> Result<(), crate::xai::XaiAuthError> {
        self.core
            .ensure_route_receipt_current_while_leased(&self.expected_receipt)
            .map_err(|_| crate::xai::XaiAuthError::BindingMismatch)
    }

    fn observe(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), RuntimeModelAuthorityError>> + Send + '_>>
    {
        Box::pin(async move {
            self.core
                .observe()
                .await
                .map_err(|_| RuntimeModelAuthorityError::Unavailable)
        })
    }
}

impl fmt::Debug for NativeRouteAuthority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("NativeRouteAuthority(<redacted selected slot>)")
    }
}
