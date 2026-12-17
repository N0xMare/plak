use super::{
    Arc, Clock, ConfigError, CredentialReference, Digest, DigestDomain, EndpointOrigin, Error,
    ModelAdapterProfileId, ModelFamilyId, ModelId, NonZeroU64, OPENAI_PLATFORM_ORIGIN,
    OpenAiKeySource, OpenAiPlatformConfigurationAuthority, PlatformProjectPolicy,
    PlatformStoragePolicy, ProviderConfigurationError, ResponsesProviderConfigurationError,
    Routability, RuntimeModelAuthorityError, SystemClock, descriptor,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{OpenAiPlatformModel, SelectedProviderConfiguration};
use crate::families::responses::ResponsesStreamLimits;
use serde::{Deserialize, Deserializer, Serialize};
use std::time::Duration;
use url::Url;

/// The only harness profile admitted by this manifest revision.
const OPENAI_GPT_56_PLATFORM_PROFILE_ID: &str = "openai.platform.gpt-5.6.2026-07-31.r2";
/// Reviewed GPT-6 Sol/Luna Responses profile.
const OPENAI_GPT_6_PLATFORM_PROFILE_ID: &str = "openai.platform.gpt-6.2026-09-22.r1";
/// Reviewed GPT-6.2 Sol/Astra Responses profile.
const OPENAI_GPT_62_PLATFORM_PROFILE_ID: &str = "openai.platform.gpt-6.2.2026-11-17.r1";
/// Reviewed GPT-6.3 Astra Responses profile.
const OPENAI_GPT_63_PLATFORM_PROFILE_ID: &str = "openai.platform.gpt-6.3.2026-12-11.r1";
/// UTC second at which the official model documentation was reviewed.
const OPENAI_PLATFORM_MODEL_MANIFEST_REVIEWED_AT_UNIX_SECONDS: u64 = 1_794_873_600;
/// When this review is due for renewal, 90 days after it. It drives only
/// doctor and status notes and the publish floor; the route never refuses on
/// the calendar.
pub const OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS: u64 =
    OPENAI_PLATFORM_MODEL_MANIFEST_REVIEWED_AT_UNIX_SECONDS + 90 * 86_400;
const DEFAULT_OPENAI_OPERATION_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_OPENAI_EVENT_CHANNEL_CAPACITY: usize = 64;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StandardOpenAiHttpConfig {
    operation_timeout: Duration,
    event_channel_capacity: usize,
    responses_limits: ResponsesStreamLimits,
}

impl From<StandardOpenAiHttpConfig> for crate::dispatch::DispatchLimits {
    fn from(config: StandardOpenAiHttpConfig) -> Self {
        Self {
            head_timeout: config.operation_timeout,
            channel_capacity: config.event_channel_capacity,
            sse: config.responses_limits.sse_limits(),
            max_bytes: config.responses_limits.max_total_bytes(),
            max_events: config.responses_limits.max_events(),
        }
    }
}

impl Default for StandardOpenAiHttpConfig {
    fn default() -> Self {
        Self {
            operation_timeout: DEFAULT_OPENAI_OPERATION_TIMEOUT,
            event_channel_capacity: DEFAULT_OPENAI_EVENT_CHANNEL_CAPACITY,
            responses_limits: ResponsesStreamLimits::default(),
        }
    }
}

impl StandardOpenAiHttpConfig {
    /// Creates explicit nonzero operation, delivery, and family decoder bounds.
    pub fn new(
        operation_timeout: Duration,
        event_channel_capacity: usize,
        responses_limits: ResponsesStreamLimits,
    ) -> Result<Self, StandardOpenAiHttpBuildError> {
        if operation_timeout.is_zero() || event_channel_capacity == 0 {
            return Err(StandardOpenAiHttpBuildError::InvalidPolicy);
        }
        Ok(Self {
            operation_timeout,
            event_channel_capacity,
            responses_limits,
        })
    }

    /// Returns the dispatch timeout: it bounds preflight, retry waits and each
    /// exchange up to its response head, never a streaming body.
    #[must_use]
    pub const fn operation_timeout(self) -> Duration {
        self.operation_timeout
    }

    /// Returns the bounded live family-event channel capacity.
    #[must_use]
    pub const fn event_channel_capacity(self) -> usize {
        self.event_channel_capacity
    }

    /// Returns the shared family stream bounds.
    #[must_use]
    pub const fn responses_limits(self) -> ResponsesStreamLimits {
        self.responses_limits
    }
}

/// Failure to construct a strict shared-host `OpenAI` model.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum StandardOpenAiHttpBuildError {
    /// A duration or channel bound was zero.
    #[error("OpenAI shared-host policy bounds must be nonzero")]
    InvalidPolicy,
    /// The selected target is not an admitted Codex subscription target.
    #[error("OpenAI shared-host execution requires an admitted Codex target")]
    UnsupportedRoute,
    /// A shared Responses construction fact was invalid.
    #[error("OpenAI shared Responses construction failed")]
    SharedBinding,
}

