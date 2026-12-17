use super::{AuthError, ConfigError, OPENAI_PLATFORM_ORIGIN};
pub use crate::auth::api_key::ApiKey;
use crate::auth::api_key::{
    ApiKeyGenerationGrant, ApiKeyRequest, ApiKeySource, CredentialProviderTag, StaticApiKeySource,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use url::Url;
/// A validated HTTPS endpoint origin with no path, query, fragment, or user info.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct EndpointOrigin(Url);

impl EndpointOrigin {
    /// Parses a credential-safe HTTPS origin.
    ///
    /// # Errors
    ///
    /// Returns an error unless `value` is an absolute HTTPS origin without
    /// embedded credentials or non-root URL components.
    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        let url = Url::parse(value).map_err(|_| ConfigError::InvalidOrigin)?;
        let root_path = url.path().is_empty() || url.path() == "/";
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || !root_path
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConfigError::InvalidOrigin);
        }
        Ok(Self(url))
    }

    /// Returns the normalized origin text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for EndpointOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(formatter)
    }
}

impl fmt::Display for EndpointOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(formatter)
    }
}

impl Serialize for EndpointOrigin {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EndpointOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// A closed, serializable reference to an application-owned Platform credential.
#[derive(Clone, Eq, PartialEq)]
pub struct CredentialReference {
    id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CredentialReferenceWire {
    kind: CredentialReferenceKind,
    id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum CredentialReferenceKind {
    Application,
}

impl CredentialReference {
    /// Creates a non-empty application-owned credential reference.
    ///
    /// # Errors
    ///
    /// Returns an error when the reference is empty.
    pub fn application(value: impl Into<String>) -> Result<Self, ConfigError> {
        let id = value.into();
        if id.is_empty() {
            return Err(ConfigError::EmptyField("credential reference"));
        }
        if id.len() > 256
            || !id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
            })
        {
            return Err(ConfigError::InvalidCredentialReference);
        }
        Ok(Self { id })
    }

    /// Returns the reference identifier, never a credential value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.id
    }
}

/// The shared static source with the route's source-owned authority type.
pub type StaticOpenAiKeySource = StaticApiKeySource<CredentialAuthorityId>;

/// Binds an injected key to the official Platform origin and exact reference.
#[must_use]
pub fn static_openai_api_key_source(
    key: ApiKey,
    reference: CredentialReference,
    authority: CredentialAuthorityId,
) -> StaticOpenAiKeySource {
    StaticApiKeySource::for_key(
        key,
        CredentialProviderTag::OpenAiPlatform,
        OPENAI_PLATFORM_ORIGIN,
        Some(reference.id),
        authority,
    )
}

impl fmt::Debug for CredentialReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialReference(<redacted>)")
    }
}

impl Serialize for CredentialReference {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        CredentialReferenceWire {
            kind: CredentialReferenceKind::Application,
            id: self.id.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CredentialReference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = CredentialReferenceWire::deserialize(deserializer)?;
        match wire.kind {
            CredentialReferenceKind::Application => Self::application(wire.id),
        }
        .map_err(serde::de::Error::custom)
    }
}

/// A stable, non-secret identity for an application-owned credential authority.
///
/// This identifies the resolver or credential manager, not a bearer credential
/// or account label. Diagnostics redact the identifier even though callers must
/// classify it as non-secret before construction.
#[derive(Clone, Eq, PartialEq)]
pub struct CredentialAuthorityId(String);

impl CredentialAuthorityId {
    /// Creates a bounded application-owned credential-authority identity.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty, oversized, or unsafe identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, ConfigError> {
        let value = value.into();
        if value.is_empty() {
            return Err(ConfigError::EmptyField("credential authority"));
        }
        if value.len() > 256
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
            })
        {
            return Err(ConfigError::InvalidCredentialAuthority);
        }
        Ok(Self(value))
    }

    /// Returns the stable non-secret application identity.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CredentialAuthorityId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialAuthorityId(<redacted>)")
    }
}

/// Source-owned Platform generation over the shared credential grant.
pub type OpenAiKeyGeneration = ApiKeyGenerationGrant<CredentialAuthorityId>;

/// Exact Platform reference and origin retained by one credential resolution.
pub struct OpenAiApiKeyRequest<'a> {
    reference: &'a CredentialReference,
    origin: &'a EndpointOrigin,
}

