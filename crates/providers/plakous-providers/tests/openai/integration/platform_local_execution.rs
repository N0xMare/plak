//! End-to-end evidence for the sealed `OpenAI` Platform local TLS authority.

#![cfg(feature = "openai-native-auth")]

use plakous_model::{
    CachePolicy, ContextAdmissionRequirement, CredentialSelectionId, LocalDurabilityDisposition,
    ModelAdapterProfileId, OutputBoundDisposition, OutputPolicy, ParallelToolDisposition,
    ProtocolId, ProviderAuthorityClassId, ProviderBehaviorConfiguration, ProviderProfileRevisionId,
    ProviderRouteSelection, ProviderStorageDisposition, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningSummaryDisposition, ReplayDisposition,
    ResponseStateDisposition, RetentionDisposition, RouteId, SelectedProviderConfiguration,
    ToolChoice,
};
use plakous_providers::routes::openai_api::{
    ApiKey, CredentialAuthorityId, CredentialReference, EndpointOrigin,
    OPENAI_PLATFORM_AUTH_PROFILE_ID, OPENAI_PLATFORM_AUTH_REVISION,
    OPENAI_PLATFORM_AUTHORITY_CLASS, OPENAI_PLATFORM_CREDENTIAL_SELECTION,
    OPENAI_RESPONSES_ADAPTER_REVISION, OpenAiKeyGeneration, OpenAiPlatformModel,
    OpenAiPlatformModelBuilder, OpenAiPlatformModelFacts, OpenAiProjectId, PlatformProjectPolicy,
    PlatformStoragePolicy,
};
use std::error::Error;
use std::io;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct CountingSource {
    authority: CredentialAuthorityId,
    secret_resolutions: AtomicUsize,
    generation_grants: AtomicUsize,
}

impl CountingSource {
    fn new() -> TestResult<Self> {
        Ok(Self {
            authority: CredentialAuthorityId::new("openai-platform-local-authority")?,
            secret_resolutions: AtomicUsize::new(0),
            generation_grants: AtomicUsize::new(0),
        })
    }
}

impl
    plakous_providers::auth::api_key::ApiKeySource<
        plakous_providers::routes::openai_api::OpenAiApiKeyRequest<'_>,
        CredentialAuthorityId,
    > for CountingSource
{
    fn authority(&self) -> &CredentialAuthorityId {
        &self.authority
    }
    fn api_key(
        &self,
        _: &plakous_providers::routes::openai_api::OpenAiApiKeyRequest<'_>,
        expected: &OpenAiKeyGeneration,
    ) -> Result<ApiKey, plakous_providers::auth::api_key::ApiKeyError> {
        self.secret_resolutions.fetch_add(1, Ordering::SeqCst);
        let key = ApiKey::new("real-key-resolution-must-not-run")?;
        if key.generation_grant(
            plakous_providers::auth::api_key::CredentialProviderTag::OpenAiPlatform,
            self.authority.clone(),
        ) != *expected
        {
            return Err(plakous_providers::auth::api_key::ApiKeyError::BindingMismatch);
        }
        Ok(key)
    }
    fn generation_grant(
        &self,
        _: &dyn plakous_providers::auth::api_key::ApiKeyRequest,
    ) -> Result<OpenAiKeyGeneration, plakous_providers::auth::api_key::ApiKeyError> {
        self.generation_grants.fetch_add(1, Ordering::SeqCst);
        OpenAiKeyGeneration::from_generation_binding(
            plakous_providers::auth::api_key::CredentialProviderTag::OpenAiPlatform,
            self.authority.clone(),
            b"openai-local-generation-v1",
        )
    }
}

fn selected_configuration(
    authority: &plakous_providers::routes::openai_api::OpenAiPlatformConfigurationAuthority,
) -> TestResult<SelectedProviderConfiguration> {
    let descriptor = authority.descriptor();
    let revision = ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)?;
    selected_with_behavior(
        authority,
        ProviderBehaviorConfiguration {
            processing_tier: plakous_model::ProcessingTierDisposition::Standard,
            tool_mode: plakous_model::ToolPresentationMode::Direct,
            reasoning_effort: ReasoningEffortDisposition::Disabled,
            reasoning_summary: ReasoningSummaryDisposition::Omit,
            reasoning_include: ReasoningIncludeDisposition::Omit,
            replay: ReplayDisposition::StrictEncrypted,
            cache: CachePolicy::Disabled,
            tools: Vec::new(),
            hosted_tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tools: ParallelToolDisposition::Disabled,
            output: OutputPolicy::default(),
            output_bound: OutputBoundDisposition::Enforced(
                NonZeroU32::new(128).ok_or_else(|| io::Error::other("nonzero bound"))?,
            ),
            storage: ProviderStorageDisposition::DisabledOnWire,
            retention: RetentionDisposition::RouteContract {
                profile: descriptor.profile().clone(),
                revision,
            },
            response_state: ResponseStateDisposition::Stateless,
            context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
            local_durability: LocalDurabilityDisposition::Ephemeral,
        },
    )
}

