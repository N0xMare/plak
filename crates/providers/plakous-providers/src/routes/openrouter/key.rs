//! The `OpenRouter` key: its source-owned binding, the route identity the
//! key and retention policy fix, and the custodian the three wires and
//! their side requests read the key through.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use plakous_model::{Clock, Digest, DigestDomain, DigestError, IdentityError, RouteId};

use crate::auth::CredentialGeneration;
pub use crate::auth::api_key::ApiKey;
use crate::auth::api_key::{
    ApiKeyError, ApiKeyGenerationGrant, ApiKeyRequest, ApiKeySource, CredentialProviderTag,
    StaticApiKeySource,
};
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, KeyHeaderForm, RefreshRequest,
};
use crate::registry::openrouter::OPENROUTER_ORIGIN;

/// The wire identity key that turns Plak's attribution headers on.
pub(super) const ATTRIBUTION: &str = "openrouter_attribution";
/// The custody slot every `OpenRouter` key is read through.
pub(super) const SLOT: &str = "openrouter";

/// Restrictions the gateway's provider router applies to every request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenRouterRetentionPolicy {
    /// `OpenRouter`'s documented gateway-default retention.
    GatewayDefault,
    /// Only no-collection, zero-data-retention endpoints.
    Strict,
}

impl OpenRouterRetentionPolicy {
    /// The no-collection, ZDR-required policy.
    #[must_use]
    pub const fn strict() -> Self {
        Self::Strict
    }

    /// The gateway-default policy, without stronger claims.
    #[must_use]
    pub const fn gateway_default() -> Self {
        Self::GatewayDefault
    }

    /// `provider.data_collection`, when constrained.
    #[must_use]
    pub const fn data_collection(self) -> Option<&'static str> {
        match self {
            Self::GatewayDefault => None,
            Self::Strict => Some("deny"),
        }
    }

    /// `provider.zdr`, when constrained.
    #[must_use]
    pub const fn zdr(self) -> Option<bool> {
        match self {
            Self::GatewayDefault => None,
            Self::Strict => Some(true),
        }
    }

    const fn label(self) -> &'static [u8] {
        match self {
            Self::GatewayDefault => b"gateway-default",
            Self::Strict => b"data-collection=deny;zdr=true",
        }
    }
}

/// The non-secret account and authority a key source owns.
#[derive(Clone, Eq, PartialEq)]
pub struct OpenRouterCredentialBinding {
    account_binding: String,
    credential_authority: String,
}

impl OpenRouterCredentialBinding {
    /// A Platform API-key account and authority.
    ///
    /// # Errors
    /// Refuses empty, oversized or non-canonical identifiers.
    pub fn platform(
        account_binding: impl Into<String>,
        credential_authority: impl Into<String>,
    ) -> Result<Self, OpenRouterRouteError> {
        let (account_binding, credential_authority) =
            (account_binding.into(), credential_authority.into());
        let valid = |value: &str| {
            !value.is_empty()
                && value.len() <= 256
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
                })
        };
        if !valid(&account_binding) || !valid(&credential_authority) {
            return Err(OpenRouterRouteError::InvalidCredentialBinding);
        }
        Ok(Self {
            account_binding,
            credential_authority,
        })
    }

    /// The opaque account binding.
    #[must_use]
    pub fn account_binding(&self) -> &str {
        &self.account_binding
    }

    /// The non-secret source authority.
    #[must_use]
    pub fn credential_authority(&self) -> &str {
        &self.credential_authority
    }
}

impl fmt::Debug for OpenRouterCredentialBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterCredentialBinding")
            .finish_non_exhaustive()
    }
}

/// What a key is read for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenRouterCredentialPurpose {
    /// A Responses request.
    Responses,
    /// A Chat Completions request.
    Chat,
    /// A Messages request.
    Messages,
    /// A catalog or key read.
    Catalog,
    /// A hosted retrieval side request.
    Retrieval,
}

/// One credential read for an admitted request of one purpose. Only this
/// crate constructs it, so a metadata selection cannot resolve a key.
#[derive(Debug)]
pub struct OpenRouterCredentialRequest<'a> {
    purpose: OpenRouterCredentialPurpose,
    _borrow: PhantomData<&'a ()>,
}

impl OpenRouterCredentialRequest<'_> {
    const fn new(purpose: OpenRouterCredentialPurpose) -> Self {
        Self {
            purpose,
            _borrow: PhantomData,
        }
    }

    /// The purpose of the admitted request.
    #[must_use]
    pub const fn purpose(&self) -> OpenRouterCredentialPurpose {
        self.purpose
    }
}

