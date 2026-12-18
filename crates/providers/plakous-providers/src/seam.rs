//! The seam between routes and the model runtime.
//!
//! [`RouteModel`] is the one `LanguageModel` implementation every route row
//! shares: it lowers a plan once with the route's codec, lets the route's
//! hooks finalize the body and add headers, seals the prepared-call record
//! and hands the sealed bytes to [`dispatch::run`]. [`connect`] builds one
//! from a [`ConnectRequest`] naming a registry row. This is the only module
//! that names `PreparedCallRecord`, `RuntimeModelAuthority` and
//! `ConfiguredLanguageModel`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use plakous_model::subscription_limit::{SubscriptionRequestClass, SubscriptionRequestGate};
use plakous_model::{
    Clock, CompiledProviderConfiguration, ConfiguredLanguageModel, CountObservation, Digest,
    DigestDomain, LanguageModel, ModelPreparationContext, ModelPreparationError,
    ModelPreparationErrorKind, PreparedCallRecord, PreparedModelCall, PreparedModelProjection,
    PreparedOutputLimit, PreparedTokenProjection, ProtocolId, ProviderConfigurationError,
    ResolvedModelDescriptor, RuntimeModelAuthority, RuntimeModelAuthorityError,
    RuntimeModelAuthorityOperation, RuntimeModelAuthorityWaitOperation,
    StandardIntegrationAuthority, Timestamp, ValidatedRequestPlan,
};
use serde_json::{Map, Value};

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CustodyError, CustodySlot, CustodyStatus, IdentityDigest,
};
use crate::codec::{self, LowerCx, Lowered, WireCodec};
use crate::dispatch::{self, Dispatch, DispatchGuard, GuardError};
use crate::registry::{self, HeaderList, RequestCx, RouteSpec};
use crate::transport::RouteTransport;

/// One configured route and model: the only `LanguageModel` implementation.
pub struct RouteModel {
    pub(crate) spec: &'static RouteSpec,
    pub(crate) limits: dispatch::DispatchLimits,
    pub(crate) codec: &'static dyn WireCodec,
    pub(crate) guard: DispatchGuard,
    pub(crate) transport: RouteTransport,
    pub(crate) descriptor: ResolvedModelDescriptor,
    pub(crate) model: String,
    pub(crate) max_output: NonZeroU32,
    pub(crate) auto_compact: Option<u64>,
    /// The account the route connected to, as the custodian names it.
    pub(crate) account: IdentityDigest,
    /// The same account as the runtime's model binding.
    pub(crate) account_binding: Digest,
    pub(crate) credential_authority: Digest,
    pub(crate) wire_identity: BTreeMap<String, String>,
    pub(crate) extensions: Map<String, Value>,
    pub(crate) endpoint: Option<(String, String)>,
    pub(crate) lineage: plakous_model::SessionLineage,
    pub(crate) authority_valid_for: Option<u64>,
    /// The configuration identities every admitted plan must name, when the
    /// route knows its configuration at connect time.
    pub(crate) configuration: Option<(
        plakous_model::SelectedProviderConfigurationId,
        plakous_model::EffectiveProviderConfigurationId,
    )>,
}