fn selected_with_behavior(
    authority: &plakous_providers::routes::openai_api::OpenAiPlatformConfigurationAuthority,
    behavior: ProviderBehaviorConfiguration,
) -> TestResult<SelectedProviderConfiguration> {
    let descriptor = authority.descriptor();
    let revision = ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)?;
    Ok(SelectedProviderConfiguration::new(
        ProviderRouteSelection::new(
            ProtocolId::new(plakous_providers::routes::openai_api::OPENAI_RESPONSES_PROTOCOL_ID)?,
            RouteId::new(plakous_providers::routes::openai_api::OPENAI_PLATFORM_ROUTE_ID)?,
            descriptor.profile().clone(),
            revision.clone(),
            ModelAdapterProfileId::new(OPENAI_PLATFORM_AUTH_PROFILE_ID)?,
            ProviderProfileRevisionId::new(OPENAI_PLATFORM_AUTH_REVISION)?,
            ProviderAuthorityClassId::new(OPENAI_PLATFORM_AUTHORITY_CLASS)?,
            CredentialSelectionId::new(OPENAI_PLATFORM_CREDENTIAL_SELECTION)?,
            descriptor.requested_model().clone(),
        ),
        behavior,
    )?)
}

#[test]
fn missing_context_contract_rejects_before_openai_tls_or_key_resolution() -> TestResult {
    let source = Arc::new(CountingSource::new()?);
    let reference = CredentialReference::application("openai-platform-local-fixture")?;
    let authority = OpenAiPlatformModelBuilder::new(
        reference,
        source.clone(),
        OpenAiPlatformModelFacts::Gpt56Sol,
        PlatformStoragePolicy::Stateless,
        PlatformProjectPolicy::Project(OpenAiProjectId::new("proj_local_fixture")?),
    )
    .clock(Arc::new(review_clock()?))
    .seal()?;
    assert!(authority.descriptor().context_contract().is_none());
    let selected = selected_configuration(&authority)?;
    assert!(matches!(
        OpenAiPlatformModel::new(authority, selected),
        Err(plakous_providers::routes::openai_api::OpenAiPlatformBuildError::Configuration)
    ));
    assert_eq!(source.generation_grants.load(Ordering::SeqCst), 0);
    assert_eq!(source.secret_resolutions.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn local_authority_rejects_production_and_unported_origins() -> TestResult {
    let production_source = Arc::new(CountingSource::new()?);
    let production = OpenAiPlatformModelBuilder::new(
        CredentialReference::application("openai-platform-production-descriptor")?,
        production_source.clone(),
        OpenAiPlatformModelFacts::Gpt56Sol,
        PlatformStoragePolicy::Stateless,
        PlatformProjectPolicy::DefaultProject,
    )
    .clock(Arc::new(review_clock()?))
    .seal()?;
    assert!(production.descriptor().context_contract().is_none());
    assert_eq!(
        production_source.secret_resolutions.load(Ordering::SeqCst),
        0
    );
    for origin in ["https://api.openai.com/", "https://127.0.0.1/"] {
        let source = Arc::new(CountingSource::new()?);
        let result = OpenAiPlatformModelBuilder::new(
            CredentialReference::application("openai-platform-local-negative")?,
            source.clone(),
            OpenAiPlatformModelFacts::Gpt56Sol,
            PlatformStoragePolicy::Stateless,
            PlatformProjectPolicy::DefaultProject,
        )
        .clock(Arc::new(review_clock()?))
        .seal_local_fixture(EndpointOrigin::parse(origin)?);
        assert!(result.is_err());
        assert_eq!(source.secret_resolutions.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

fn review_clock() -> TestResult<plakous_model::FixedClock> {
    Ok(plakous_model::FixedClock::new(
        plakous_model::Timestamp::new(
            plakous_providers::routes::openai_api::OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS
                - 90 * 86_400
                + 60,
            0,
        )?,
    ))
}