impl ApiKeyRequest for OpenRouterCredentialRequest<'_> {
    fn provider(&self) -> CredentialProviderTag {
        CredentialProviderTag::OpenRouterPlatform
    }
    fn origin(&self) -> &str {
        OPENROUTER_ORIGIN
    }
}

/// A non-secret selection that names the audience and resolves no key.
pub struct OpenRouterApiKeySelection(());

impl OpenRouterApiKeySelection {
    /// The official Platform audience.
    #[must_use]
    pub const fn platform() -> Self {
        Self(())
    }
}

impl ApiKeyRequest for OpenRouterApiKeySelection {
    fn provider(&self) -> CredentialProviderTag {
        CredentialProviderTag::OpenRouterPlatform
    }
    fn origin(&self) -> &str {
        OPENROUTER_ORIGIN
    }
}

/// A key generation under the source-owned binding.
pub type OpenRouterKeyGeneration = ApiKeyGenerationGrant<OpenRouterCredentialBinding>;
/// A key source for every purpose.
pub type OpenRouterKeySource =
    dyn for<'a> ApiKeySource<OpenRouterCredentialRequest<'a>, OpenRouterCredentialBinding>;
/// One injected static key.
pub type StaticOpenRouterKeySource = StaticApiKeySource<OpenRouterCredentialBinding>;

/// Binds one static key to the official audience and a source-owned identity.
///
/// # Errors
/// Refuses invalid account or authority identifiers.
pub fn static_openrouter_api_key_source(
    key: ApiKey,
    account: impl Into<String>,
    authority: impl Into<String>,
) -> Result<StaticOpenRouterKeySource, OpenRouterRouteError> {
    let binding = OpenRouterCredentialBinding::platform(account, authority)?;
    Ok(StaticApiKeySource::for_key(
        key,
        CredentialProviderTag::OpenRouterPlatform,
        OPENROUTER_ORIGIN,
        None,
        binding,
    ))
}

/// Binds one static key to an owner-controlled non-secret generation fence.
///
/// # Errors
/// Refuses invalid account, authority or generation identifiers.
pub fn static_openrouter_api_key_source_with_generation_binding(
    key: ApiKey,
    account: impl Into<String>,
    authority: impl Into<String>,
    generation: &[u8],
) -> Result<StaticOpenRouterKeySource, OpenRouterRouteError> {
    let binding = OpenRouterCredentialBinding::platform(account, authority)?;
    let grant = OpenRouterKeyGeneration::from_generation_binding(
        CredentialProviderTag::OpenRouterPlatform,
        binding,
        generation,
    )
    .map_err(|_| OpenRouterRouteError::InvalidCredentialBinding)?;
    Ok(StaticApiKeySource::new(key, OPENROUTER_ORIGIN, None, grant))
}

/// The route identity one key, retention policy and attribution fix. Its
/// route id and digests are persisted, so their derivation never changes.
#[derive(Clone, Eq, PartialEq)]
pub struct OpenRouterRouteIdentity {
    route_id: RouteId,
    fingerprint: String,
    account_binding: Digest,
    credential_authority_binding: Digest,
    retention: Option<OpenRouterRetentionPolicy>,
    attributed: bool,
    binding: OpenRouterCredentialBinding,
}

impl OpenRouterRouteIdentity {
    fn new(
        binding: &OpenRouterCredentialBinding,
        retention: Option<OpenRouterRetentionPolicy>,
        attributed: bool,
    ) -> Result<Self, OpenRouterRouteError> {
        let origin = OPENROUTER_ORIGIN.as_bytes();
        let digest = |parts: &[&[u8]]| Digest::sha256(DigestDomain::ModelBinding, 1, parts);
        let account_binding = digest(&[
            b"plakous-openrouter-chat-account-binding-v1",
            origin,
            binding.account_binding.as_bytes(),
        ])?;
        let credential_authority_binding = digest(&[
            b"plakous-openrouter-chat-credential-authority-binding-v1",
            origin,
            binding.credential_authority.as_bytes(),
        ])?;
        let route = digest(&[
            b"plakous-openrouter/chat-route-v1",
            origin,
            account_binding.bytes(),
            credential_authority_binding.bytes(),
            b"platform-api-key",
            retention.map_or(b"retention=omitted", OpenRouterRetentionPolicy::label),
            if attributed {
                b"attribution=https://github.com/N0xMare/plak;Plak;cli-agent"
            } else {
                b"attribution=none"
            },
        ])?;
        let fingerprint = route.to_string();
        Ok(Self {
            route_id: RouteId::new(format!("openrouter.chat.platform:{fingerprint}"))?,
            fingerprint,
            account_binding,
            credential_authority_binding,
            retention,
            attributed,
            binding: binding.clone(),
        })
    }