impl RouteModel {
    /// The route row.
    #[must_use]
    pub const fn spec(&self) -> &'static RouteSpec {
        self.spec
    }

    fn request_cx<'a>(
        &'a self,
        plan: &'a ValidatedRequestPlan,
        context: &'a ModelPreparationContext,
        body: &'a [u8],
    ) -> RequestCx<'a> {
        RequestCx {
            spec: self.spec,
            model: &self.model,
            body,
            wire_identity: &self.wire_identity,
            context,
            plan,
            lineage: self.lineage,
        }
    }

    /// Fresh authority from the custodian's current facts.
    async fn authority(
        &self,
        checked_at: Timestamp,
    ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError> {
        let facts = self
            .guard
            .facts()
            .await
            .map_err(|_| RuntimeModelAuthorityError::Unreachable)?;
        authority_from(
            &self.descriptor,
            &facts,
            self.account,
            self.account_binding,
            self.credential_authority,
            checked_at,
            self.authority_valid_for,
        )
    }

    /// Seals the record of one lowered body, for all three codecs.
    fn seal(
        &self,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
        lowered: &Lowered,
    ) -> Result<PreparedCallRecord, ModelPreparationError> {
        let invalid = |message: &str| {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                message,
            )
        };
        let record = &self.spec.record;
        let body = lowered.body.as_slice();
        let digest = Digest::sha256(DigestDomain::Blob, 1, &[record.wire_domain, body])
            .map_err(|error| invalid(&error.to_string()))?;
        let output = lowered
            .output_limit
            .map(|tokens| {
                PreparedOutputLimit::enforced_wire_maximum(
                    tokens,
                    record.output_field,
                    digest,
                    record.lowering_revision,
                )
            })
            .transpose()?;
        let size =
            u64::try_from(body.len()).map_err(|_| invalid("the request body is too large"))?;
        let measurement = self
            .descriptor
            .context_contract()
            .and_then(|contract| contract.measurements().first());
        let measured = self
            .spec
            .hooks
            .input_tokens
            .map_or(Some(size), |count| count(body))
            .ok_or_else(|| invalid("the request's input count is not representable"))?;
        let observation = match (measurement, record.missing_measurement) {
            (Some(measurement), _) => Some(
                CountObservation::new(
                    measurement.certificate_id(),
                    measurement.revision(),
                    measured,
                )
                .map_err(|error| invalid(&error.to_string()))?,
            ),
            (None, Some(message)) => return Err(invalid(message)),
            (None, None) => None,
        };
        let tokens = PreparedTokenProjection::new(digest, size, observation)?.with_wire_analysis(
            body,
            record.image_maximum,
            context,
        )?;
        let projection = PreparedModelProjection::new(
            &self.descriptor,
            plan,
            context,
            ProtocolId::new(record.family).map_err(|error| invalid(&error.to_string()))?,
            record.lowering_revision,
            record.projection_revision,
            record.accounting_revision,
            digest,
            size,
            tokens,
            lowered.cache_use,
            output,
        )?;
        PreparedCallRecord::for_prepared(&self.descriptor, plan, projection, context)
    }
}

/// Runtime authority from `facts`, for the account the route connected to.
fn authority_from(
    descriptor: &ResolvedModelDescriptor,
    facts: &AccountFacts,
    account: IdentityDigest,
    account_binding: Digest,
    credential_authority: Digest,
    checked_at: Timestamp,
    valid_for_secs: Option<u64>,
) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError> {
    match facts.account_binding {
        Some(current) if current != account => {
            return Err(RuntimeModelAuthorityError::AccountChanged);
        }
        _ => {}
    }
    let (CustodyStatus::Ready, Some(_), Some(generation)) =
        (facts.status, facts.account_binding, facts.generation)
    else {
        return Err(RuntimeModelAuthorityError::AwaitingCredential);
    };
    let valid_until = valid_for_secs.and_then(|secs| {
        checked_at
            .seconds()
            .checked_add(secs)
            .and_then(|seconds| Timestamp::new(seconds, checked_at.nanoseconds()).ok())
    });
    RuntimeModelAuthority::new(
        descriptor,
        account_binding,
        credential_authority,
        generation.get(),
        checked_at,
        valid_until.or_else(|| {
            descriptor
                .context_contract()
                .and_then(|c| c.capacity().freshness().expires_at())
        }),
    )
}