/// Closed literal model selection admitted by the reviewed Platform table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenAiPlatformModelFacts {
    /// `gpt-6.3-astra`.
    Gpt63Astra,
    /// `gpt-6.2-sol`.
    Gpt62Sol,
    /// `gpt-6.2-astra`.
    Gpt62Astra,
    /// `gpt-6-sol`.
    Gpt6Sol,
    /// `gpt-6-luna`.
    Gpt6Luna,
    /// `gpt-5.6-sol`.
    Gpt56Sol,
    /// `gpt-5.6-terra`.
    Gpt56Terra,
    /// `gpt-5.6-luna`.
    Gpt56Luna,
}

impl OpenAiPlatformModelFacts {
    /// Every model the reviewed Platform table admits, in listing order.
    pub const ALL: [Self; 8] = [
        Self::Gpt63Astra,
        Self::Gpt62Sol,
        Self::Gpt62Astra,
        Self::Gpt6Luna,
        Self::Gpt6Sol,
        Self::Gpt56Luna,
        Self::Gpt56Sol,
        Self::Gpt56Terra,
    ];

    /// The row for one exact literal model id.
    #[must_use]
    pub fn from_model_id(model: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|facts| facts.model_id() == model)
    }

    /// Working input window in tokens: the documented price threshold, or
    /// the reviewed Codex window where the model page states no threshold.
    #[must_use]
    pub const fn context_window(self) -> u64 {
        272_000
    }

    /// Maximum output tokens from the reviewed Platform row.
    #[must_use]
    pub const fn max_output_tokens(self) -> u32 {
        128_000
    }

    /// The reviewed Platform harness profile this row runs under.
    #[must_use]
    pub const fn profile_id(self) -> &'static str {
        match self {
            Self::Gpt63Astra => OPENAI_GPT_63_PLATFORM_PROFILE_ID,
            Self::Gpt62Sol | Self::Gpt62Astra => OPENAI_GPT_62_PLATFORM_PROFILE_ID,
            Self::Gpt6Sol | Self::Gpt6Luna => OPENAI_GPT_6_PLATFORM_PROFILE_ID,
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna => {
                OPENAI_GPT_56_PLATFORM_PROFILE_ID
            }
        }
    }

    /// Returns the requested model.
    #[must_use]
    pub const fn model_id(self) -> &'static str {
        match self {
            Self::Gpt63Astra => "gpt-6.3-astra",
            Self::Gpt62Sol => "gpt-6.2-sol",
            Self::Gpt62Astra => "gpt-6.2-astra",
            Self::Gpt6Sol => "gpt-6-sol",
            Self::Gpt6Luna => "gpt-6-luna",
            Self::Gpt56Sol => "gpt-5.6-sol",
            Self::Gpt56Terra => "gpt-5.6-terra",
            Self::Gpt56Luna => "gpt-5.6-luna",
        }
    }

    fn identity(self) -> (ModelId, ModelFamilyId, ModelAdapterProfileId) {
        let model = ModelId::new(self.model_id())
            .unwrap_or_else(|error| unreachable!("static model ID is valid: {error}"));
        let family_id = match self {
            Self::Gpt63Astra => "gpt-6.3",
            Self::Gpt62Sol | Self::Gpt62Astra => "gpt-6.2",
            Self::Gpt6Sol | Self::Gpt6Luna => "gpt-6",
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna => "gpt-5.6",
        };
        let profile_id = self.profile_id();
        let family = ModelFamilyId::new(family_id)
            .unwrap_or_else(|error| unreachable!("static family ID is valid: {error}"));
        let profile = ModelAdapterProfileId::new(profile_id)
            .unwrap_or_else(|error| unreachable!("static profile ID is valid: {error}"));
        (model, family, profile)
    }
}