impl<'a> OpenAiApiKeyRequest<'a> {
    /// Constructs an explicit audience/reference request; sources still validate both.
    #[must_use]
    pub(super) const fn new(
        reference: &'a CredentialReference,
        origin: &'a EndpointOrigin,
    ) -> Self {
        Self { reference, origin }
    }

    /// Exact application-owned credential reference.
    #[must_use]
    pub const fn reference(&self) -> &CredentialReference {
        self.reference
    }

    /// Exact endpoint audience, never selected by fallback.
    #[must_use]
    pub const fn endpoint(&self) -> &EndpointOrigin {
        self.origin
    }
}

impl ApiKeyRequest for OpenAiApiKeyRequest<'_> {
    fn provider(&self) -> CredentialProviderTag {
        CredentialProviderTag::OpenAiPlatform
    }
    fn origin(&self) -> &str {
        self.origin.as_str()
    }
    fn credential_reference(&self) -> Option<&str> {
        Some(&self.reference.id)
    }
}

/// The shared source contract over the Platform's exact request and authority types.
pub type OpenAiKeySource = dyn for<'a> ApiKeySource<OpenAiApiKeyRequest<'a>, CredentialAuthorityId>;

pub(super) fn platform_generation_grant(
    source: &OpenAiKeySource,
    reference: &CredentialReference,
    origin: &EndpointOrigin,
) -> Result<OpenAiKeyGeneration, AuthError> {
    let grant = source.generation_grant(&OpenAiApiKeyRequest::new(reference, origin))?;
    if grant.provider() != CredentialProviderTag::OpenAiPlatform
        || grant.authority() != source.authority()
    {
        return Err(AuthError::BindingMismatch);
    }
    Ok(grant)
}

/// The `Bearer` authorization field for an admitted generation, from the key's custodian.
pub(super) fn platform_credential_for_generation(
    source: &OpenAiKeySource,
    reference: &CredentialReference,
    origin: &EndpointOrigin,
    expected: &OpenAiKeyGeneration,
) -> Result<crate::auth::custody::CredentialField, AuthError> {
    if expected.provider() != CredentialProviderTag::OpenAiPlatform
        || expected.authority() != source.authority()
    {
        return Err(AuthError::BindingMismatch);
    }
    source
        .credential_field(
            &OpenAiApiKeyRequest::new(reference, origin),
            expected,
            crate::auth::custody::KeyHeaderForm::Bearer,
        )
        .map_err(Into::into)
}

/// Explicit Platform response-retention policy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformStoragePolicy {
    /// Request provider-stored Responses.
    StoreResponses,
    /// Send `store=false` and retain required replay locally.
    Stateless,
}

/// Explicit `OpenAI-Project` header disposition for Platform API-key requests.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformProjectPolicy {
    /// Deliberately omit `OpenAI-Project` and use the API key's default project.
    DefaultProject,
    /// Emit the exact bounded project identifier.
    Project(OpenAiProjectId),
}

/// Bounded, non-secret `OpenAI` project identifier.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct OpenAiProjectId(String);

impl OpenAiProjectId {
    /// Creates an exact project identifier suitable for the `OpenAI-Project` header.
    pub fn new(value: impl Into<String>) -> Result<Self, ConfigError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 256
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
        {
            return Err(ConfigError::InvalidProjectId);
        }
        Ok(Self(value))
    }

    /// Returns the exact header value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for OpenAiProjectId {
    type Error = ConfigError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<OpenAiProjectId> for String {
    fn from(value: OpenAiProjectId) -> Self {
        value.0
    }
}
/// Whether a route can dispatch an inference request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Routability {
    /// All explicit authorization dependencies are installed.
    Routable,
    /// Dispatch is forbidden until an authorization dependency is injected.
    NonRoutable,
}

/// The effective provider storage behavior for a route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageMode {
    /// The Platform route may retain a stored Response.
    ProviderStored,
    /// The route sends `store=false` and relies on canonical local replay.
    Stateless,
}

/// Credential and billing access mode bound into continuation state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessMode {
    /// Separately billed Platform API access.
    PlatformApi,
    /// Sealed HTTPS loopback fixture; never production access.
    LocalFixture,
    /// Direct subscription allowance access.
    CodexSubscription,
}