impl LanguageModel for RouteModel {
    fn reference_compaction_trigger(&self) -> Option<u64> {
        self.auto_compact
    }

    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move { self.authority(checked_at).await })
    }

    /// Parks a subscription round until its login is Ready on the same
    /// account. A login is cross-process, so this polls the custodian's
    /// facts; the runtime bounds and cancels the wait.
    fn wait_for_runtime_authority(self: Arc<Self>) -> RuntimeModelAuthorityWaitOperation {
        Box::pin(async move {
            if !matches!(self.spec.auth, registry::AuthSpec::OAuth(_)) {
                return Err(RuntimeModelAuthorityError::Unavailable);
            }
            let mut delay = std::time::Duration::from_millis(250);
            loop {
                match self.guard.facts().await {
                    Ok(facts) => match facts.account_binding {
                        Some(current) if current != self.account => {
                            return Err(RuntimeModelAuthorityError::AccountChanged);
                        }
                        Some(_)
                            if facts.status == CustodyStatus::Ready
                                && facts.generation.is_some() =>
                        {
                            return Ok(());
                        }
                        _ => {}
                    },
                    Err(GuardError::Custody(
                        CustodyError::ScopeDenied | CustodyError::Disabled,
                    )) => {
                        return Err(RuntimeModelAuthorityError::CredentialRefused);
                    }
                    Err(_) => {}
                }
                #[cfg(target_arch = "wasm32")]
                plakous_model::local_runtime::sleep(delay).await;
                #[cfg(not(target_arch = "wasm32"))]
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(2));
            }
        })
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        context
            .authority()
            .validate(&self.descriptor, context.prepared_at())?;
        if context.authority().account_binding() != self.account_binding
            || context.authority().credential_authority_binding() != self.credential_authority
        {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        let request = plan.request();
        if self.configuration.is_some_and(|expected| {
            expected
                != (
                    request.selected_provider_configuration_id(),
                    request.effective_provider_configuration_id(),
                )
        }) {
            return Err(ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                "the request names another provider configuration",
            ));
        }
        let codec::Prepared {
            mut lowered,
            decoder,
            recovery,
        } = self.codec.prepare(
            &plan,
            &LowerCx {
                compat: &self.spec.compat,
                descriptor: &self.descriptor,
                context: &context,
                model: &self.model,
                max_output: self.max_output,
                wire_identity: &self.wire_identity,
                extensions: &self.extensions,
            },
        )?;
        if let Some(finalize) = self.spec.hooks.finalize_body {
            let body = finalize(
                &self.request_cx(&plan, &context, &lowered.body),
                lowered.body.clone(),
            )?;
            lowered.body = body;
        }
        let record = self.seal(&plan, &context, &lowered)?;
        let mut headers = HeaderList::new();
        (self.spec.hooks.headers)(
            &self.request_cx(&plan, &context, &lowered.body),
            &mut headers,
        )?;
        let turn = matches!(
            plan.request().metadata().root(),
            plakous_model::ModelOperationRoot::Turn(_)
        );
        // A relayed ordinary round asks the driver for its durable fence
        // before the gateway sends, so a restart can recover the journal.
        #[cfg(feature = "gateway-client")]
        let deferred = turn && recovery.is_some() && self.transport.gateway().is_some();
        #[cfg(not(feature = "gateway-client"))]
        let deferred = false;
        let dispatch = Dispatch {
            spec: self.spec,
            limits: self.limits,
            codec: self.codec,
            lowered: Arc::new(lowered),
            headers,
            guard: self.guard.for_call(),
            transport: self.transport.clone(),
            class: SubscriptionRequestClass::Inference,
            model: self.model.clone(),
            account: Some(self.account_binding),
            decoder,
            recovery_decoder: turn.then_some(recovery).flatten(),
            endpoint: self.endpoint.clone(),
        };
        Ok(PreparedModelCall::new(record, move |call| {
            let call = if turn {
                call.with_ordinary_round()
            } else {
                call
            };
            dispatch::run(dispatch, call)
        })
        .with_deferred_dispatch(deferred))
    }

    #[cfg(feature = "gateway-client")]
    fn recover_round(
        self: Arc<Self>,
        prepared: PreparedCallRecord,
        locator: plakous_model::ModelJournalLocator,
        cancellation: plakous_model::CancellationToken,
    ) -> plakous_model::ModelJournalRecoveryOperation {
        Box::pin(async move {
            Box::pin(dispatch::recover(
                self.spec,
                self.limits,
                self.codec,
                &self.transport,
                &self.descriptor,
                &self.model,
                Some(self.account_binding),
                &prepared,
                &locator,
                cancellation,
            ))
            .await
        })
    }
}