    /// The persisted route id.
    #[must_use]
    pub const fn route_id(&self) -> &RouteId {
        &self.route_id
    }

    /// The route fingerprint.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The runtime account binding.
    #[must_use]
    pub const fn account_binding(&self) -> Digest {
        self.account_binding
    }

    /// The runtime credential authority binding.
    #[must_use]
    pub const fn credential_authority_binding(&self) -> Digest {
        self.credential_authority_binding
    }

    /// The provider-router restrictions, when set.
    #[must_use]
    pub const fn retention_policy(&self) -> Option<OpenRouterRetentionPolicy> {
        self.retention
    }

    /// Whether requests carry Plak's attribution headers.
    #[must_use]
    pub const fn attributed(&self) -> bool {
        self.attributed
    }
}

impl fmt::Debug for OpenRouterRouteIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterRouteIdentity")
            .field("route_id", &self.route_id)
            .field("retention", &self.retention)
            .field("attributed", &self.attributed)
            .finish_non_exhaustive()
    }
}

/// One key on the exact `OpenRouter` origin, shared by discovery, the three
/// wires, retrieval and the key read.
#[derive(Clone)]
pub struct OpenRouterRoute {
    pub(super) identity: Arc<OpenRouterRouteIdentity>,
    source: Arc<OpenRouterKeySource>,
    pub(super) clock: Arc<dyn Clock>,
}

impl OpenRouterRoute {
    /// The production route under `retention`, when one is set.
    ///
    /// # Errors
    /// Refuses a source whose binding cannot form a route identity.
    pub fn new(
        source: Arc<OpenRouterKeySource>,
        retention: Option<OpenRouterRetentionPolicy>,
    ) -> Result<Self, OpenRouterRouteError> {
        let identity = OpenRouterRouteIdentity::new(source.authority(), retention, false)?;
        Ok(Self {
            identity: Arc::new(identity),
            source,
            clock: Arc::new(plakous_model::SystemClock),
        })
    }

    /// Uses `clock` for evidence freshness and runtime authority.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Adds Plak's fixed attribution headers, a new route identity.
    ///
    /// # Errors
    /// Refuses when the identity cannot be rebuilt.
    pub fn with_plak_attribution(mut self) -> Result<Self, OpenRouterRouteError> {
        let identity = &self.identity;
        let attributed = OpenRouterRouteIdentity::new(&identity.binding, identity.retention, true)?;
        self.identity = Arc::new(attributed);
        Ok(self)
    }

    /// The route identity.
    #[must_use]
    pub fn identity(&self) -> &OpenRouterRouteIdentity {
        &self.identity
    }

    /// The custodian requests of `purpose` read the key through.
    #[must_use]
    pub fn custodian(&self, purpose: OpenRouterCredentialPurpose) -> Arc<KeyCustodian> {
        Arc::new(KeyCustodian {
            source: Arc::clone(&self.source),
            identity: Arc::clone(&self.identity),
            purpose,
        })
    }

    /// The custody slot.
    ///
    /// # Errors
    /// Never for the fixed slot name.
    pub fn slot() -> Result<CustodySlot, CustodyError> {
        CustodySlot::new(SLOT)
    }

    /// The key's header for one control-plane read, at the current generation.
    ///
    /// # Errors
    /// The custodian's refusal.
    pub async fn fields(
        &self,
        purpose: OpenRouterCredentialPurpose,
    ) -> Result<CredentialFields, CustodyError> {
        let custodian = self.custodian(purpose);
        let slot = Self::slot()?;
        let facts = custodian.facts(&slot).await?;
        let fence = facts.expected_fence().ok_or(CustodyError::Unavailable)?;
        custodian.fields(&slot, &fence).await
    }
}

impl fmt::Debug for OpenRouterRoute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterRoute")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// A [`CredentialCustodian`] over one key source: the route identity is the
/// account, the key's generation fingerprint the fence, and the field the
/// source's own `Bearer` value (a placeholder when a gateway holds the key).
pub struct KeyCustodian {
    source: Arc<OpenRouterKeySource>,
    identity: Arc<OpenRouterRouteIdentity>,
    purpose: OpenRouterCredentialPurpose,
}