/// Failure to construct or bind exact Platform execution.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OpenAiPlatformResolveError {
    /// Retained route facts were invalid.
    #[error("OpenAI Platform route facts are invalid")]
    Configuration(#[from] ConfigError),
    /// Fresh runtime authority could not be validated.
    #[error("OpenAI Platform runtime authority is invalid")]
    Runtime(#[from] RuntimeModelAuthorityError),
    /// Configured execution outputs disagree.
    #[error("OpenAI Platform configured binding is invalid")]
    Binding(#[from] ProviderConfigurationError),
    /// Complete execution construction failed.
    #[error("OpenAI Platform execution construction failed")]
    Execution(#[from] OpenAiPlatformBuildError),
}

/// Builder for exact Platform model, credential and context authority.
#[derive(Clone)]
pub struct OpenAiPlatformModelBuilder {
    credential: CredentialReference,
    source: Arc<OpenAiKeySource>,
    facts: OpenAiPlatformModelFacts,
    context_envelope: Option<NonZeroU64>,
    storage: PlatformStoragePolicy,
    project: PlatformProjectPolicy,
    http: StandardOpenAiHttpConfig,
    clock: Arc<dyn Clock>,
    /// Opaque bytes the product admitted this session under. Appended to
    /// semantic evidence; empty leaves the previous identity unchanged.
    admitted_facts: Vec<u8>,
}
impl OpenAiPlatformModelBuilder {
    /// Captures exact official-Platform facts before constructing an executor.
    #[must_use]
    pub fn new(
        credential: CredentialReference,
        source: Arc<OpenAiKeySource>,
        facts: OpenAiPlatformModelFacts,
        storage: PlatformStoragePolicy,
        project: PlatformProjectPolicy,
    ) -> Self {
        Self {
            credential,
            source,
            facts,
            context_envelope: None,
            storage,
            project,
            http: StandardOpenAiHttpConfig::default(),
            clock: Arc::new(SystemClock),
            admitted_facts: Vec::new(),
        }
    }

    /// Records the product's admitted-fact binding. The bytes are opaque here.
    #[must_use]
    pub fn admitted_facts(mut self, facts: Vec<u8>) -> Self {
        self.admitted_facts = facts;
        self
    }

    /// Declares a custom complete-wire input envelope; this is not a provider capacity guarantee.
    #[must_use]
    pub const fn context_envelope(mut self, maximum: NonZeroU64) -> Self {
        self.context_envelope = Some(maximum);
        self
    }

    /// Replaces retained transport policy facts.
    #[must_use]
    pub const fn http_config(mut self, http: StandardOpenAiHttpConfig) -> Self {
        self.http = http;
        self
    }

    /// Replaces the retained resolution clock.
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn seal(self) -> Result<OpenAiPlatformConfigurationAuthority, ConfigError> {
        self.bind(EndpointOrigin::parse(OPENAI_PLATFORM_ORIGIN)?)
    }

    #[doc(hidden)]
    pub fn seal_local_fixture(
        self,
        origin: EndpointOrigin,
    ) -> Result<OpenAiPlatformConfigurationAuthority, ConfigError> {
        if !local_fixture_origin(&origin) {
            return Err(ConfigError::NonLocalFixtureOrigin);
        }
        self.bind(origin)
    }

    fn bind(
        self,
        origin: EndpointOrigin,
    ) -> Result<OpenAiPlatformConfigurationAuthority, ConfigError> {
        let local_fixture = origin.as_str() != OPENAI_PLATFORM_ORIGIN;
        let config = OpenAiPlatformRouteConfig {
            origin,
            credential: self.credential,
            storage: self.storage,
            project: self.project,
            local_fixture,
        };
        let account = config.account_binding();
        let authority = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"openai-platform-credential-authority",
                self.source.authority().as_str().as_bytes(),
            ],
        )
        .map_err(|_| ConfigError::LocalFixtureContext)?;
        let (model, family, profile) = self.facts.identity();
        let descriptor = descriptor(
            model,
            family,
            profile,
            self.storage,
            self.context_envelope,
            account,
            authority,
        )
        .map_err(|_| ConfigError::LocalFixtureContext)?;
        Ok(OpenAiPlatformConfigurationAuthority {
            config,
            account,
            authority,
            descriptor,
            source: self.source,
            clock: self.clock,
            http: self.http,
            admitted_facts: self.admitted_facts,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn resolve(
        self,
        selected: SelectedProviderConfiguration,
    ) -> Result<Arc<OpenAiPlatformModel>, OpenAiPlatformResolveError> {
        Ok(Arc::new(OpenAiPlatformModel::new(self.seal()?, selected)?))
    }
}
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum OpenAiPlatformBuildError {
    /// Authority was not minted for the official Platform origin.
    #[error("OpenAI Platform production execution requires official origin authority")]
    NonProductionAuthority,
    /// Authority was not minted by the exact loopback constructor.
    #[error("OpenAI Platform local execution requires sealed HTTPS loopback authority")]
    NonLocalAuthority,
    /// The selected provider behavior is not admitted.
    #[error(transparent)]
    Policy(#[from] ResponsesProviderConfigurationError),
    /// Complete selected/effective configuration or fresh authority disagreed.
    #[error("OpenAI Platform provider configuration is invalid")]
    Configuration,
    /// The credential gateway could not be reached; a later attempt may
    /// succeed.
    #[error("the credential gateway could not be reached")]
    Unreachable,
    /// Shared Responses construction facts were inconsistent.
    #[error("OpenAI Platform shared Responses construction failed")]
    SharedBinding,
}
/// Serializable, secret-free `OpenAI` Platform route configuration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OpenAiPlatformRouteConfig {
    pub(super) origin: EndpointOrigin,
    pub(super) credential: CredentialReference,
    pub(super) storage: PlatformStoragePolicy,
    pub(super) project: PlatformProjectPolicy,
    #[serde(skip)]
    pub(super) local_fixture: bool,
}

impl OpenAiPlatformRouteConfig {
    /// Creates first-party Platform route configuration with an explicit credential reference.
    ///
    /// # Errors
    ///
    /// Returns an error unless `origin` is exactly the official `OpenAI` Platform origin.
    pub fn new(
        origin: EndpointOrigin,
        credential: CredentialReference,
        storage: PlatformStoragePolicy,
        project: PlatformProjectPolicy,
    ) -> Result<Self, ConfigError> {
        if origin.as_str() != OPENAI_PLATFORM_ORIGIN {
            return Err(ConfigError::NonOfficialPlatformOrigin);
        }
        Ok(Self {
            origin,
            credential,
            storage,
            project,
            local_fixture: false,
        })
    }

    /// Creates an HTTPS-loopback-only route for deterministic local transport evidence.
    #[doc(hidden)]
    pub fn new_local_fixture(
        origin: EndpointOrigin,
        credential: CredentialReference,
        storage: PlatformStoragePolicy,
        project: PlatformProjectPolicy,
    ) -> Result<Self, ConfigError> {
        if !local_fixture_origin(&origin) {
            return Err(ConfigError::NonLocalFixtureOrigin);
        }
        Ok(Self {
            origin,
            credential,
            storage,
            project,
            local_fixture: true,
        })
    }

    /// Returns the exact non-secret account binding produced by this
    /// credential reference on the official Platform route.
    ///
    /// This is intended for an offline paid-campaign approval. It does not
    /// inspect or resolve credential bytes.
    #[must_use]
    pub fn account_binding(&self) -> Digest {
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"openai-platform-credential-reference",
                self.origin.as_str().as_bytes(),
                self.credential.as_str().as_bytes(),
                match &self.project {
                    PlatformProjectPolicy::DefaultProject => b"default".as_slice(),
                    PlatformProjectPolicy::Project(project) => project.as_str().as_bytes(),
                },
            ],
        )
        .unwrap_or_else(|error| unreachable!("binding digest version is valid: {error}"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenAiPlatformRouteConfigWire {
    origin: EndpointOrigin,
    credential: CredentialReference,
    storage: PlatformStoragePolicy,
    project: PlatformProjectPolicy,
}

impl<'de> Deserialize<'de> for OpenAiPlatformRouteConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = OpenAiPlatformRouteConfigWire::deserialize(deserializer)?;
        Self::new(wire.origin, wire.credential, wire.storage, wire.project)
            .map_err(serde::de::Error::custom)
    }
}

fn local_fixture_origin(origin: &EndpointOrigin) -> bool {
    let Ok(url) = Url::parse(origin.as_str()) else {
        return false;
    };
    url.scheme() == "https"
        && url.port().is_some_and(|port| port != 0)
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
}

/// Serializable, secret-free direct Codex subscription route configuration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexSubscriptionRouteConfig {
    origin: EndpointOrigin,
}

impl CodexSubscriptionRouteConfig {
    /// Creates a disabled-by-default direct subscription route configuration.
    #[must_use]
    pub const fn new(origin: EndpointOrigin) -> Self {
        Self { origin }
    }

    /// Reports that configuration alone is not routable.
    #[must_use]
    pub const fn routability(&self) -> Routability {
        Routability::NonRoutable
    }
}