/// Everything [`connect`] needs to configure one route and model.
pub struct ConnectRequest {
    /// The persisted route id of a [`registry::ROUTES`] row.
    pub route: String,
    /// The wire model id.
    pub model: String,
    /// The resolved model.
    pub descriptor: ResolvedModelDescriptor,
    /// The compiled provider configuration for `descriptor`.
    pub configuration: CompiledProviderConfiguration,
    /// Who holds the credential.
    pub custodian: Arc<dyn CredentialCustodian>,
    /// The custodied account.
    pub slot: CustodySlot,
    /// Meters every physical attempt, when present.
    pub gate: Option<Arc<dyn SubscriptionRequestGate>>,
    /// Direct or through a credential gateway.
    pub transport: RouteTransport,
    /// The wall clock initial authority is observed at.
    pub clock: Arc<dyn Clock>,
    /// The route's account binding, as the runtime's model binding digest.
    pub account_binding: Digest,
    /// The route's credential authority binding.
    pub credential_authority: Digest,
    /// The configured output maximum.
    pub max_output: NonZeroU32,
    /// Route-supplied top-level body members, emitted as given.
    pub extensions: Map<String, Value>,
}

/// A connected route. Side ports (retrieval, images) and the re-resolver
/// join this value as their packages land.
#[non_exhaustive]
pub struct Connected {
    /// The configured model.
    pub model: ConfiguredLanguageModel,
}

/// Why [`connect`] refused. Nothing was sent upstream.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectError {
    /// No registry row has this route id.
    #[error("the route is not in this build")]
    UnknownRoute,
    /// This build carries no codec for the row's grammar.
    #[error("the route's wire codec is not in this build")]
    NoCodec,
    /// The row's compat flags belong to another grammar.
    #[error("the route's compat flags do not match its grammar")]
    CompatMismatch,
    /// The credential could not be read or is not ready.
    #[error("the route's credential is not available")]
    Credential(#[from] GuardError),
    /// Initial authority could not be established.
    #[error(transparent)]
    Authority(#[from] RuntimeModelAuthorityError),
    /// The configuration does not belong to the model.
    #[error(transparent)]
    Configuration(#[from] ProviderConfigurationError),
}

/// Optional overrides for [`connect_with`].
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Dynamic `(origin, path)` override for routes without fixed URLs.
    pub endpoint: Option<(String, String)>,
    /// Register as a custom integration (`ConfiguredLanguageModel::custom`).
    pub custom: bool,
    /// Root vs spawned-child session lineage.
    pub lineage: plakous_model::SessionLineage,
    /// Authority validity duration in seconds after observation, if bounded.
    pub authority_valid_for: Option<u64>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            endpoint: None,
            custom: false,
            lineage: plakous_model::SessionLineage::Root,
            authority_valid_for: None,
        }
    }
}

/// Configures the route `request` names over its custodian.
///
/// # Errors
/// Refuses an unknown route, a missing codec, and a credential that is not
/// ready.
pub async fn connect(request: ConnectRequest) -> Result<Connected, ConnectError> {
    connect_with(request, ConnectOptions::default()).await
}

/// [`ConnectRequest`] without the configuration, for [`open`].
pub struct OpenRequest {
    /// The persisted route id of a [`registry::ROUTES`] row.
    pub route: String,
    /// The wire model id.
    pub model: String,
    /// The resolved model.
    pub descriptor: ResolvedModelDescriptor,
    /// Who holds the credential.
    pub custodian: Arc<dyn CredentialCustodian>,
    /// The custodied account.
    pub slot: CustodySlot,
    /// Meters every physical attempt, when present.
    pub gate: Option<Arc<dyn SubscriptionRequestGate>>,
    /// Direct or through a credential gateway.
    pub transport: RouteTransport,
    /// The wall clock initial authority is observed at.
    pub clock: Arc<dyn Clock>,
    /// The route's account binding, as the runtime's model binding digest.
    pub account_binding: Digest,
    /// The route's credential authority binding.
    pub credential_authority: Digest,
    /// The configured output maximum.
    pub max_output: NonZeroU32,
    /// Route-supplied top-level body members, emitted as given.
    pub extensions: Map<String, Value>,
}