impl KeyCustodian {
    /// The facts the source holds now, without bringing it current.
    ///
    /// # Errors
    /// Refuses a source whose binding or generation does not match the route.
    pub fn current(&self, slot: &CustodySlot) -> Result<AccountFacts, CustodyError> {
        self.facts_of(slot, &self.grant()?)
    }

    fn facts_of(
        &self,
        slot: &CustodySlot,
        grant: &OpenRouterKeyGeneration,
    ) -> Result<AccountFacts, CustodyError> {
        let generation = CredentialGeneration::new(grant.generation_number())
            .map_err(|_| CustodyError::Internal)?;
        let identity =
            |digest: Digest| IdentityDigest::derive(b"plakous.openrouter.route", &[digest.bytes()]);
        let mut facts = AccountFacts::signed_out(slot.clone());
        facts.status = CustodyStatus::Ready;
        facts.generation = Some(generation);
        facts.account_binding = Some(identity(self.identity.account_binding));
        facts.credential_authority = Some(identity(self.identity.credential_authority_binding));
        facts.wire_identity = BTreeMap::new();
        if self.identity.attributed {
            facts
                .wire_identity
                .insert(ATTRIBUTION.to_owned(), "plak".to_owned());
        }
        Ok(facts)
    }

    fn grant(&self) -> Result<OpenRouterKeyGeneration, CustodyError> {
        let grant = self
            .source
            .generation_grant(&OpenRouterApiKeySelection::platform())
            .map_err(custody_error)?;
        if grant.provider() != CredentialProviderTag::OpenRouterPlatform
            || grant.authority() != self.source.authority()
            || self.source.authority() != &self.identity.binding
        {
            return Err(CustodyError::AccountChanged);
        }
        Ok(grant)
    }
}

fn custody_error(error: ApiKeyError) -> CustodyError {
    match error {
        ApiKeyError::Unreachable => CustodyError::Unavailable,
        ApiKeyError::BindingMismatch => CustodyError::AccountChanged,
        _ => CustodyError::NotReady {
            facts: Box::new(AccountFacts::signed_out(
                CustodySlot::new(SLOT).unwrap_or_else(|_| unreachable!("the fixed slot is valid")),
            )),
        },
    }
}

impl CredentialCustodian for KeyCustodian {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            self.source.prepare().await.map_err(custody_error)?;
            self.current(slot)
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            if matches!(request, RefreshRequest::AfterRejection { .. }) {
                return Err(CustodyError::ScopeDenied);
            }
            self.current(slot)
        })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            // One read: the bearer is the generation the fence admitted.
            let grant = self.grant()?;
            self.facts_of(slot, &grant)?.check_fence(expected)?;
            let request = OpenRouterCredentialRequest::new(self.purpose);
            let field = self
                .source
                .credential_field(&request, &grant, KeyHeaderForm::Bearer)
                .map_err(custody_error)?;
            let mut fields = CredentialFields::new();
            fields.push("authorization", field);
            Ok(fields)
        })
    }
}

/// A route could not be formed.
#[derive(Clone, Debug, Eq, thiserror::Error, PartialEq)]
#[non_exhaustive]
pub enum OpenRouterRouteError {
    /// A binding identifier was empty, oversized or non-canonical.
    #[error("OpenRouter credential binding must use bounded canonical identifiers")]
    InvalidCredentialBinding,
    /// A route digest failed.
    #[error(transparent)]
    Digest(#[from] DigestError),
    /// The route id was invalid.
    #[error(transparent)]
    Identity(#[from] IdentityError),
}

/// The key could not be read for a request.
#[derive(Clone, Debug, Eq, thiserror::Error, PartialEq)]
#[non_exhaustive]
pub enum OpenRouterAuthError {
    /// The source's binding or generation no longer matches the route.
    #[error("OpenRouter credential route does not match the exact prepared attempt binding")]
    BindingMismatch,
    /// The source failed without safe detail.
    #[error("the selected OpenRouter credential source failed")]
    CredentialSource,
}

impl From<CustodyError> for OpenRouterAuthError {
    fn from(error: CustodyError) -> Self {
        match error {
            CustodyError::AccountChanged | CustodyError::FenceMoved { .. } => Self::BindingMismatch,
            _ => Self::CredentialSource,
        }
    }
}