/// Opens the route `request` names over its custodian, returning the model
/// and the authority observed at open, for a product that compiles its
/// configuration against that authority.
///
/// # Errors
/// Refuses an unknown route, a missing codec, and a credential that is not
/// ready.
pub async fn open(
    request: OpenRequest,
    options: &ConnectOptions,
) -> Result<(Arc<RouteModel>, RuntimeModelAuthority), ConnectError> {
    let spec = registry::route(&request.route).ok_or(ConnectError::UnknownRoute)?;
    if spec.compat.api() != spec.api {
        return Err(ConnectError::CompatMismatch);
    }
    codec::for_api(spec.api).ok_or(ConnectError::NoCodec)?;
    let facts = request.custodian.facts(&request.slot).await;
    open_ready(
        request,
        options.clone(),
        facts.map_err(GuardError::from)?,
        None,
    )
}

fn open_ready(
    request: OpenRequest,
    options: ConnectOptions,
    facts: AccountFacts,
    configuration: Option<(
        plakous_model::SelectedProviderConfigurationId,
        plakous_model::EffectiveProviderConfigurationId,
    )>,
) -> Result<(Arc<RouteModel>, RuntimeModelAuthority), ConnectError> {
    let spec = registry::route(&request.route).ok_or(ConnectError::UnknownRoute)?;
    if spec.compat.api() != spec.api {
        return Err(ConnectError::CompatMismatch);
    }
    let codec = codec::for_api(spec.api).ok_or(ConnectError::NoCodec)?;
    let guard = DispatchGuard::new(request.custodian, request.slot, request.gate);
    let account = facts.account_binding.ok_or(GuardError::NotReady)?;
    let authority = authority_from(
        &request.descriptor,
        &facts,
        account,
        request.account_binding,
        request.credential_authority,
        request.clock.now(),
        options.authority_valid_for,
    )?;
    let model = Arc::new(RouteModel {
        spec,
        limits: dispatch::DispatchLimits::default(),
        codec,
        guard,
        transport: request.transport,
        descriptor: request.descriptor,
        model: request.model,
        max_output: request.max_output,
        auto_compact: None,
        account,
        account_binding: request.account_binding,
        credential_authority: request.credential_authority,
        wire_identity: facts.wire_identity,
        extensions: request.extensions,
        endpoint: options.endpoint,
        lineage: options.lineage,
        authority_valid_for: options.authority_valid_for,
        configuration,
    });
    Ok((model, authority))
}

/// [`connect_with`] over `facts` the caller already read from the request's
/// custodian, for a constructor that cannot await.
///
/// # Errors
/// As [`connect_with`].
pub fn connect_ready(
    request: ConnectRequest,
    options: ConnectOptions,
    facts: AccountFacts,
) -> Result<Connected, ConnectError> {
    let ConnectRequest {
        route,
        model,
        descriptor,
        configuration,
        custodian,
        slot,
        gate,
        transport,
        clock,
        account_binding,
        credential_authority,
        max_output,
        extensions,
    } = request;
    let config_ids = (
        configuration.selected_identity(),
        configuration.effective_identity(),
    );
    let opened = OpenRequest {
        route,
        model,
        descriptor,
        custodian,
        slot,
        gate,
        transport,
        clock,
        account_binding,
        credential_authority,
        max_output,
        extensions,
    };
    let custom = options.custom;
    let (model, authority) = open_ready(opened, options, facts, Some(config_ids))?;
    let model = if custom {
        ConfiguredLanguageModel::custom(model, configuration, authority)?
    } else {
        ConfiguredLanguageModel::new(
            &StandardIntegrationAuthority::release_owned(),
            model,
            configuration,
            authority,
        )?
    };
    Ok(Connected { model })
}

/// Configures the route `request` names over its custodian with optional
/// endpoint and integration-class overrides.
///
/// # Errors
/// Refuses an unknown route, a missing codec, and a credential that is not
/// ready.
pub async fn connect_with(
    request: ConnectRequest,
    options: ConnectOptions,
) -> Result<Connected, ConnectError> {
    let spec = registry::route(&request.route).ok_or(ConnectError::UnknownRoute)?;
    if spec.compat.api() != spec.api {
        return Err(ConnectError::CompatMismatch);
    }
    codec::for_api(spec.api).ok_or(ConnectError::NoCodec)?;
    let facts = request.custodian.facts(&request.slot).await;
    connect_ready(request, options, facts.map_err(GuardError::from)?)
}
